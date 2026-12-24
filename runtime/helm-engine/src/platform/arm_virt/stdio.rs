//! Host stdio character backend for the ARM virt platform.

use helm_devices::CharBackend;

/// Character backend that connects guest UART I/O to host stdout/stdin.
///
/// Stdin is read on a background thread into a channel so `read()` can poll
/// non-blockingly — some guest boot flows (e.g. the L4Re bootstrap's "press
/// key" prompt) block on console input with no timeout, so without this the
/// guest spins forever with no way for the host to satisfy the wait.
pub struct StdioCharBackend {
    rx: std::sync::mpsc::Receiver<u8>,
}

impl StdioCharBackend {
    pub fn new() -> Self {
        use std::io::Read;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            let mut byte = [0u8; 1];
            loop {
                match stdin.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(byte[0]).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { rx }
    }
}

impl Default for StdioCharBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CharBackend for StdioCharBackend {
    fn write(&mut self, data: &[u8]) -> usize {
        use std::io::Write;
        let _ = std::io::stdout().write_all(data);
        let _ = std::io::stdout().flush();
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
