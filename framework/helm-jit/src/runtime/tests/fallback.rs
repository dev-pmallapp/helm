//! Interpreter fallback and compile-miss resolution tests.

use super::*;

#[test]
fn bounded_fallback_resumes_when_quantum_and_budget_remains() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 10,
        batch_result: Stop::Quantum,
        batch_consumed: 8,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };

    let result = run_bounded_interpreter_fallback(
        &mut host,
        32,
        JitRuntimeConfig {
            interp_fallback_batch_insns: 16,
            ..Default::default()
        },
    );

    assert_eq!(
        result,
        InterpreterFallback::Resume {
            consumed: 8,
            budget_remaining: 24,
        }
    );
}

#[test]
fn bounded_fallback_stops_on_non_resumable_reason() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 4,
        batch_result: Stop::Exit,
        batch_consumed: 6,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };

    let result = run_bounded_interpreter_fallback(
        &mut host,
        32,
        JitRuntimeConfig {
            interp_fallback_batch_insns: 16,
            ..Default::default()
        },
    );

    assert_eq!(
        result,
        InterpreterFallback::Stop {
            stop: Stop::Exit,
            consumed: 6,
            budget_remaining: 26,
        }
    );
}

#[test]
fn unsupported_start_fallback_updates_stats_and_restores_state_on_resume() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 10,
        batch_result: Stop::Quantum,
        batch_consumed: 5,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut flat_regs = [0u64; 4];
    let mut retired = 7;

    let result = handle_unsupported_start_fallback(
        &mut host,
        &mut flat_regs,
        &mut retired,
        32,
        Some("Adrp"),
        None,
        JitRuntimeConfig {
            interp_fallback_batch_insns: 16,
            ..Default::default()
        },
    );

    assert_eq!(
        result,
        InterpreterFallback::Resume {
            consumed: 5,
            budget_remaining: 27,
        }
    );
    assert_eq!(retired, 0);
    assert_eq!(flat_regs[0], 0xBEEF);
    assert_eq!(host.retired, 22);
    assert_eq!(host.prepare_calls, 1);
    assert_eq!(host.restore_calls, 1);
    assert_eq!(host.stats.fallback_count.get(), 1);
    assert_eq!(host.stats.fallback_insns.get(), 5);
    assert_eq!(host.stats.unsupported_block_starts.get(), 1);
    assert_eq!(host.stats.unsupported_opcodes.value("Adrp"), Some(1));
}

#[test]
fn unsupported_start_fallback_stops_when_restore_fails() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 2,
        batch_result: Stop::Quantum,
        batch_consumed: 4,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Err(Stop::Exit),
    };
    let mut flat_regs = [0u64; 4];
    let mut retired = 3;

    let result = handle_unsupported_start_fallback(
        &mut host,
        &mut flat_regs,
        &mut retired,
        20,
        None,
        None,
        JitRuntimeConfig {
            interp_fallback_batch_insns: 8,
            ..Default::default()
        },
    );

    assert_eq!(
        result,
        InterpreterFallback::Stop {
            stop: Stop::Exit,
            consumed: 4,
            budget_remaining: 16,
        }
    );
    assert_eq!(retired, 0);
    assert_eq!(flat_regs[0], 0xCAFE);
    assert_eq!(host.prepare_calls, 1);
    assert_eq!(host.restore_calls, 1);
    assert_eq!(host.stats.fallback_count.get(), 1);
    assert_eq!(host.stats.fallback_insns.get(), 4);
    assert_eq!(host.stats.unsupported_block_starts.get(), 1);
    assert!(host.stats.unsupported_opcodes.cardinality() == 0);
}

#[test]
fn handoff_to_interpreter_commits_retired_and_runs_remaining_budget() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 5,
        batch_result: Stop::Exit,
        batch_consumed: 11,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut flat_regs = [0u64; 4];
    let mut retired = 7;

    let stop = handoff_to_interpreter(&mut host, &mut flat_regs, &mut retired, 13);

    assert_eq!(stop, Stop::Exit);
    assert_eq!(retired, 0);
    assert_eq!(flat_regs[0], 0xCAFE);
    assert_eq!(host.retired, 23);
    assert_eq!(host.last_batch_limit, Some(13));
    assert_eq!(host.prepare_calls, 1);
    assert_eq!(host.restore_calls, 0);
}

#[test]
fn resolve_compile_miss_hands_off_when_decode_is_empty() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 9,
        batch_result: Stop::Exit,
        batch_consumed: 6,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut cache = JitCache::new();
    let mut flat_regs = [0u64; 4];
    let mut retired = 5;

    let result = resolve_aarch64_compile_miss::<_, MockBackend>(
        &mut host,
        &mut cache,
        None,
        None,
        0x1000,
        &[],
        &mut flat_regs,
        &mut retired,
        17,
        || None,
    );

    assert_eq!(result, CompileMissResolution::Stop { stop: Stop::Exit });
    assert_eq!(retired, 0);
    assert_eq!(flat_regs[0], 0xCAFE);
    assert_eq!(host.prepare_calls, 1);
    assert_eq!(host.last_batch_limit, Some(17));
}

#[test]
fn resolve_compile_miss_compiles_supported_block() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 0,
        batch_result: Stop::Quantum,
        batch_consumed: 0,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut cache = JitCache::new();
    let mut backend = MockBackend {
        result: Some(make_test_block(0x3000, 5)),
    };
    let mut flat_regs = [0u64; 4];
    let mut retired = 0;
    let insns = [Aarch64Insn::zeroed()];

    let result = resolve_aarch64_compile_miss(
        &mut host,
        &mut cache,
        Some(&mut backend),
        None,
        0x3000,
        &insns,
        &mut flat_regs,
        &mut retired,
        20,
        || None,
    );

    assert_eq!(result, CompileMissResolution::Cached { insn_count: 5 });
    assert_eq!(host.stats.blocks_compiled.get(), 1);
    assert!(cache.lookup(0x3000).is_some());
    assert_eq!(host.prepare_calls, 0);
}

#[test]
fn resolve_compile_miss_resumes_after_unsupported_start() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 3,
        batch_result: Stop::Quantum,
        batch_consumed: 4,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut cache = JitCache::new();
    let mut backend = MockBackend { result: None };
    let mut flat_regs = [0u64; 4];
    let mut retired = 2;
    let insns = [Aarch64Insn::zeroed()];

    let result = resolve_aarch64_compile_miss(
        &mut host,
        &mut cache,
        Some(&mut backend),
        None,
        0x4000,
        &insns,
        &mut flat_regs,
        &mut retired,
        19,
        || Some("Adrp".to_string()),
    );

    // Refusing a start interprets nothing: the caller must first let go
    // of the cache, which the interpreter may invalidate.
    let CompileMissResolution::Refused(rejected) = result else {
        panic!("expected a refused start");
    };
    assert_eq!(rejected.opcode.as_deref(), Some("Adrp"));
    assert_eq!(host.prepare_calls, 0);
    assert_eq!(host.last_batch_limit, None);
    assert_eq!(retired, 2);

    let result = resolve_rejected_start(
        &mut host,
        &mut flat_regs,
        &mut retired,
        19,
        rejected.opcode.as_deref(),
        rejected.reason,
        JitRuntimeConfig {
            interp_fallback_batch_insns: 8,
            ..Default::default()
        },
    );

    assert_eq!(
        result,
        CompileMissResolution::Resume {
            budget_remaining: 15,
        }
    );
    assert_eq!(retired, 0);
    assert_eq!(flat_regs[0], 0xBEEF);
    assert_eq!(host.prepare_calls, 1);
    assert_eq!(host.restore_calls, 1);
    assert_eq!(host.stats.fallback_count.get(), 1);
    assert_eq!(host.stats.unsupported_opcodes.value("Adrp"), Some(1));
}

/// A refused block start must be remembered: the second probe reports
/// `Rejected` with the same reason and opcode, so the dispatcher does not
/// decode and retry the same start on every visit. Issue #30.
#[test]
fn probe_reports_a_refused_block_start_as_rejected_with_its_reason() {
    struct RefusingBackend;
    impl JitBackend for RefusingBackend {
        fn compile_block(&mut self, _pc: u64, _insns: &[Aarch64Insn]) -> Option<CompiledBlock> {
            None
        }
        fn name(&self) -> &str {
            "refusing"
        }
        fn last_reject_reason(&self) -> Option<&'static str> {
            Some("test-reason")
        }
    }

    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 0,
        batch_result: Stop::Quantum,
        batch_consumed: 1,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut cache = JitCache::new();
    let mut backend = RefusingBackend;
    let mut flat_regs = [0u64; 4];
    let mut retired = 0;
    let insns = [Aarch64Insn::zeroed()];

    let _ = resolve_aarch64_compile_miss(
        &mut host,
        &mut cache,
        Some(&mut backend),
        None,
        0x8000,
        &insns,
        &mut flat_regs,
        &mut retired,
        16,
        || Some("Sys".to_string()),
    );

    let stats = JitPerfStats::default();
    match probe_block_cache(&mut cache, &stats, 0x8000) {
        BlockCacheProbe::Rejected(rejected) => {
            assert_eq!(rejected.reason, Some("test-reason"));
            assert_eq!(rejected.opcode.as_deref(), Some("Sys"));
        }
        BlockCacheProbe::Hit(_) | BlockCacheProbe::Miss => panic!("expected rejected start"),
    }
}

#[test]
fn resolve_compile_miss_uses_fallback_backend_before_interpreter() {
    let mut host = MockHost {
        stats: JitPerfStats::default(),
        retired: 0,
        batch_result: Stop::Exit,
        batch_consumed: 0,
        last_batch_limit: None,
        prepare_calls: 0,
        restore_calls: 0,
        restore_result: Ok(()),
    };
    let mut cache = JitCache::new();
    let mut primary = MockBackend { result: None };
    let mut fallback = MockBackend {
        result: Some(make_test_block(0x6000, 4)),
    };
    let mut flat_regs = [0u64; 4];
    let mut retired = 0;
    let insns = [Aarch64Insn::zeroed()];

    let result = resolve_aarch64_compile_miss(
        &mut host,
        &mut cache,
        Some(&mut primary),
        Some(&mut fallback),
        0x6000,
        &insns,
        &mut flat_regs,
        &mut retired,
        32,
        || Some("Ccmp".to_string()),
    );

    assert_eq!(result, CompileMissResolution::Cached { insn_count: 4 });
    assert_eq!(host.prepare_calls, 0);
    assert!(cache.lookup(0x6000).is_some());
}
