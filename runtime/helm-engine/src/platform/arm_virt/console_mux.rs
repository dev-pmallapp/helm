//! QEMU-style Ctrl-A escape-key parser for the stdio serial console.
//!
//! Pure and host-independent: it maps a stream of input bytes to actions and
//! knows nothing about terminals, threads or the guest.

/// The escape prefix, Ctrl-A (same as QEMU's default `-echr`).
pub const ESCAPE: u8 = 0x01;

/// What the console should do with one input byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxAction {
    /// Pass this byte to the guest.
    Forward(u8),
    /// Swallow the byte (escape prefix pending, or an unknown key was dropped).
    None,
    /// `C-a x`: terminate the simulator.
    Exit,
    /// `C-a h` / `C-a ?`: print the key list.
    Help,
    /// `C-a t`: toggle console timestamps.
    ToggleTimestamps,
    /// `C-a b`: send a serial break (not supported yet).
    Break,
    /// `C-a s`: save disk data (not supported).
    SaveDisk,
    /// `C-a c`: switch to the monitor (helm has none).
    Monitor,
}

/// Escape-sequence state machine.
#[derive(Debug, Default)]
pub struct ConsoleMux {
    escaped: bool,
}

impl ConsoleMux {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one byte typed by the user.
    pub fn feed(&mut self, byte: u8) -> MuxAction {
        if !self.escaped {
            if byte == ESCAPE {
                self.escaped = true;
                return MuxAction::None;
            }
            return MuxAction::Forward(byte);
        }
        self.escaped = false;
        match byte {
            ESCAPE => MuxAction::Forward(ESCAPE),
            b'x' => MuxAction::Exit,
            b'h' | b'?' => MuxAction::Help,
            b't' => MuxAction::ToggleTimestamps,
            b'b' => MuxAction::Break,
            b's' => MuxAction::SaveDisk,
            b'c' => MuxAction::Monitor,
            _ => MuxAction::None,
        }
    }
}

/// The `C-a h` key list, with `\r\n` line endings (the terminal is raw).
pub const HELP_TEXT: &str = "\r\n\
C-a h    print this help\r\n\
C-a x    exit emulator\r\n\
C-a t    toggle console timestamps\r\n\
C-a b    send break (not supported yet)\r\n\
C-a s    save disk data (not supported)\r\n\
C-a c    switch to monitor (helm has no monitor; use the Python API)\r\n\
C-a C-a  sends C-a\r\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn run(input: &[u8]) -> Vec<MuxAction> {
        let mut m = ConsoleMux::new();
        input.iter().map(|&b| m.feed(b)).collect()
    }

    // #373: Ctrl+C used to be turned into SIGINT by the host TTY and killed
    // helm; the mux must hand it to the guest like any other byte.
    #[test]
    fn ctrl_c_is_forwarded_to_the_guest_as_0x03() {
        assert_eq!(run(&[0x03]), vec![MuxAction::Forward(0x03)]);
    }

    // #373: no Ctrl-A escape existed, so C-a x could not exit.
    #[test]
    fn ctrl_a_x_requests_exit() {
        assert_eq!(run(&[0x01, b'x']), vec![MuxAction::None, MuxAction::Exit]);
    }

    // #373: C-a C-a must give the guest exactly one Ctrl-A, as QEMU does.
    #[test]
    fn ctrl_a_ctrl_a_sends_one_literal_ctrl_a() {
        assert_eq!(
            run(&[0x01, 0x01]),
            vec![MuxAction::None, MuxAction::Forward(0x01)]
        );
    }

    // #373: no help key existed.
    #[test]
    fn ctrl_a_h_requests_help() {
        assert_eq!(run(&[0x01, b'h'])[1], MuxAction::Help);
        assert_eq!(run(&[0x01, b'?'])[1], MuxAction::Help);
    }

    // #373: QEMU drops unknown keys after the prefix; they must not leak to
    // the guest, and the mux must leave escape state afterwards.
    #[test]
    fn unknown_key_after_ctrl_a_is_dropped() {
        assert_eq!(
            run(&[0x01, b'q', b'z']),
            vec![MuxAction::None, MuxAction::None, MuxAction::Forward(b'z')]
        );
    }

    // #373: every non-escape byte, including 0x1A (Ctrl+Z) and 0x1C (Ctrl+\),
    // passes through, also after a completed escape.
    #[test]
    fn plain_bytes_pass_through_unchanged() {
        let mut m = ConsoleMux::new();
        for b in [b'a', 0x03, 0x1a, 0x1c, 0x00, 0xff, b'\r'] {
            assert_eq!(m.feed(b), MuxAction::Forward(b));
        }
        m.feed(0x01);
        assert_eq!(m.feed(b't'), MuxAction::ToggleTimestamps);
        assert_eq!(m.feed(b'k'), MuxAction::Forward(b'k'));
    }
}
