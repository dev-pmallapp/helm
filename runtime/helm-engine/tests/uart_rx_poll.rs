//! The PL011 receive path must work without the guest touching the UART.
//!
//! Regression coverage for issue #674: host console input never reached the
//! guest. `fill_rx_fifo()` only ran as a side effect of a guest MMIO read and
//! never asserted `irq_out`, so an interrupt-driven guest (Fiasco, and hence
//! L4Linux) could never learn that input had arrived — no read meant no fill,
//! no fill meant no interrupt, and no interrupt meant nothing prompted a read.

use std::sync::{Arc, Mutex};

use helm_devices::{BufferCharBackend, CharBackend};
use helm_engine::platform::arm_virt::ArmVirtGicVersion;
use helm_engine::{ExecMode, HelmEngine, Isa};
use helm_timing::VirtualTiming;

const RAM_BASE: u64 = 0x4000_0000;
/// `B .` — branch to self, so the vCPU spins and simulated time advances
/// without running off the end of a finite instruction sled.
const B_SELF: u32 = 0x1400_0000;

/// Backend whose RX queue the test can feed while the engine owns the device.
struct SharedBackend {
    inner: Arc<Mutex<BufferCharBackend>>,
}

impl CharBackend for SharedBackend {
    fn write(&mut self, data: &[u8]) -> usize {
        self.inner.lock().unwrap().write(data)
    }
    fn read(&mut self) -> Option<u8> {
        self.inner.lock().unwrap().read()
    }
    fn can_write(&self) -> bool {
        true
    }
    fn can_read(&self) -> bool {
        true
    }
    /// Stands in for a real host console: the test feeds bytes in from the
    /// outside while the engine is running.
    fn needs_rx_poll(&self) -> bool {
        true
    }
}

fn build_engine() -> (HelmEngine<VirtualTiming>, Arc<Mutex<BufferCharBackend>>) {
    let shared = Arc::new(Mutex::new(BufferCharBackend::new()));
    let backend = SharedBackend {
        inner: Arc::clone(&shared),
    };
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        RAM_BASE,
        2 * 1024 * 1024,
    );
    engine
        .install_arm_virt_board(2, 1, ArmVirtGicVersion::V2, Box::new(backend))
        .expect("arm-virt board installation should succeed");

    // The vCPU starts at PC=0. Park it in a one-instruction infinite loop so
    // simulated time — and therefore the event queue — advances indefinitely
    // without the guest ever touching a UART register.
    engine
        .with_system_memory_mut(|sys| sys.ram.load_bytes(0, &B_SELF.to_le_bytes()))
        .expect("system memory should be present");

    (engine, shared)
}

#[test]
fn host_input_reaches_the_uart_without_any_guest_mmio_access() {
    let (mut engine, shared) = build_engine();

    // The guest executes only NOPs — it never touches a UART register.
    shared.lock().unwrap().inject_rx(b"\r");
    assert!(
        engine.uart_is_rx_empty().unwrap_or(false),
        "RX FIFO should start empty"
    );

    engine.run(1_000_000);

    assert_eq!(
        engine.uart_is_rx_empty(),
        Some(false),
        "the recurring receive poll must pull host input into the RX FIFO \
         even though the guest only spun in a branch loop"
    );
}

#[test]
fn receive_poll_keeps_running_across_quanta() {
    let (mut engine, shared) = build_engine();

    engine.run(1_000_000);
    assert_eq!(
        engine.uart_is_rx_empty(),
        Some(true),
        "nothing injected yet, so the FIFO stays empty"
    );

    // Input arriving long after boot must still be collected: the poll has to
    // re-arm itself rather than fire once.
    shared.lock().unwrap().inject_rx(b"x");
    engine.run(1_000_000);

    assert_eq!(
        engine.uart_is_rx_empty(),
        Some(false),
        "the poll must re-arm so late-arriving input is still collected"
    );
}
