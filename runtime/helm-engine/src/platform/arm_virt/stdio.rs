//! Host stdio character backend for the ARM virt platform.
//!
//! Behaves like QEMU's `-serial mon:stdio` (`-nographic`): the host TTY is put
//! in raw mode so Ctrl+C reaches the guest as 0x03, and Ctrl-A is an escape
//! prefix (`C-a x` exit, `C-a h` help, ...). See [`super::console_mux`].

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use helm_devices::CharBackend;

use super::console_mux::{ConsoleMux, MuxAction, HELP_TEXT};

/// Character backend that connects guest UART I/O to host stdout/stdin.
///
/// Stdin is read on a background thread into a channel so `read()` can poll
/// non-blockingly — some guest boot flows (e.g. the L4Re bootstrap's "press
/// key" prompt) block on console input with no timeout, so without this the
/// guest spins forever with no way for the host to satisfy the wait.
pub struct StdioCharBackend {
    rx: std::sync::mpsc::Receiver<u8>,
    /// `C-a t` state, shared with the reader thread. Cosmetic, host-only.
    timestamps: Arc<AtomicBool>,
    /// Set by `C-a x` on backends built with [`Self::with_reader`]; `new()`
    /// exits the process instead.
    exit_requested: Arc<AtomicBool>,
    started: Instant,
    at_line_start: bool,
    #[cfg(unix)]
    _raw: Option<super::raw_tty::RawModeGuard>,
}

fn console_print(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// `C-a x` on the real console: restore the terminal, say goodbye, exit.
/// QEMU does the same; the run loop has no cross-thread stop request to use.
fn terminate_process() -> ! {
    #[cfg(unix)]
    super::raw_tty::restore_terminal();
    console_print("\r\nhelm: Terminated\r\n");
    std::process::exit(0);
}

impl StdioCharBackend {
    /// The process console: stdin in raw mode (when it is a TTY) with the
    /// Ctrl-A escape keys; `C-a x` exits the process.
    pub fn new() -> Self {
        #[cfg(unix)]
        let raw = super::raw_tty::enter_raw_mode();
        #[allow(unused_mut)]
        let mut backend = Self::spawn(
            std::io::stdin(),
            Arc::new(AtomicBool::new(false)),
            Box::new(|| terminate_process()),
        );
        #[cfg(unix)]
        {
            backend._raw = raw;
        }
        backend
    }

    /// A backend fed from `reader` instead of stdin. Installs no raw mode,
    /// signal handler or atexit hook, so tests do not touch the terminal;
    /// `C-a x` only sets [`Self::exit_requested`].
    pub fn with_reader(reader: impl Read + Send + 'static) -> Self {
        let exit = Arc::new(AtomicBool::new(false));
        let flag = exit.clone();
        Self::spawn(
            reader,
            exit,
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        )
    }

    /// Whether `C-a x` was typed on a [`Self::with_reader`] backend.
    pub fn exit_requested(&self) -> bool {
        self.exit_requested.load(Ordering::SeqCst)
    }

    fn spawn(
        mut reader: impl Read + Send + 'static,
        exit_requested: Arc<AtomicBool>,
        on_exit: Box<dyn Fn() + Send>,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let timestamps = Arc::new(AtomicBool::new(false));
        let ts = timestamps.clone();
        std::thread::spawn(move || {
            let mut mux = ConsoleMux::new();
            let mut byte = [0u8; 1];
            loop {
                match reader.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                match mux.feed(byte[0]) {
                    MuxAction::Forward(b) => {
                        if tx.send(b).is_err() {
                            break;
                        }
                    }
                    MuxAction::None => {}
                    MuxAction::Exit => on_exit(),
                    MuxAction::Help => console_print(HELP_TEXT),
                    MuxAction::ToggleTimestamps => {
                        let on = !ts.load(Ordering::Relaxed);
                        ts.store(on, Ordering::Relaxed);
                        console_print(if on {
                            "\r\nconsole timestamps on\r\n"
                        } else {
                            "\r\nconsole timestamps off\r\n"
                        });
                    }
                    MuxAction::Break => {
                        console_print("\r\nC-a b: send break is not supported yet\r\n")
                    }
                    MuxAction::SaveDisk => {
                        console_print("\r\nC-a s: saving disk data is not supported\r\n")
                    }
                    MuxAction::Monitor => console_print(
                        "\r\nC-a c: helm has no monitor by design; use the Python API\r\n",
                    ),
                }
            }
        });
        Self {
            rx,
            timestamps,
            exit_requested,
            started: Instant::now(),
            at_line_start: true,
            #[cfg(unix)]
            _raw: None,
        }
    }

    fn timestamp_prefix(&self) -> String {
        let e = self.started.elapsed();
        format!("[{:04}.{:03}] ", e.as_secs(), e.subsec_millis())
    }
}

impl Default for StdioCharBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CharBackend for StdioCharBackend {
    fn write(&mut self, data: &[u8]) -> usize {
        let mut out = std::io::stdout();
        if self.timestamps.load(Ordering::Relaxed) {
            // Host-side decoration only; never visible to the guest.
            for line in data.split_inclusive(|&b| b == b'\n') {
                if self.at_line_start {
                    let _ = out.write_all(self.timestamp_prefix().as_bytes());
                }
                let _ = out.write_all(line);
                self.at_line_start = line.ends_with(b"\n");
            }
        } else {
            let _ = out.write_all(data);
            if let Some(&last) = data.last() {
                self.at_line_start = last == b'\n';
            }
        }
        let _ = out.flush();
        data.len()
    }
    fn read(&mut self) -> Option<u8> {
        self.rx.try_recv().ok()
    }
    fn can_write(&self) -> bool {
        true
    }
    fn can_read(&self) -> bool {
        true
    }
    fn needs_rx_poll(&self) -> bool {
        // Host keystrokes arrive on a background thread at arbitrary times.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Poll `read()` until `n` bytes arrive or the reader thread is done.
    fn collect(b: &mut StdioCharBackend, n: usize) -> Vec<u8> {
        let mut got = Vec::new();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while got.len() < n && Instant::now() < deadline {
            match b.read() {
                Some(x) => got.push(x),
                None => std::thread::sleep(std::time::Duration::from_millis(1)),
            }
        }
        got
    }

    // #373: the console forwarded raw stdin and had no Ctrl-A parser; the
    // guest must see Ctrl+C (0x03) and one literal Ctrl-A, nothing else extra.
    #[test]
    fn backend_forwards_ctrl_c_and_collapses_ctrl_a_ctrl_a() {
        let mut b =
            StdioCharBackend::with_reader(std::io::Cursor::new(b"ab\x03\x01\x01c".to_vec()));
        assert_eq!(collect(&mut b, 5), vec![b'a', b'b', 0x03, 0x01, b'c']);
    }

    // #373: C-a x must request exit and must not reach the guest.
    #[test]
    fn backend_ctrl_a_x_requests_exit_and_is_not_forwarded() {
        let mut b = StdioCharBackend::with_reader(std::io::Cursor::new(b"a\x01xb".to_vec()));
        assert_eq!(collect(&mut b, 2), vec![b'a', b'b']);
        assert!(b.exit_requested());
    }
}
