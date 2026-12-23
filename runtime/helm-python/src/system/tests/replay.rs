use super::*;

#[cfg(feature = "instrumentation")]
#[test]
fn replay_plan_summarizes_checkpoint_and_stop_state() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(0x4000, vec![0x1F, 0x20, 0x03, 0xD5]);
    assert_eq!(system.run(1), "quantum");
    system.breakpoint(0x4004, "log").unwrap();
    system.watchpoint(0x2000, 8, "rw").unwrap();
    system.record_stop_state(helm_debug::RuntimeStopState {
        stop: helm_debug::RuntimeStopView::JitBreakpoint { pc: Some(0x4004) },
        last_native_hit: Some(helm_debug::NativeTriggerHitView::Breakpoint(
            helm_debug::BreakpointHitView {
                breakpoint_id: system.breakpoints()[0].0,
                addr: 0x4004,
                action: "log".to_string(),
            },
        )),
    });

    Python::with_gil(|py| {
        let checkpoint = system.save_checkpoint(py).expect("save checkpoint");
        let plan = system
            .replay_plan(py, checkpoint.as_bytes(), None, None)
            .expect("replay plan");

        assert_eq!(
            plan.get_item("target")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "native_breakpoint"
        );

        let checkpoint_any = plan.get_item("checkpoint").unwrap().unwrap();
        let checkpoint = checkpoint_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            checkpoint
                .get_item("version")
                .unwrap()
                .unwrap()
                .extract::<u32>()
                .unwrap(),
            1
        );
        assert_eq!(
            checkpoint
                .get_item("breakpoint_count")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            1
        );
        assert_eq!(
            checkpoint
                .get_item("watchpoint_count")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            1
        );

        let cut_point_any = plan.get_item("cut_point").unwrap().unwrap();
        let cut_point = cut_point_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            cut_point
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            cut_point
                .get_item("target")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "native_breakpoint"
        );

        let segment_any = plan.get_item("segment").unwrap().unwrap();
        let segment = segment_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            segment
                .get_item("start_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4000
        );
        assert_eq!(
            segment
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            segment
                .get_item("insn_delta")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );

        let steps = plan
            .get_item("steps")
            .unwrap()
            .unwrap()
            .extract::<Vec<String>>()
            .unwrap();
        assert!(steps
            .iter()
            .any(|step| step.contains("restore checkpoint version 1")));
        assert!(steps
            .iter()
            .any(|step| step.contains("seek the recorded cut point")));
        assert!(steps
            .iter()
            .any(|step| step.contains("re-run the recorded run window")));
        assert!(steps
            .iter()
            .any(|step| step.contains("re-establish 1 breakpoints and 1 watchpoints")));

        let inspection_any = plan.get_item("inspection").unwrap().unwrap();
        let inspection = inspection_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            inspection
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );

        let cut_points = system.cut_points(py, None);
        assert_eq!(cut_points.len(), 2);
        let segments = system.execution_segments(py, None);
        assert_eq!(segments.len(), 1);
    });
}

#[test]
fn replay_plan_can_select_non_latest_segment() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(
        0x4000,
        vec![
            0x1F, 0x20, 0x03, 0xD5, // nop
            0x1F, 0x20, 0x03, 0xD5, // nop
        ],
    );

    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let checkpoint = system.save_checkpoint(py).expect("save checkpoint");

        assert_eq!(system.run(1), "quantum");

        let plan = system
            .replay_plan(py, checkpoint.as_bytes(), None, Some(0))
            .expect("replay plan");

        assert_eq!(
            plan.get_item("target")
                .unwrap()
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "quantum"
        );

        let cut_any = plan.get_item("cut_point").unwrap().unwrap();
        let cut = cut_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            cut.get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );

        let segment_any = plan.get_item("segment").unwrap().unwrap();
        let segment = segment_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            segment
                .get_item("start_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4000
        );
        assert_eq!(
            segment
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            segment
                .get_item("insn_delta")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );

        let segments = system.execution_segments(py, None);
        assert_eq!(segments.len(), 2);
        let first_any = segments.get_item(0).unwrap();
        let first = first_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            first
                .get_item("history_index")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            0
        );
        assert_eq!(
            first
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
    });
}

#[test]
fn replay_plan_from_history_can_select_non_latest_checkpoint() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(0x4000, vec![0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5]);

    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let checkpoint_a = system.save_checkpoint(py).expect("checkpoint a");
        assert_eq!(checkpoint_a.as_bytes().len() > 0, true);
    });

    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let checkpoint_b = system.save_checkpoint(py).expect("checkpoint b");
        assert_eq!(checkpoint_b.as_bytes().len() > 0, true);

        let checkpoints = system.checkpoints(py, None);
        assert_eq!(checkpoints.len(), 2);
        let first_checkpoint_any = checkpoints.get_item(0).unwrap();
        let first_checkpoint = first_checkpoint_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            first_checkpoint
                .get_item("history_index")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            0
        );
        assert_eq!(
            first_checkpoint
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            first_checkpoint
                .get_item("insn_count")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );

        let plan = system
            .replay_plan_from_history(py, 0, None, Some(0))
            .expect("replay plan from history");

        let checkpoint_any = plan.get_item("checkpoint").unwrap().unwrap();
        let checkpoint = checkpoint_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            checkpoint
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );

        let segment_any = plan.get_item("segment").unwrap().unwrap();
        let segment = segment_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            segment
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
    });
}

#[test]
fn replay_plan_for_segment_recommends_checkpoint_anchor() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(0x4000, vec![0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5]);

    Python::with_gil(|py| {
        let initial = system.save_checkpoint(py).expect("initial checkpoint");
        assert!(!initial.as_bytes().is_empty());
    });

    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let mid = system.save_checkpoint(py).expect("mid checkpoint");
        assert!(!mid.as_bytes().is_empty());
    });

    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let plan = system
            .replay_plan_for_segment(py, 1, None, None)
            .expect("replay plan for segment");

        let checkpoint_any = plan.get_item("checkpoint").unwrap().unwrap();
        let checkpoint = checkpoint_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            checkpoint
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            checkpoint
                .get_item("insn_count")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );

        let segment_any = plan.get_item("segment").unwrap().unwrap();
        let segment = segment_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            segment
                .get_item("start_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            segment
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4008
        );
    });
}

#[test]
fn replay_anchor_candidates_rank_viable_pairs() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(0x4000, vec![0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5]);

    Python::with_gil(|py| {
        system.save_checkpoint(py).expect("checkpoint 0");
    });
    assert_eq!(system.run(1), "quantum");
    Python::with_gil(|py| {
        system.save_checkpoint(py).expect("checkpoint 1");
    });
    assert_eq!(system.run(1), "quantum");

    Python::with_gil(|py| {
        let candidates = system
            .replay_anchor_candidates(py, 1, None)
            .expect("anchor candidates");

        assert_eq!(candidates.len(), 2);
        let best_any = candidates.get_item(0).unwrap();
        let best = best_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            best.get_item("checkpoint_index")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            1
        );
        assert_eq!(
            best.get_item("insn_gap")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0
        );
        assert_eq!(
            best.get_item("exact_pc_match")
                .unwrap()
                .unwrap()
                .extract::<bool>()
                .unwrap(),
            true
        );

        let second_any = candidates.get_item(1).unwrap();
        let second = second_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            second
                .get_item("checkpoint_index")
                .unwrap()
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            0
        );
        assert_eq!(
            second
                .get_item("insn_gap")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );
    });
}

#[test]
fn replay_anchor_can_roundtrip_without_live_indices() {
    pyo3::prepare_freethreaded_python();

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
        })
        .unwrap();
    system.load_bytes(
        0x4000,
        vec![
            0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5,
        ],
    );

    let anchor_bytes = Python::with_gil(|py| {
        system.save_checkpoint(py).expect("checkpoint 0");
        assert_eq!(system.run(1), "quantum");
        system.save_checkpoint(py).expect("checkpoint 1");
        assert_eq!(system.run(1), "quantum");
        system
            .save_replay_anchor(py, 1, None, None)
            .expect("save anchor")
            .as_bytes()
            .to_vec()
    });

    Python::with_gil(|py| {
        system.save_checkpoint(py).expect("checkpoint 2");
        assert_eq!(system.run(1), "quantum");

        let plan = system
            .replay_plan_from_anchor(py, &anchor_bytes)
            .expect("replay plan from anchor");

        let checkpoint_any = plan.get_item("checkpoint").unwrap().unwrap();
        let checkpoint = checkpoint_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            checkpoint
                .get_item("pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            checkpoint
                .get_item("insn_count")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            1
        );

        let segment_any = plan.get_item("segment").unwrap().unwrap();
        let segment = segment_any.downcast::<PyDict>().unwrap();
        assert_eq!(
            segment
                .get_item("start_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4004
        );
        assert_eq!(
            segment
                .get_item("end_pc")
                .unwrap()
                .unwrap()
                .extract::<u64>()
                .unwrap(),
            0x4008
        );
    });
}
