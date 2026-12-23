//! Cache probe, compile-on-miss and block-execution tests.

use super::*;

#[test]
fn cache_probe_tracks_hits_and_misses() {
    let mut cache = JitCache::new();
    let stats = JitPerfStats::default();
    cache.insert(make_test_block(0x1000, 3));

    match probe_block_cache(&mut cache, &stats, 0x1000) {
        BlockCacheProbe::Hit(hit) => {
            assert_eq!(cache.block_of(&hit).unwrap().guest_pc, 0x1000);
            assert_eq!(hit.exec_count, 1);
        }
        BlockCacheProbe::Miss | BlockCacheProbe::Rejected(_) => panic!("expected cache hit"),
    }
    assert_eq!(stats.block_cache_hits.get(), 1);
    assert_eq!(stats.block_cache_misses.get(), 0);

    match probe_block_cache(&mut cache, &stats, 0x2000) {
        BlockCacheProbe::Hit(_) | BlockCacheProbe::Rejected(_) => {
            panic!("expected cache miss")
        }
        BlockCacheProbe::Miss => {}
    }
    assert_eq!(stats.block_cache_hits.get(), 1);
    assert_eq!(stats.block_cache_misses.get(), 1);
}

#[test]
fn compile_on_miss_caches_compiled_block() {
    let mut cache = JitCache::new();
    let stats = JitPerfStats::default();
    let mut backend = MockBackend {
        result: Some(make_test_block(0x3000, 5)),
    };
    let insns = [Aarch64Insn::zeroed()];

    let result = compile_block_on_miss(
        &mut cache,
        &stats,
        &mut backend,
        JitTier::Stencil,
        0x3000,
        &insns,
    );

    assert_eq!(result, CompileOnMiss::Cached { insn_count: 5 });
    assert_eq!(stats.blocks_compiled.get(), 1);
    assert_eq!(stats.compiled_guest_insns.get(), 5);
    assert!(cache.lookup(0x3000).is_some());
}

#[test]
fn compile_on_miss_reports_unsupported_start() {
    let mut cache = JitCache::new();
    let stats = JitPerfStats::default();
    let mut backend = MockBackend { result: None };
    let insns = [Aarch64Insn::zeroed()];

    let result = compile_block_on_miss(
        &mut cache,
        &stats,
        &mut backend,
        JitTier::Stencil,
        0x3000,
        &insns,
    );

    assert!(matches!(result, CompileOnMiss::UnsupportedStart { .. }));
    assert_eq!(stats.blocks_compiled.get(), 0);
    assert_eq!(stats.compiled_guest_insns.get(), 0);
    assert!(cache.lookup(0x3000).is_none());
}

#[test]
fn execute_compiled_block_updates_stats_and_budget() {
    let block = make_test_block(0x4000, 3);
    let stats = JitPerfStats::default();
    let mut flat_regs = [0u64; 8];
    let mut retired = 2;
    let mut budget_remaining = 10;

    #[allow(unsafe_code)]
    let exit_code = unsafe {
        execute_compiled_block(
            &stats,
            &block,
            &mut flat_regs,
            std::ptr::null_mut(),
            &mut retired,
            &mut budget_remaining,
        )
    };

    assert_eq!(exit_code, EXIT_END_OF_BLOCK);
    assert_eq!(stats.blocks_executed.get(), 1);
    assert_eq!(retired, 5);
    assert_eq!(budget_remaining, 7);
}
