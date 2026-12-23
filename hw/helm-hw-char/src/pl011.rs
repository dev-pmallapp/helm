//! ARM PL011 UART -- PrimeCell UART (PL011) Technical Reference Manual.
//!
//! Implements the PL011 register map as used on ARM Versatile, Realview,
//! and QEMU virt platforms. Connects to a [`CharBackend`] for actual I/O.
//!
//! # Register map (offsets from device base, 4-byte spacing)
//!
//! | Offset | Name      | R/W | Description                           |
//! |--------|-----------|-----|---------------------------------------|
//! | 0x000  | UARTDR    | RW  | Data register (TX write / RX read)    |
//! | 0x004  | UARTRSR   | RW  | Receive status / error clear          |
//! | 0x018  | UARTFR    | R   | Flag register                         |
//! | 0x020  | UARTILPR  | RW  | IrDA low-power counter                |
//! | 0x024  | UARTIBRD  | RW  | Integer baud rate divisor             |
//! | 0x028  | UARTFBRD  | RW  | Fractional baud rate divisor          |
//! | 0x02C  | UARTLCR_H | RW  | Line control register                 |
//! | 0x030  | UARTCR    | RW  | Control register                      |
//! | 0x034  | UARTIFLS  | RW  | Interrupt FIFO level select           |
//! | 0x038  | UARTIMSC  | RW  | Interrupt mask set/clear              |
//! | 0x03C  | UARTRIS   | R   | Raw interrupt status                  |
//! | 0x040  | UARTMIS   | R   | Masked interrupt status               |
//! | 0x044  | UARTICR   | W   | Interrupt clear register              |
//! | 0x048  | UARTDMACR | RW  | DMA control register                  |
//! | 0xFE0  | PeriphID0 | R   | Peripheral ID byte 0                  |
//! | 0xFE4  | PeriphID1 | R   | Peripheral ID byte 1                  |
//! | 0xFE8  | PeriphID2 | R   | Peripheral ID byte 2                  |
//! | 0xFEC  | PeriphID3 | R   | Peripheral ID byte 3                  |
//! | 0xFF0  | CellID0   | R   | PrimeCell ID byte 0                   |
//! | 0xFF4  | CellID1   | R   | PrimeCell ID byte 1                   |
//! | 0xFF8  | CellID2   | R   | PrimeCell ID byte 2                   |
//! | 0xFFC  | CellID3   | R   | PrimeCell ID byte 3                   |

use std::collections::VecDeque;

use helm_devices::{CharBackend, Device, InterruptPin};

// ── Register offsets ────────────────────────────────────────────────────────

const UARTDR: u64 = 0x000;
const UARTRSR: u64 = 0x004;
const UARTFR: u64 = 0x018;
const UARTILPR: u64 = 0x020;
const UARTIBRD: u64 = 0x024;
const UARTFBRD: u64 = 0x028;
const UARTLCR_H: u64 = 0x02C;
const UARTCR: u64 = 0x030;
const UARTIFLS: u64 = 0x034;
const UARTIMSC: u64 = 0x038;
const UARTRIS: u64 = 0x03C;
const UARTMIS: u64 = 0x040;
const UARTICR: u64 = 0x044;
const UARTDMACR: u64 = 0x048;

// Identification registers (PL011 r1p5)
const PERIPH_ID0: u64 = 0xFE0;
const PERIPH_ID1: u64 = 0xFE4;
const PERIPH_ID2: u64 = 0xFE8;
const PERIPH_ID3: u64 = 0xFEC;
const CELL_ID0: u64 = 0xFF0;
const CELL_ID1: u64 = 0xFF4;
const CELL_ID2: u64 = 0xFF8;
const CELL_ID3: u64 = 0xFFC;

// ── Flag register bits ──────────────────────────────────────────────────────

/// Receive FIFO empty.
const FR_RXFE: u32 = 1 << 4;
/// Transmit FIFO full.
#[allow(dead_code)]
const FR_TXFF: u32 = 1 << 5;
/// Receive FIFO full.
const FR_RXFF: u32 = 1 << 6;
/// Transmit FIFO empty.
const FR_TXFE: u32 = 1 << 7;

// ── Control register bits ───────────────────────────────────────────────────

/// UART enable.
const CR_UARTEN: u32 = 1 << 0;
/// Transmit enable.
const CR_TXE: u32 = 1 << 8;
/// Receive enable.
const CR_RXE: u32 = 1 << 9;

// ── Interrupt bits ──────────────────────────────────────────────────────────

/// Transmit interrupt.
const INT_TX: u32 = 1 << 5;
/// Receive interrupt.
const INT_RX: u32 = 1 << 4;

// ── Line control bits ───────────────────────────────────────────────────────

/// FIFO enable bit in LCR_H.
const LCR_H_FEN: u32 = 1 << 4;

// ── FIFO depth ──────────────────────────────────────────────────────────────

const FIFO_DEPTH: usize = 16;

// ── Pl011 ───────────────────────────────────────────────────────────────────

/// ARM PL011 UART device.
///
/// Implements the [`Device`] trait for MMIO access. Uses a [`CharBackend`]
/// for host-side serial I/O.
///
/// The device knows no base address or IRQ number -- those are platform
/// configuration concerns.
pub struct Pl011 {
    backend: Box<dyn CharBackend>,
    rx_fifo: VecDeque<u8>,
    rsr: u32,
    ilpr: u32,
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    cr: u32,
    ifls: u32,
    imsc: u32,
    ris: u32,
    dmacr: u32,
    /// Interrupt output pin.
    pub irq_out: InterruptPin,
    /// Total bytes transmitted. `PerfCounter` so the count flows
    /// directly into a `StatsRegistry` (`system.peripheral.uart.tx_bytes`)
    /// without snapshot copies. ZST when `helm-stats/stats` is off
    /// so the release build pays nothing per byte.
    pub tx_count: helm_stats::PerfCounter,
    /// Total bytes received (read from RX FIFO).
    pub rx_count: helm_stats::PerfCounter,
}

impl Pl011 {
    /// Create a new PL011 UART with the given character backend.
    pub fn new(backend: Box<dyn CharBackend>) -> Self {
        Self {
            backend,
            rx_fifo: VecDeque::with_capacity(FIFO_DEPTH),
            rsr: 0,
            ilpr: 0,
            ibrd: 0,
            fbrd: 0,
            lcr_h: 0,
            cr: CR_UARTEN | CR_TXE | CR_RXE,
            ifls: 0x12, // 1/2 full trigger level
            imsc: 0,
            ris: INT_TX, // TX FIFO starts empty
            dmacr: 0,
            irq_out: InterruptPin::new(),
            tx_count: helm_stats::PerfCounter::new(),
            rx_count: helm_stats::PerfCounter::new(),
        }
    }

    /// Whether FIFOs are enabled.
    fn fifo_enabled(&self) -> bool {
        self.lcr_h & LCR_H_FEN != 0
    }

    /// Effective FIFO depth.
    fn fifo_depth(&self) -> usize {
        if self.fifo_enabled() {
            FIFO_DEPTH
        } else {
            1
        }
    }

    /// Compute the flag register dynamically.
    fn compute_fr(&self) -> u32 {
        let mut fr = 0u32;
        if self.rx_fifo.is_empty() {
            fr |= FR_RXFE;
        }
        if self.rx_fifo.len() >= self.fifo_depth() {
            fr |= FR_RXFF;
        }
        // TX is always ready in simulation
        fr |= FR_TXFE;
        fr
    }

    /// Pull available data from the backend into the RX FIFO.
    ///
    /// Raises the receive interrupt when anything arrives. Without that an
    /// interrupt-driven guest driver never learns the FIFO became non-empty:
    /// `update_irq()` is otherwise only reached from the `UARTDR` read path,
    /// which *de*asserts, so the pin could only ever go down.
    fn fill_rx_fifo(&mut self) {
        let before = self.rx_fifo.len();
        while self.rx_fifo.len() < self.fifo_depth() {
            if let Some(byte) = self.backend.read() {
                self.rx_fifo.push_back(byte);
                self.ris |= INT_RX;
            } else {
                break;
            }
        }
        if self.rx_fifo.len() != before {
            self.update_irq();
        }
    }

    /// Whether this UART's backend delivers input asynchronously and so needs
    /// a periodic [`poll_backend()`](Self::poll_backend) from the event queue.
    pub fn needs_rx_poll(&self) -> bool {
        self.backend.needs_rx_poll()
    }

    /// Poll the character backend for host input outside of any MMIO access.
    ///
    /// `fill_rx_fifo()` otherwise only runs as a side effect of the guest
    /// reading a register, so a guest parked in WFI waiting for an RX
    /// interrupt would wait forever: no read means no fill, no fill means no
    /// interrupt, and no interrupt means no read. Driving this from the event
    /// queue breaks that cycle.
    pub fn poll_backend(&mut self) {
        self.fill_rx_fifo();
    }

    /// Whether the transmit FIFO is full.
    ///
    /// In simulation TX is always instant, so this always returns `false`.
    pub fn is_tx_full(&self) -> bool {
        false
    }

    /// Whether the receive FIFO is empty.
    pub fn is_rx_empty(&self) -> bool {
        self.rx_fifo.is_empty()
    }

    /// Update the IRQ pin based on masked interrupt status.
    fn update_irq(&mut self) {
        let pending = (self.ris & self.imsc) != 0;
        if pending {
            self.irq_out.assert();
        } else {
            self.irq_out.deassert();
        }
    }
}

impl Device for Pl011 {
    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        let val = match offset {
            UARTDR => {
                self.fill_rx_fifo();
                if let Some(byte) = self.rx_fifo.pop_front() {
                    self.rx_count.inc();
                    if self.rx_fifo.is_empty() {
                        self.ris &= !INT_RX;
                    }
                    self.update_irq();
                    byte as u32
                } else {
                    0
                }
            }
            UARTRSR => self.rsr,
            UARTFR => {
                self.fill_rx_fifo();
                self.compute_fr()
            }
            UARTILPR => self.ilpr,
            UARTIBRD => self.ibrd,
            UARTFBRD => self.fbrd,
            UARTLCR_H => self.lcr_h,
            UARTCR => self.cr,
            UARTIFLS => self.ifls,
            UARTIMSC => self.imsc,
            UARTRIS => {
                self.fill_rx_fifo();
                self.ris
            }
            UARTMIS => {
                self.fill_rx_fifo();
                self.ris & self.imsc
            }
            UARTDMACR => self.dmacr,
            // PL011 identification (r1p5, part 0x011)
            PERIPH_ID0 => 0x11,
            PERIPH_ID1 => 0x10,
            PERIPH_ID2 => 0x34,
            PERIPH_ID3 => 0x00,
            CELL_ID0 => 0x0D,
            CELL_ID1 => 0xF0,
            CELL_ID2 => 0x05,
            CELL_ID3 => 0xB1,
            _ => 0,
        };
        val as u64
    }

    fn write(&mut self, offset: u64, _size: usize, val: u64) {
        let val32 = val as u32;
        match offset {
            UARTDR => {
                // TX: write byte to backend
                if self.cr & CR_UARTEN != 0 && self.cr & CR_TXE != 0 {
                    let byte = val32 as u8;
                    self.backend.write(&[byte]);
                    self.tx_count.inc();
                }
                self.ris |= INT_TX; // TX FIFO empty (instant transmission)
                self.update_irq();
            }
            UARTRSR => {
                // Write clears error flags
                self.rsr = 0;
            }
            UARTILPR => self.ilpr = val32,
            UARTIBRD => self.ibrd = val32,
            UARTFBRD => self.fbrd = val32 & 0x3F,
            UARTLCR_H => {
                self.lcr_h = val32;
                // When FIFOs are disabled, flush to 1 entry
                if !self.fifo_enabled() {
                    self.rx_fifo.truncate(1);
                }
            }
            UARTCR => self.cr = val32,
            UARTIFLS => self.ifls = val32 & 0x3F,
            UARTIMSC => {
                self.imsc = val32;
                self.update_irq();
            }
            UARTICR => {
                // Write-1-to-clear raw interrupt bits
                self.ris &= !val32;
                self.update_irq();
            }
            UARTDMACR => self.dmacr = val32,
            _ => {} // Undefined / read-only registers are silently ignored
        }
    }

    fn region_size(&self) -> u64 {
        0x1000 // 4 KiB
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use helm_devices::BufferCharBackend;
    use std::sync::{Arc, Mutex};

    fn make_uart() -> Pl011 {
        Pl011::new(Box::new(BufferCharBackend::new()))
    }

    /// Minimal sink so `irq_out.is_asserted()` has a wire to report on --
    /// an unwired `InterruptPin` always reads as deasserted.
    struct NullSink;
    impl helm_devices::InterruptSink for NullSink {
        fn on_assert(&self, _wire_id: helm_devices::WireId) {}
        fn on_deassert(&self, _wire_id: helm_devices::WireId) {}
    }

    /// A PL011 with `rx` preloaded on its backend and its IRQ pin wired.
    fn uart_with_rx(rx: &[u8]) -> Pl011 {
        let mut backend = BufferCharBackend::new();
        backend.inject_rx(rx);
        let mut uart = Pl011::new(Box::new(backend));
        uart.irq_out.wire(0u32, Arc::new(NullSink));
        uart
    }

    #[test]
    fn identification_registers() {
        let mut uart = make_uart();
        assert_eq!(uart.read(PERIPH_ID0, 4), 0x11);
        assert_eq!(uart.read(PERIPH_ID1, 4), 0x10);
        assert_eq!(uart.read(PERIPH_ID2, 4), 0x34);
        assert_eq!(uart.read(CELL_ID0, 4), 0x0D);
    }

    /// Shared char backend using Arc<Mutex> for safe test-side access.
    struct SharedCharBackend {
        inner: Arc<Mutex<BufferCharBackend>>,
    }

    impl SharedCharBackend {
        fn new(inner: Arc<Mutex<BufferCharBackend>>) -> Self {
            Self { inner }
        }
    }

    impl CharBackend for SharedCharBackend {
        fn write(&mut self, data: &[u8]) -> usize {
            self.inner.lock().unwrap().write(data)
        }
        fn read(&mut self) -> Option<u8> {
            self.inner.lock().unwrap().read()
        }
        fn can_write(&self) -> bool {
            self.inner.lock().unwrap().can_write()
        }
        fn can_read(&self) -> bool {
            self.inner.lock().unwrap().can_read()
        }
    }

    #[test]
    fn tx_write_goes_to_backend() {
        let shared = Arc::new(Mutex::new(BufferCharBackend::new()));
        let backend = SharedCharBackend::new(Arc::clone(&shared));
        let mut uart = Pl011::new(Box::new(backend));

        uart.write(UARTDR, 4, b'H' as u64);
        uart.write(UARTDR, 4, b'i' as u64);

        let output = shared.lock().unwrap().drain_tx();
        assert_eq!(output, b"Hi");
    }

    #[test]
    fn rx_from_backend() {
        let mut backend = BufferCharBackend::new();
        backend.inject_rx(b"AB");
        let mut uart = Pl011::new(Box::new(backend));

        // Read first byte
        let a = uart.read(UARTDR, 4);
        assert_eq!(a, b'A' as u64);

        // Read second byte
        let b = uart.read(UARTDR, 4);
        assert_eq!(b, b'B' as u64);

        // FIFO empty -- should return 0
        let empty = uart.read(UARTDR, 4);
        assert_eq!(empty, 0);
    }

    #[test]
    fn flag_register_rx_empty() {
        let mut uart = make_uart();
        let fr = uart.read(UARTFR, 4) as u32;
        assert_ne!(fr & FR_RXFE, 0, "RX FIFO should be empty");
        assert_ne!(fr & FR_TXFE, 0, "TX FIFO should be empty");
    }

    #[test]
    fn flag_register_rx_not_empty() {
        let mut backend = BufferCharBackend::new();
        backend.inject_rx(b"X");
        let mut uart = Pl011::new(Box::new(backend));

        let fr = uart.read(UARTFR, 4) as u32;
        assert_eq!(fr & FR_RXFE, 0, "RX FIFO should not be empty");
    }

    #[test]
    fn interrupt_mask_and_clear() {
        let mut uart = make_uart();

        // TX interrupt should be raw-set on init
        let ris = uart.read(UARTRIS, 4) as u32;
        assert_ne!(ris & INT_TX, 0);

        // But masked interrupt should be 0 (mask is 0)
        let mis = uart.read(UARTMIS, 4) as u32;
        assert_eq!(mis, 0);

        // Enable TX interrupt mask
        uart.write(UARTIMSC, 4, INT_TX as u64);
        let mis = uart.read(UARTMIS, 4) as u32;
        assert_ne!(mis & INT_TX, 0);

        // Clear TX interrupt
        uart.write(UARTICR, 4, INT_TX as u64);
        let ris = uart.read(UARTRIS, 4) as u32;
        assert_eq!(ris & INT_TX, 0);
    }

    #[test]
    fn region_size() {
        let uart = make_uart();
        assert_eq!(uart.region_size(), 0x1000);
    }

    #[test]
    fn control_register_writable() {
        let mut uart = make_uart();
        uart.write(UARTCR, 4, 0);
        assert_eq!(uart.read(UARTCR, 4), 0);

        uart.write(UARTCR, 4, (CR_UARTEN | CR_TXE) as u64);
        assert_eq!(uart.read(UARTCR, 4), (CR_UARTEN | CR_TXE) as u64);
    }

    #[test]
    fn error_status_clear_on_write() {
        let mut uart = make_uart();
        // Writing to RSR should clear error flags
        uart.write(UARTRSR, 4, 0xFF);
        assert_eq!(uart.read(UARTRSR, 4), 0);
    }

    /// Regression: issue #674. `fill_rx_fifo()` set the raw RX status but
    /// never called `update_irq()`, so `irq_out` could only ever be
    /// *de*asserted (from the `UARTDR` read path). An interrupt-driven guest
    /// was never told the FIFO had become non-empty.
    #[test]
    fn arriving_data_asserts_rx_irq() {
        let mut uart = uart_with_rx(b"A");
        uart.write(UARTIMSC, 4, INT_RX as u64);
        assert!(!uart.irq_out.is_asserted(), "idle UART must not assert IRQ");

        uart.poll_backend();

        assert!(
            uart.irq_out.is_asserted(),
            "RX data arriving must assert irq_out when the RX interrupt is unmasked"
        );
    }

    /// The IRQ must drop again once the guest drains the byte, or the guest
    /// would re-enter the handler forever.
    #[test]
    fn draining_rx_fifo_deasserts_irq() {
        let mut uart = uart_with_rx(b"A");
        uart.write(UARTIMSC, 4, INT_RX as u64);
        uart.poll_backend();
        assert!(uart.irq_out.is_asserted());

        assert_eq!(uart.read(UARTDR, 4), u64::from(b'A'));

        assert!(
            !uart.irq_out.is_asserted(),
            "IRQ must drop once the RX FIFO is drained"
        );
    }

    /// A masked RX interrupt must not drive the pin, even though the raw
    /// status bit is still set.
    #[test]
    fn masked_rx_interrupt_does_not_assert_pin() {
        let mut uart = uart_with_rx(b"A");
        // IMSC left at 0 -- RX interrupt masked.
        uart.poll_backend();

        assert!(
            !uart.irq_out.is_asserted(),
            "masked interrupt must not assert"
        );
        assert_ne!(
            uart.read(UARTRIS, 4) & u64::from(INT_RX),
            0,
            "raw status still set"
        );
        assert_eq!(
            uart.read(UARTMIS, 4) & u64::from(INT_RX),
            0,
            "masked status clear"
        );
    }

    /// Regression: issue #674, second half. Host input must be collectable
    /// without the guest first performing an MMIO read -- otherwise a guest
    /// blocked waiting for the RX interrupt can never cause the fill that
    /// would raise it.
    #[test]
    fn poll_backend_collects_input_without_any_mmio_read() {
        let mut uart = uart_with_rx(b"hi");

        assert!(uart.is_rx_empty(), "nothing collected before polling");
        uart.poll_backend();

        assert!(
            !uart.is_rx_empty(),
            "poll_backend() must pull host input with no guest register access"
        );
        assert_eq!(uart.read(UARTDR, 4), u64::from(b'h'));
        assert_eq!(uart.read(UARTDR, 4), u64::from(b'i'));
    }

    // ── #121: register offsets as the PL011 TRM (ARM DDI 0183) places them ──
    //
    // Every register from UARTILPR on used to sit 4 bytes above its real
    // offset (ILPR at 0x24 instead of 0x20, ... ICR at 0x48 instead of 0x44).
    // The tests above go through this file's own `UART*` constants, so they
    // agreed with the wrong map and could not notice. A guest uses the TRM
    // offsets: Fiasco's `IMSC = RXIM` write (0x38) landed in IFLS, IMSC stayed
    // 0, and the receive interrupt never fired, so the L4Re console took no
    // input (#121). Output kept working because UARTDR (0x00) and UARTFR
    // (0x18) were right. These tests spell the offsets as literals on purpose.

    /// TRM offsets, written out rather than taken from the constants under test.
    const TRM_ILPR: u64 = 0x20;
    const TRM_IBRD: u64 = 0x24;
    const TRM_FBRD: u64 = 0x28;
    const TRM_LCR_H: u64 = 0x2C;
    const TRM_CR: u64 = 0x30;
    const TRM_IFLS: u64 = 0x34;
    const TRM_IMSC: u64 = 0x38;
    const TRM_RIS: u64 = 0x3C;
    const TRM_MIS: u64 = 0x40;
    const TRM_ICR: u64 = 0x44;
    const TRM_DMACR: u64 = 0x48;
    const RXIM: u64 = 1 << 4;
    const TXIM: u64 = 1 << 5;

    #[test]
    fn rx_interrupt_enabled_at_the_trm_imsc_offset_fires_when_input_arrives() {
        let mut uart = uart_with_rx(b"\r");
        uart.write(TRM_IMSC, 4, RXIM);
        assert_eq!(uart.read(TRM_IMSC, 4), RXIM, "IMSC reads back at 0x38");

        uart.poll_backend();

        assert!(
            uart.irq_out.is_asserted(),
            "a byte arriving with RXIM set at 0x38 must raise the RX interrupt"
        );
        assert_ne!(uart.read(TRM_RIS, 4) & RXIM, 0, "RIS at 0x3C shows RX");
        assert_ne!(uart.read(TRM_MIS, 4) & RXIM, 0, "MIS at 0x40 shows RX");
        assert_eq!(uart.read(UARTDR, 4), u64::from(b'\r'));
        assert!(!uart.irq_out.is_asserted(), "draining it drops the line");
    }

    #[test]
    fn icr_at_the_trm_offset_clears_a_pending_interrupt() {
        let mut uart = uart_with_rx(b"");
        uart.write(TRM_IMSC, 4, TXIM);
        uart.write(UARTDR, 4, u64::from(b'x'));
        assert!(
            uart.irq_out.is_asserted(),
            "TX done with TXIM set raises the line"
        );

        uart.write(TRM_ICR, 4, TXIM);

        assert!(
            !uart.irq_out.is_asserted(),
            "writing TXIC to ICR at 0x44 must clear the interrupt"
        );
        assert_eq!(uart.read(TRM_RIS, 4) & TXIM, 0);
    }

    #[test]
    fn cr_at_the_trm_offset_gates_transmission() {
        let shared = Arc::new(Mutex::new(BufferCharBackend::new()));
        let mut uart = Pl011::new(Box::new(SharedCharBackend::new(Arc::clone(&shared))));

        uart.write(TRM_CR, 4, 0); // UART disabled
        uart.write(UARTDR, 4, u64::from(b'a'));
        uart.write(TRM_CR, 4, 0x301); // UARTEN | TXE | RXE
        uart.write(UARTDR, 4, u64::from(b'b'));

        assert_eq!(
            shared.lock().unwrap().drain_tx(),
            b"b".to_vec(),
            "CR at 0x30 must stop transmission while UARTEN/TXE are clear, and allow it once set"
        );
        assert_eq!(uart.read(TRM_CR, 4), 0x301);
    }

    #[test]
    fn line_control_baud_and_fifo_registers_read_back_at_their_trm_offsets() {
        let mut uart = make_uart();
        for (offset, value) in [
            (TRM_ILPR, 0x12),
            (TRM_IBRD, 0x1A),
            (TRM_FBRD, 0x03),
            (TRM_LCR_H, 0x70), // WLEN = 8 bits, FEN
            (TRM_IFLS, 0x12),
            (TRM_DMACR, 0x03),
        ] {
            uart.write(offset, 4, value);
            assert_eq!(uart.read(offset, 4), value, "register at {offset:#x}");
        }
    }
}
