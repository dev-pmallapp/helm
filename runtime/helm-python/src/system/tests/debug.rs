use super::*;

#[cfg(feature = "instrumentation")]
#[test]
fn breakpoint_and_watchpoint_use_native_debug_engines() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.breakpoint(0x1000, "break").expect("breakpoint");
    system.watchpoint(0x2000, 8, "write").expect("watchpoint");

    let breakpoints = system.breakpoints.as_ref().expect("native breakpoints");
    let watchpoints = system.watchpoints.as_ref().expect("native watchpoints");

    assert_eq!(breakpoints.lock().unwrap().count(), 1);
    assert_eq!(watchpoints.lock().unwrap().count(), 1);
    assert!(
        system.plugins.is_empty(),
        "native path should not install legacy plugins"
    );
}

#[cfg(feature = "instrumentation")]
#[test]
fn breakpoint_and_watchpoint_management_roundtrip() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.breakpoint(0x1000, "log").unwrap();
    system.watchpoint(0x2000, 8, "rw").unwrap();

    let bps = system.breakpoints();
    assert_eq!(bps.len(), 1);
    assert_eq!(bps[0].1, 0x1000);
    assert_eq!(bps[0].2, "log");
    assert!(bps[0].3);

    let wps = system.watchpoints();
    assert_eq!(wps.len(), 1);
    assert_eq!(wps[0].1, 0x2000);
    assert_eq!(wps[0].2, 8);
    assert_eq!(wps[0].3, "rw");
    assert_eq!(wps[0].4, "break");
    assert!(wps[0].5);

    assert!(system.enable_breakpoint(bps[0].0, false).unwrap());
    assert!(system.enable_watchpoint(wps[0].0, false).unwrap());
    assert!(!system.breakpoints()[0].3);
    assert!(!system.watchpoints()[0].5);

    assert!(system.remove_breakpoint(bps[0].0).unwrap());
    assert!(system.remove_watchpoint(wps[0].0).unwrap());
    assert!(system.breakpoints().is_empty());
    assert!(system.watchpoints().is_empty());
}

#[cfg(feature = "instrumentation")]
#[test]
fn debug_state_reports_native_trigger_views() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.breakpoint(0x1000, "log").unwrap();
    system.watchpoint(0x2000, 8, "rw").unwrap();
    let bp_id = system.breakpoints()[0].0;
    system.enable_breakpoint(bp_id, false).unwrap();

    Python::with_gil(|py| {
        let state = system.debug_state(py);
        let breakpoints = state
            .get_item("breakpoints")
            .unwrap()
            .unwrap()
            .extract::<Vec<(u32, u64, String, bool, u64)>>()
            .unwrap();
        let watchpoints = state
            .get_item("watchpoints")
            .unwrap()
            .unwrap()
            .extract::<Vec<(u32, u64, u64, String, String, bool)>>()
            .unwrap();

        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].1, 0x1000);
        assert_eq!(breakpoints[0].2, "log");
        assert!(!breakpoints[0].3);

        assert_eq!(watchpoints.len(), 1);
        assert_eq!(watchpoints[0].1, 0x2000);
        assert_eq!(watchpoints[0].3, "rw");
        assert_eq!(watchpoints[0].4, "break");
        assert!(watchpoints[0].5);
    });
}

#[cfg(feature = "instrumentation")]
#[test]
fn inspect_reports_registers_and_debug_state() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system
        .sim
        .as_mut()
        .unwrap()
        .with_a64_state_mut(|a64| {
            a64.pc = 0x4000;
            a64.x[0] = 0x1234;
            a64.write_xsp(31, 0x7FFF_0000);
            a64.nzcv = 0xA000_0000;
        })
        .unwrap();
    system.breakpoint(0x4000, "log").unwrap();
    system.watchpoint(0x2000, 8, "rw").unwrap();

    Python::with_gil(|py| {
        let inspection = system.inspect(py).expect("inspect");
        assert_eq!(
            inspection
                .get_item("arch")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "aarch64"
        );
        assert_eq!(
            inspection
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4000
        );

        let registers_any = inspection.get_item("registers").unwrap().unwrap();
        let registers = registers_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            registers
                .get_item("x0")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x1234
        );
        assert_eq!(
            registers
                .get_item("sp")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x7FFF_0000
        );

        let extras_any = inspection.get_item("extras").unwrap().unwrap();
        let extras = extras_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            extras
                .get_item("nzcv")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "0xa0000000"
        );

        let debug_state_any = inspection.get_item("debug_state").unwrap().unwrap();
        let debug_state = debug_state_any.downcast::<PyDict>().unwrap();
        let breakpoints = debug_state
            .get_item("breakpoints")
            .unwrap()
            .unwrap()
            .extract::<Vec<(u32, u64, String, bool, u64)>>()
            .unwrap();
        let watchpoints = debug_state
            .get_item("watchpoints")
            .unwrap()
            .unwrap()
            .extract::<Vec<(u32, u64, u64, String, String, bool)>>()
            .unwrap();
        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].1, 0x4000);
        assert_eq!(watchpoints.len(), 1);
        assert_eq!(watchpoints[0].1, 0x2000);
    });
}

#[test]
fn read_memory_returns_requested_range() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.load_bytes(0x100, vec![0xAA, 0xBB, 0xCC, 0xDD]);

    Python::with_gil(|py| {
        let bytes = system.read_memory(py, 0x101, 2, true).expect("read memory");
        assert_eq!(bytes.as_bytes(), &[0xBB, 0xCC]);

        // Functional mode has no MMU to consult, so `translate` must not
        // change the answer.
        let raw = system
            .read_memory(py, 0x101, 2, false)
            .expect("untranslated read");
        assert_eq!(raw.as_bytes(), &[0xBB, 0xCC]);
    });
}

#[test]
fn write_memory_roundtrips_through_read_memory() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    assert!(system
        .write_memory(0x200, vec![0x11, 0x22, 0x33, 0x44], true)
        .expect("write memory"));

    Python::with_gil(|py| {
        let bytes = system.read_memory(py, 0x200, 4, true).expect("read memory");
        assert_eq!(bytes.as_bytes(), &[0x11, 0x22, 0x33, 0x44]);
    });
}

#[test]
fn inspect_reports_device_state_for_arm_virt() {
    use helm_platform::BuiltInPlatform;

    let mut system = system_with_sim(helm_engine::build_simulator_from_request(
        helm_engine::SimulatorBuildRequest::new(
            Isa::AArch64,
            ExecMode::System,
            TimingChoice::VirtualTiming { ipc: 1.0 },
            BuiltInPlatform::ArmVirt.default_ram_base(),
            0x20_0000,
        )
        .with_platform(BuiltInPlatform::ArmVirt)
        .with_arm_virt_defaults(1, helm_engine::platform::arm_virt::ArmVirtGicVersion::V2),
    ));

    Python::with_gil(|py| {
        let inspection = system.inspect(py).expect("inspect");
        let devices_any = inspection.get_item("devices").unwrap().unwrap();
        let devices = devices_any.downcast::<PyDict>().unwrap();

        let uart_any = devices.get_item("uart").unwrap().unwrap();
        let uart = uart_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            uart.get_item("tx_count")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "0"
        );
        assert_eq!(
            uart.get_item("rx_empty")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "true"
        );

        let gic_any = devices.get_item("gicv2").unwrap().unwrap();
        let gic = gic_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            gic.get_item("pending_mask_1")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "0x00000000"
        );
    });
}

#[cfg(feature = "instrumentation")]
#[test]
fn stop_state_reports_native_watchpoint_hit_context() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.watchpoint(0x2000, 8, "write").unwrap();
    system.clear_native_trigger_hits();
    system
        .sim
        .as_mut()
        .unwrap()
        .probes_mut()
        .mem
        .notify(&helm_probe::MemAccessEvent {
            addr: 0x2000,
            size: 4,
            is_store: true,
            pc: 0x1000,
        });
    system.record_stop_state(helm_debug::RuntimeStopState {
        stop: helm_debug::RuntimeStopView::Quantum,
        last_native_hit: system.native_trigger_hit_snapshot(None),
    });

    Python::with_gil(|py| {
        let state = system.stop_state(py, None);
        assert_eq!(
            state
                .get_item("kind")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "quantum"
        );
        let native = state.get_item("last_native_hit").unwrap().unwrap();
        assert_eq!(
            native
                .get_item("kind")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "native_watchpoint"
        );
        assert_eq!(
            native
                .get_item("access")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "write"
        );
    });
}

#[test]
fn stop_state_is_tracked_per_debug_connection() {
    let mut system = system_with_sim(build_simulator(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.last_stop_by_runtime.insert(
        7,
        helm_debug::RuntimeStopState {
            stop: helm_debug::RuntimeStopView::Unsupported,
            last_native_hit: None,
        },
    );
    system.last_stop_by_runtime.insert(
        0,
        helm_debug::RuntimeStopState {
            stop: helm_debug::RuntimeStopView::Quantum,
            last_native_hit: None,
        },
    );

    Python::with_gil(|py| {
        let a64_state = system.stop_state(py, Some(7));
        assert_eq!(
            a64_state
                .get_item("kind")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "unsupported"
        );

        let rv_state = system.stop_state(py, Some(0));
        assert_eq!(
            rv_state
                .get_item("kind")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "quantum"
        );
    });
}
