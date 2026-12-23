//! Tier promotion and cache-hit execution tests.

use super::*;

#[test]
fn maybe_promote_and_execute_replaces_stencil_block_and_runs_promoted_code() {
    let mut cache = JitCache::new();
    cache.insert(make_test_block(0x5000, 2));

    let stats = JitPerfStats::default();
    let mut backend = MockBackend {
        result: Some(make_test_block(0x5000, 5)),
    };
    let mut flat_regs = [0u64; 8];
    let mut retired = 3;
    let mut budget_remaining = 20;
    let insns = [Aarch64Insn::zeroed()];

    #[allow(unsafe_code)]
    let result = unsafe {
        maybe_promote_and_execute(
            &mut cache,
            &stats,
            Some(&mut backend),
            0x5000,
            PROMOTE_THRESHOLD,
            JitTier::Stencil,
            &insns,
            &mut flat_regs,
            std::ptr::null_mut(),
            &mut retired,
            &mut budget_remaining,
        )
    };

    assert_eq!(
        result,
        PromotionResolution::Executed {
            exit_code: EXIT_END_OF_BLOCK,
        }
    );
    assert_eq!(stats.block_cache_hits.get(), 1);
    assert_eq!(stats.blocks_executed.get(), 1);
    assert_eq!(retired, 8);
    assert_eq!(budget_remaining, 15);
    assert_eq!(cache.promotions(), 1);
}

#[test]
fn maybe_promote_and_execute_skips_when_not_hot_enough() {
    let mut cache = JitCache::new();
    let stats = JitPerfStats::default();
    let mut backend = MockBackend {
        result: Some(make_test_block(0x5000, 5)),
    };
    let mut flat_regs = [0u64; 8];
    let mut retired = 0;
    let mut budget_remaining = 10;
    let insns = [Aarch64Insn::zeroed()];

    #[allow(unsafe_code)]
    let result = unsafe {
        maybe_promote_and_execute(
            &mut cache,
            &stats,
            Some(&mut backend),
            0x5000,
            PROMOTE_THRESHOLD - 1,
            JitTier::Stencil,
            &insns,
            &mut flat_regs,
            std::ptr::null_mut(),
            &mut retired,
            &mut budget_remaining,
        )
    };

    assert_eq!(result, PromotionResolution::NotPromoted);
    assert_eq!(stats.block_cache_hits.get(), 0);
    assert_eq!(stats.blocks_executed.get(), 0);
    assert_eq!(retired, 0);
    assert_eq!(budget_remaining, 10);
    assert_eq!(cache.promotions(), 0);
}

#[test]
fn execute_cache_hit_runs_original_block_when_no_promotion_insns() {
    let mut cache = JitCache::new();
    cache.insert(make_test_block(0x6000, 3));
    let stats = JitPerfStats::default();
    let hit = match probe_block_cache(&mut cache, &stats, 0x6000) {
        BlockCacheProbe::Hit(hit) => hit,
        BlockCacheProbe::Miss | BlockCacheProbe::Rejected(_) => panic!("expected cache hit"),
    };
    let mut flat_regs = [0u64; 8];
    let mut retired = 1;
    let mut budget_remaining = 12;

    #[allow(unsafe_code)]
    let exit_code = unsafe {
        execute_cache_hit::<MockBackend>(
            &mut cache,
            &stats,
            hit,
            None,
            0x6000,
            None,
            &mut flat_regs,
            std::ptr::null_mut(),
            &mut retired,
            &mut budget_remaining,
        )
    };

    assert_eq!(exit_code, EXIT_END_OF_BLOCK);
    assert_eq!(stats.block_cache_hits.get(), 1);
    assert_eq!(stats.blocks_executed.get(), 1);
    assert_eq!(retired, 4);
    assert_eq!(budget_remaining, 9);
    assert_eq!(cache.promotions(), 0);
}

#[test]
fn execute_cache_hit_uses_promoted_block_when_available() {
    let mut cache = JitCache::new();
    cache.insert(make_test_block(0x7000, 2));
    for _ in 0..(PROMOTE_THRESHOLD - 1) {
        let _ = cache.lookup_hot(0x7000);
    }
    let stats = JitPerfStats::default();
    let hit = match probe_block_cache(&mut cache, &stats, 0x7000) {
        BlockCacheProbe::Hit(hit) => hit,
        BlockCacheProbe::Miss | BlockCacheProbe::Rejected(_) => panic!("expected cache hit"),
    };
    let mut backend = MockBackend {
        result: Some(make_test_block(0x7000, 5)),
    };
    let mut flat_regs = [0u64; 8];
    let mut retired = 0;
    let mut budget_remaining = 20;
    let insns = [Aarch64Insn::zeroed()];

    #[allow(unsafe_code)]
    let exit_code = unsafe {
        execute_cache_hit(
            &mut cache,
            &stats,
            hit,
            Some(&mut backend),
            0x7000,
            Some(&insns),
            &mut flat_regs,
            std::ptr::null_mut(),
            &mut retired,
            &mut budget_remaining,
        )
    };

    assert_eq!(exit_code, EXIT_END_OF_BLOCK);
    assert_eq!(stats.block_cache_hits.get(), 2);
    assert_eq!(stats.blocks_executed.get(), 1);
    assert_eq!(retired, 5);
    assert_eq!(budget_remaining, 15);
    assert_eq!(cache.promotions(), 1);
}
