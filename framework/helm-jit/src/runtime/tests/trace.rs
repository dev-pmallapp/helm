//! Trace dispatch and recording tests.

// SAFETY: these tests call `dispatch_trace`, an `unsafe fn` whose contract is
// that the register and memory pointers are valid for the trace's accesses
// (the arrays and nulls passed here are), and they run JIT-compiled trace
// entries directly. Neither can be expressed without `unsafe`.
#![allow(unsafe_code)]

use super::*;

#[test]
fn trace_dispatch_tracks_hits_misses_and_disabled_state() {
    let stats = JitPerfStats::default();
    let mut flat_regs = [0u64; 8];
    let mut retired = 0;
    let mut budget_remaining = 12;

    assert_eq!(
        unsafe {
            dispatch_trace(
                None,
                &stats,
                0x1000,
                &mut flat_regs,
                std::ptr::null_mut(),
                &mut retired,
                &mut budget_remaining,
                DEFAULT_RUNTIME_CONFIG,
            )
        },
        TraceDispatch::NotAvailable
    );
    assert_eq!(stats.trace_cache_hits.get(), 0);
    assert_eq!(stats.trace_cache_misses.get(), 0);

    let mut cache = TraceCache::new();
    assert_eq!(
        unsafe {
            dispatch_trace(
                Some(&mut cache),
                &stats,
                0x1000,
                &mut flat_regs,
                std::ptr::null_mut(),
                &mut retired,
                &mut budget_remaining,
                DEFAULT_RUNTIME_CONFIG,
            )
        },
        TraceDispatch::Miss
    );
    assert_eq!(stats.trace_cache_hits.get(), 0);
    assert_eq!(stats.trace_cache_misses.get(), 1);

    cache.insert(make_test_trace(0x1000, 3));
    assert_eq!(
        unsafe {
            dispatch_trace(
                Some(&mut cache),
                &stats,
                0x1000,
                &mut flat_regs,
                std::ptr::null_mut(),
                &mut retired,
                &mut budget_remaining,
                DEFAULT_RUNTIME_CONFIG,
            )
        },
        TraceDispatch::SkippedDisabled
    );
    assert_eq!(stats.trace_cache_hits.get(), 1);
    assert_eq!(stats.trace_cache_misses.get(), 1);
    assert_eq!(stats.traces_executed.get(), 0);
    assert_eq!(retired, 0);
    assert_eq!(budget_remaining, 12);
}

#[test]
fn trace_dispatch_executes_enabled_trace_and_updates_budget() {
    let stats = JitPerfStats::default();
    let mut flat_regs = [0u64; 8];
    let mut retired = 1;
    let mut budget_remaining = 10;
    let mut cache = TraceCache::new();
    cache.insert(make_test_trace(0x1000, 3));

    assert_eq!(
        unsafe {
            dispatch_trace(
                Some(&mut cache),
                &stats,
                0x1000,
                &mut flat_regs,
                std::ptr::null_mut(),
                &mut retired,
                &mut budget_remaining,
                JitRuntimeConfig {
                    trace_dispatch_enabled: true,
                    ..Default::default()
                },
            )
        },
        TraceDispatch::Executed {
            exit_code: EXIT_END_OF_BLOCK,
            guard: None,
        }
    );
    assert_eq!(stats.trace_cache_hits.get(), 1);
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(retired, 4);
    assert_eq!(budget_remaining, 7);
}

#[test]
fn trace_dispatch_retires_trace_once_on_guard_threshold() {
    let stats = JitPerfStats::default();
    let mut flat_regs = [0u64; 64];
    let mut retired = 0;
    let mut budget_remaining = 8;
    let mut cache = TraceCache::new();
    cache.insert(make_test_guard_trace(
        0x1000,
        2,
        crate::trace::GUARD_MISS_THRESHOLD - 1,
    ));

    assert_eq!(
        unsafe {
            dispatch_trace(
                Some(&mut cache),
                &stats,
                0x1000,
                &mut flat_regs,
                std::ptr::null_mut(),
                &mut retired,
                &mut budget_remaining,
                JitRuntimeConfig {
                    trace_dispatch_enabled: true,
                    ..Default::default()
                },
            )
        },
        TraceDispatch::Executed {
            exit_code: EXIT_GUARD_BASE,
            guard: Some(TraceGuardInfo {
                guard_id: 0,
                resume_pc: 0x1020,
                miss_count: crate::trace::GUARD_MISS_THRESHOLD,
                retiring: true,
                retired_guest_insns: 2,
            }),
        }
    );
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(stats.trace_guard_exits.get(), 1);
    assert_eq!(stats.trace_retired.get(), 1);
    assert!(cache.lookup(0x1000).is_none());
    assert_eq!(flat_regs[REG_PC], 0x1020);
    assert_eq!(retired, 2);
    assert_eq!(budget_remaining, 6);
}

#[test]
fn plan_trace_recording_ignores_cold_or_forward_edges() {
    let mut recorder = TraceRecorder::default();

    assert_eq!(
        plan_aarch64_trace_recording(&mut recorder, 0x1000, 0x1004),
        TraceRecordPlan::Ignore
    );
    assert_eq!(
        plan_aarch64_trace_recording(&mut recorder, 0x1000, 0x1000),
        TraceRecordPlan::Ignore
    );
    assert!(!recorder.is_recording());
}

#[test]
fn plan_trace_recording_requests_decode_on_threshold_hit_and_active_recording() {
    let mut recorder = TraceRecorder::default();
    for _ in 0..crate::trace::TRACE_THRESHOLD {
        let plan = plan_aarch64_trace_recording(&mut recorder, 0x1000, 0x1000);
        if recorder.is_recording() {
            assert_eq!(plan, TraceRecordPlan::DecodeCurrentBlock);
            break;
        }
        assert_eq!(plan, TraceRecordPlan::Ignore);
    }

    assert!(recorder.is_recording());
    assert_eq!(
        plan_aarch64_trace_recording(&mut recorder, 0x1008, 0x100c),
        TraceRecordPlan::DecodeCurrentBlock
    );
}

#[test]
fn record_trace_candidate_compiles_and_caches_completed_trace() {
    let mut recorder = TraceRecorder::default();
    for _ in 0..crate::trace::TRACE_THRESHOLD {
        let _ = plan_aarch64_trace_recording(&mut recorder, 0x1000, 0x1000);
    }
    assert!(recorder.is_recording());

    let stats = JitPerfStats::default();
    let mut cache = TraceCache::new();
    let block0 = [make_add(0x1000), make_bcond(0x1004, 0x1008)];
    let block1 = [make_add(0x1008), make_bcond(0x100c, 0x1000)];

    assert_eq!(
        record_aarch64_trace_candidate(&mut recorder, Some(&mut cache), &stats, &block0,),
        TraceRecordResult::Pending
    );
    assert_eq!(stats.traces_compiled.get(), 0);
    assert!(cache.lookup(0x1000).is_none());

    assert_eq!(
        record_aarch64_trace_candidate(&mut recorder, Some(&mut cache), &stats, &block1,),
        TraceRecordResult::Compiled {
            start_pc: 0x1000,
            insn_count: 4,
        }
    );
    assert_eq!(stats.traces_compiled.get(), 1);
    assert_eq!(stats.trace_guest_insns.get(), 4);
    assert!(cache.lookup(0x1000).is_some());
    assert!(!recorder.is_recording());
}
