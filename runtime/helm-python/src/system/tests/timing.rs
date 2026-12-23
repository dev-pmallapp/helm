use super::*;

#[test]
fn current_cycles_defaults_to_zero_when_uninstantiated() {
    let system = HelmSystem {
        timing: "virtual".into(),
        mode: "functional".into(),
        ipc: 1.0,
        num_cpus: 1,
        gic_version: "v3".into(),
        sim: None,
        exited: false,
        exit_code_val: 0,
        plugins: Vec::new(),
        breakpoints: None,
        watchpoints: None,
        native_trigger_state: None,
        last_stop_default: helm_debug::RuntimeStopState::default(),
        last_stop_by_runtime: HashMap::new(),
        cut_points_default: Vec::new(),
        cut_points_by_runtime: HashMap::new(),
        segment_history_default: Vec::new(),
        segment_history_by_runtime: HashMap::new(),
        checkpoint_history_default: Vec::new(),
        checkpoint_history_by_runtime: HashMap::new(),
    };

    assert_eq!(system.current_cycles(), 0);
}

#[test]
fn current_cycles_tracks_virtual_timing_progress() {
    let mut system = system_with_sim(build_simulator(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    system.load_bytes(
        0x100,
        [
            0x13, 0x00, 0x00, 0x00, // nop
            0x13, 0x00, 0x00, 0x00, // nop
            0x13, 0x00, 0x00, 0x00, // nop
        ]
        .to_vec(),
    );
    system.set_pc(0x100);

    assert_eq!(system.current_cycles(), 0);
    assert_eq!(system.run(3), "quantum");
    assert_eq!(system.current_cycles(), 3);
}

#[test]
fn current_cycles_tracks_virtual_fractional_ipc_progress() {
    let mut system = system_with_sim(build_simulator(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 4.0 },
        0,
        0x2000,
    ));

    system.load_bytes(
        0x100,
        [
            0x13, 0x00, 0x00, 0x00, // nop
            0x13, 0x00, 0x00, 0x00, // nop
            0x13, 0x00, 0x00, 0x00, // nop
            0x13, 0x00, 0x00, 0x00, // nop
        ]
        .to_vec(),
    );
    system.set_pc(0x100);

    assert_eq!(system.run(3), "quantum");
    assert_eq!(system.current_cycles(), 0);
    assert_eq!(system.run(1), "quantum");
    assert_eq!(system.current_cycles(), 1);
}

#[test]
fn current_cycles_tracks_interval_timing_progress() {
    let mut system = system_with_sim(build_simulator(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::IntervalTiming {
            ipc: 2.0,
            interval_len: 8,
            mem_model: TimingMemModelConfig::default(),
        },
        0,
        0x2000,
    ));

    system.load_bytes(
        0x100,
        [
            0x23, 0x22, 0x00, 0x00, // sw x0, 4(x0)
            0x83, 0x20, 0x40, 0x00, // lw x1, 4(x0)
            0x63, 0x04, 0x00, 0x00, // beq x0, x0, +8
        ]
        .to_vec(),
    );
    system.set_pc(0x100);

    assert_eq!(system.run(3), "quantum");
    assert_eq!(system.current_cycles(), 12);
}

#[test]
fn parse_timing_interval_accepts_cache_overrides() {
    let parsed = parse_timing(
            "interval:interval_len=256,l1d_size=64KiB,l1d_assoc=4,l1d_line=128,l2_size=1MiB,l2_assoc=16,l2_line=128",
            2.0,
        )
        .unwrap();

    match parsed {
        TimingChoice::IntervalTiming {
            ipc,
            interval_len,
            mem_model,
        } => {
            assert_eq!(ipc, 2.0);
            assert_eq!(interval_len, 256);
            assert_eq!(mem_model.l1d.size_bytes, 64 * 1024);
            assert_eq!(mem_model.l1d.assoc, 4);
            assert_eq!(mem_model.l1d.line_size, 128);
            assert_eq!(mem_model.l2.size_bytes, 1024 * 1024);
            assert_eq!(mem_model.l2.assoc, 16);
            assert_eq!(mem_model.l2.line_size, 128);
        }
        other => panic!("unexpected timing choice: {other:?}"),
    }
}

// ── Device introspection tests ──────────────────────────────────────
