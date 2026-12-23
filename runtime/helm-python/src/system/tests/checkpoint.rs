use super::*;

#[test]
fn checkpoint_roundtrip_restores_aarch64_visible_state() {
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
            a64.x[1] = 0x5678;
            a64.write_xsp(31, 0x7FFF_0000);
            a64.nzcv = 0xA000_0000;
        })
        .unwrap();

    Python::with_gil(|py| {
        let checkpoint = system.save_checkpoint(py).expect("save checkpoint");

        system
            .sim
            .as_mut()
            .unwrap()
            .with_a64_state_mut(|a64| {
                a64.pc = 0x9999;
                a64.x[0] = 0;
                a64.x[1] = 0;
                a64.write_xsp(31, 0);
                a64.nzcv = 0;
            })
            .unwrap();

        let restored = system
            .restore_checkpoint(checkpoint.as_bytes())
            .expect("restore checkpoint");
        assert!(restored >= 4);
    });

    let sim = system.sim.as_ref().unwrap();
    let a64 = sim.a64_state().unwrap();
    assert_eq!(a64.pc, 0x4000);
    assert_eq!(a64.x[0], 0x1234);
    assert_eq!(a64.x[1], 0x5678);
    assert_eq!(a64.current_sp(), 0x7FFF_0000);
    assert_eq!(a64.nzcv, 0xA000_0000);
}

#[cfg(feature = "instrumentation")]
#[test]
fn checkpoint_restores_debug_intent() {
    let mut system = system_with_sim(build_simulator(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.breakpoint(0x1000, "log").unwrap();
    system.watchpoint(0x2000, 16, "read").unwrap();

    let bp_id = system.breakpoints()[0].0;
    let wp_id = system.watchpoints()[0].0;
    system.enable_breakpoint(bp_id, false).unwrap();
    system.enable_watchpoint(wp_id, false).unwrap();

    Python::with_gil(|py| {
        let checkpoint = system.save_checkpoint(py).expect("save checkpoint");
        system.clear_breakpoints().unwrap();
        system.clear_watchpoints().unwrap();
        assert!(system.breakpoints().is_empty());
        assert!(system.watchpoints().is_empty());

        system
            .restore_checkpoint(checkpoint.as_bytes())
            .expect("restore checkpoint");
    });

    let bps = system.breakpoints();
    let wps = system.watchpoints();
    assert_eq!(bps.len(), 1);
    assert_eq!(bps[0].1, 0x1000);
    assert_eq!(bps[0].2, "log");
    assert!(!bps[0].3);

    assert_eq!(wps.len(), 1);
    assert_eq!(wps[0].1, 0x2000);
    assert_eq!(wps[0].2, 16);
    assert_eq!(wps[0].3, "read");
    assert!(!wps[0].5);
}
