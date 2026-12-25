//! Host terminal raw mode for the stdio console (Unix only).
//!
//! QEMU's `-nographic` puts the TTY in raw mode so Ctrl+C reaches the guest.
//! Raw mode is reference-counted: the first live console enters it, the last
//! one to drop restores it, and a later console enters it again. Process-wide
//! hooks (atexit, signals, panic) are installed once and restore on every
//! exit path.

#![allow(unsafe_code)]

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// What a count change requires of the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    EnterRaw,
    Restore,
    Nothing,
}

/// Pure reference count of live raw-mode consoles.
#[derive(Debug, Default)]
pub(crate) struct RawCount(usize);

impl RawCount {
    pub(crate) const fn new() -> Self {
        Self(0)
    }
    pub(crate) fn enter(&mut self) -> Transition {
        self.0 += 1;
        if self.0 == 1 {
            Transition::EnterRaw
        } else {
            Transition::Nothing
        }
    }
    pub(crate) fn leave(&mut self) -> Transition {
        self.0 = self.0.saturating_sub(1);
        if self.0 == 0 {
            Transition::Restore
        } else {
            Transition::Nothing
        }
    }
}

/// Saved terminal state, readable lock-free from signal handlers. Written
/// only under `STATE` while `SAVED_VALID` is false.
struct SavedTermios(UnsafeCell<libc::termios>);
// SAFETY: writes happen only under the STATE mutex before SAVED_VALID is
// published with Release; readers check SAVED_VALID with Acquire.
unsafe impl Sync for SavedTermios {}
static SAVED: SavedTermios = SavedTermios(UnsafeCell::new(unsafe { std::mem::zeroed() }));
static SAVED_VALID: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<RawCount> = Mutex::new(RawCount::new());

/// Pure termios transformation: the flags QEMU's `qemu_chr_set_echo_stdio`
/// clears. `OPOST` is deliberately kept so guest `\n` still renders as a
/// newline.
pub fn make_raw(t: &mut libc::termios) {
    t.c_iflag &= !(libc::IGNBRK
        | libc::BRKINT
        | libc::PARMRK
        | libc::ISTRIP
        | libc::INLCR
        | libc::IGNCR
        | libc::ICRNL
        | libc::IXON);
    t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ECHONL | libc::IEXTEN | libc::ISIG);
    t.c_cc[libc::VMIN] = 1;
    t.c_cc[libc::VTIME] = 0;
}

/// Restore the saved terminal state. Async-signal-safe; a no-op if raw mode
/// was never entered.
pub fn restore_terminal() {
    if SAVED_VALID.load(Ordering::Acquire) {
        // SAFETY: SAVED is not written while valid; tcsetattr is
        // async-signal-safe.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, SAVED.0.get());
        }
    }
}

/// Restores the terminal when dropped.
pub struct RawModeGuard(());

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let mut count = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if count.leave() == Transition::Restore {
            restore_terminal();
            SAVED_VALID.store(false, Ordering::Release);
        }
    }
}

extern "C" fn restore_at_exit() {
    restore_terminal();
}

extern "C" fn restore_on_signal(sig: libc::c_int) {
    restore_terminal();
    // SAFETY: signal/raise are async-signal-safe.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

static HOOKS: std::sync::Once = std::sync::Once::new();

fn install_hooks() {
    HOOKS.call_once(|| {
        // SAFETY: registering handlers; they only call async-signal-safe fns.
        unsafe {
            libc::atexit(restore_at_exit);
            for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
                libc::signal(
                    sig,
                    restore_on_signal as extern "C" fn(libc::c_int) as usize,
                );
            }
        }
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev(info);
        }));
    });
}

/// Enter raw mode if stdin is a TTY. Every call on a TTY returns a guard; the
/// first live guard enters raw mode and the last one dropped restores it.
/// Returns `None` when stdin is not a TTY or the terminal cannot be set.
pub fn enter_raw_mode() -> Option<RawModeGuard> {
    // SAFETY: plain libc calls on fd 0.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return None;
    }
    let mut count = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if count.enter() == Transition::EnterRaw {
        // SAFETY: plain libc calls with properly sized out-params; SAVED is
        // written only here, under the lock, while SAVED_VALID is false.
        let ok = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                false
            } else {
                *SAVED.0.get() = t;
                SAVED_VALID.store(true, Ordering::Release);
                make_raw(&mut t);
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) != 0 {
                    SAVED_VALID.store(false, Ordering::Release);
                    false
                } else {
                    true
                }
            }
        };
        if !ok {
            count.leave();
            return None;
        }
        install_hooks();
    }
    Some(RawModeGuard(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // #373: the console never cleared ISIG/ICANON/ECHO, so the host TTY turned
    // Ctrl+C into SIGINT. Output post-processing must stay on for "\n".
    #[test]
    fn raw_mode_clears_isig_icanon_echo_and_keeps_opost() {
        // SAFETY: termios is plain data; all-ones sets every flag bit.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        t.c_iflag = !0;
        t.c_oflag = !0;
        t.c_lflag = !0;
        make_raw(&mut t);
        for f in [
            libc::ISIG,
            libc::ICANON,
            libc::ECHO,
            libc::ECHONL,
            libc::IEXTEN,
        ] {
            assert_eq!(t.c_lflag & f, 0, "lflag {f:#x} must be cleared");
        }
        for f in [
            libc::IGNBRK,
            libc::BRKINT,
            libc::PARMRK,
            libc::ISTRIP,
            libc::INLCR,
            libc::IGNCR,
            libc::ICRNL,
            libc::IXON,
        ] {
            assert_eq!(t.c_iflag & f, 0, "iflag {f:#x} must be cleared");
        }
        assert_ne!(t.c_oflag & libc::OPOST, 0, "OPOST must stay set");
        assert_eq!(t.c_cc[libc::VMIN], 1);
        assert_eq!(t.c_cc[libc::VTIME], 0);
    }

    // #373: raw mode was entered once per process by a `Once`, so a second
    // console created after the first dropped stayed cooked (Ctrl+C killed
    // helm), and dropping the first of two live consoles restored the
    // terminal under the second.
    #[test]
    fn raw_mode_is_reentered_for_a_second_console_and_restored_only_by_the_last() {
        let mut c = RawCount::new();
        assert_eq!(c.enter(), Transition::EnterRaw);
        assert_eq!(c.enter(), Transition::Nothing);
        assert_eq!(c.leave(), Transition::Nothing);
        assert_eq!(c.leave(), Transition::Restore);

        let mut c = RawCount::new();
        assert_eq!(c.enter(), Transition::EnterRaw);
        assert_eq!(c.leave(), Transition::Restore);
        assert_eq!(c.enter(), Transition::EnterRaw);
    }
}
