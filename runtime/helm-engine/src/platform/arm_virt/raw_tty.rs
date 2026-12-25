//! Host terminal raw mode for the stdio console (Unix only).
//!
//! QEMU's `-nographic` puts the TTY in raw mode so Ctrl+C reaches the guest.
//! Raw mode is entered at most once per process and undone on every exit
//! path: guard drop, panic, fatal signal and `atexit`.

#![allow(unsafe_code)]

use std::sync::OnceLock;

/// Terminal state captured before raw mode was entered.
static SAVED: OnceLock<libc::termios> = OnceLock::new();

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
    if let Some(saved) = SAVED.get() {
        // SAFETY: tcsetattr on fd 0 with a valid termios is async-signal-safe.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, saved);
        }
    }
}

/// Restores the terminal when dropped.
pub struct RawModeGuard(());

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        restore_terminal();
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

static ENTER: std::sync::Once = std::sync::Once::new();

/// Enter raw mode if stdin is a TTY. Returns a guard only for the call that
/// actually entered it; later calls (and non-TTY stdin) return `None`.
pub fn enter_raw_mode() -> Option<RawModeGuard> {
    let mut guard = None;
    ENTER.call_once(|| {
        // SAFETY: plain libc calls on fd 0 with properly sized out-params.
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return;
            }
            let _ = SAVED.set(t);
            make_raw(&mut t);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) != 0 {
                return;
            }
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
        guard = Some(RawModeGuard(()));
    });
    guard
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
}
