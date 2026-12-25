//! Config, arena and dispatch-context preparation tests.

use super::*;

#[test]
fn prepare_aarch64_dispatch_context_sets_se_helper_slots() {
    let mut flat_regs = [0u64; crate::regs::REG_COUNT];
    let mut mem = FlatMem::new(0, 0x1000);
    let mut se_tlb = JitSeTlb::new();

    let ctx = prepare_aarch64_jit_dispatch_context(
        &mut flat_regs,
        Aarch64JitMemoryMode::Se {
            mem_ptr: (&raw mut mem).cast::<u8>(),
            se_tlb: &mut se_tlb,
        },
    );

    assert_eq!(ctx, (&raw mut mem).cast::<u8>());
    assert_eq!(
        flat_regs[REG_JIT_MEM_READ],
        helpers::jit_mem_read as *const () as u64
    );
    assert_eq!(
        flat_regs[REG_JIT_MEM_WRITE],
        helpers::jit_mem_write as *const () as u64
    );
    assert_eq!(flat_regs[REG_JIT_SE_TLB], se_tlb.entries.as_ptr() as u64);
}

#[test]
fn prepare_aarch64_dispatch_context_routes_fs_memory_to_the_host() {
    extern "C" fn read(_: *mut u8, _: u64, _: u32, _: *mut u64) -> u64 {
        0
    }
    extern "C" fn write(_: *mut u8, _: u64, _: u64, _: u32) -> u64 {
        0
    }
    let mut flat_regs = [u64::MAX; crate::regs::REG_COUNT];
    let mut host_mem = 0u8;
    let mem_ptr = std::ptr::from_mut(&mut host_mem);

    let ctx = prepare_aarch64_jit_dispatch_context(
        &mut flat_regs,
        Aarch64JitMemoryMode::Host {
            mem_ptr,
            read_fn: read,
            write_fn: write,
            fs_tlb: None,
        },
    );

    assert_eq!(ctx, mem_ptr);
    assert_eq!(flat_regs[REG_JIT_MEM_READ], read as *const () as u64);
    assert_eq!(flat_regs[REG_JIT_MEM_WRITE], write as *const () as u64);
    assert_eq!(
        flat_regs[REG_JIT_SE_TLB], 0,
        "no inline TLB unless the host provides one"
    );

    let mut tlb = helpers::JitFsTlb::new();
    let entries = tlb.entries.as_mut_ptr();
    prepare_aarch64_jit_dispatch_context(
        &mut flat_regs,
        Aarch64JitMemoryMode::Host {
            mem_ptr,
            read_fn: read,
            write_fn: write,
            fs_tlb: Some(entries),
        },
    );
    assert_eq!(flat_regs[REG_JIT_SE_TLB], entries as u64);
}

#[cfg(feature = "backend-dynasm")]
#[test]
fn ensure_aarch64_runtime_state_initializes_dynasm_mode() {
    let mut cache = None;
    let mut backend: Option<Box<dyn JitBackend>> = None;
    let mut hot_backend: Option<Box<dyn JitBackend>> = None;
    let mut trace_cache = None;
    let mut trace_recorder = None;

    let mode = ensure_aarch64_jit_runtime_state(
        &mut cache,
        &mut backend,
        &mut hot_backend,
        &mut trace_cache,
        &mut trace_recorder,
        Aarch64JitBackendPolicy::DynasmOnly,
        CodeMemory::Rwx,
    )
    .unwrap();

    assert_eq!(mode, Aarch64JitBackendMode::DynasmOnly);
    assert!(cache.is_some());
    assert_eq!(backend.as_ref().map(|b| b.name()), Some("dynasm"));
    assert!(hot_backend.is_none());
    assert!(trace_cache.is_some());
    assert!(trace_recorder.is_some());
}

#[cfg(all(feature = "backend-stencil", feature = "backend-dynasm"))]
#[test]
fn ensure_aarch64_runtime_state_initializes_tiered_mode() {
    let mut cache = None;
    let mut backend: Option<Box<dyn JitBackend>> = None;
    let mut hot_backend: Option<Box<dyn JitBackend>> = None;
    let mut trace_cache = None;
    let mut trace_recorder = None;

    let mode = ensure_aarch64_jit_runtime_state(
        &mut cache,
        &mut backend,
        &mut hot_backend,
        &mut trace_cache,
        &mut trace_recorder,
        Aarch64JitBackendPolicy::Tiered,
        CodeMemory::Rwx,
    )
    .unwrap();

    assert_eq!(mode, Aarch64JitBackendMode::Tiered);
    assert_eq!(backend.as_ref().map(|b| b.name()), Some("stencil"));
    assert_eq!(hot_backend.as_ref().map(|b| b.name()), Some("dynasm"));
    assert!(cache.is_some());
    assert!(trace_cache.is_some());
    assert!(trace_recorder.is_some());
}

#[cfg(feature = "backend-stencil")]
#[test]
fn ensure_aarch64_runtime_state_initializes_stencil_mode() {
    let mut cache = None;
    let mut backend: Option<Box<dyn JitBackend>> = None;
    let mut hot_backend: Option<Box<dyn JitBackend>> = None;
    let mut trace_cache = None;
    let mut trace_recorder = None;

    let mode = ensure_aarch64_jit_runtime_state(
        &mut cache,
        &mut backend,
        &mut hot_backend,
        &mut trace_cache,
        &mut trace_recorder,
        Aarch64JitBackendPolicy::StencilOnly,
        CodeMemory::Rwx,
    )
    .unwrap();

    assert_eq!(mode, Aarch64JitBackendMode::StencilOnly);
    assert_eq!(backend.as_ref().map(|b| b.name()), Some("stencil"));
    assert!(hot_backend.is_none());
    assert!(cache.is_some());
}

#[cfg(feature = "backend-stencil")]
#[test]
fn ensure_rv64_runtime_state_initializes_cache_and_backend() {
    let mut cache = None;
    let mut backend = None;

    ensure_rv64_jit_runtime_state(&mut cache, &mut backend, CodeMemory::Rwx).unwrap();
    assert!(cache.is_some());
    assert!(backend.is_some());
}

/// Compile `count` distinct one-instruction blocks through the runtime
/// miss path into a 64 KiB arena shared by `cache` and a dynasm backend.
#[cfg(feature = "backend-dynasm")]
fn fill_small_arena(count: u64) -> (JitCache, Arc<CodeArena>, JitPerfStats, Vec<CompileOnMiss>) {
    let arena = CodeArena::new(64 * 1024).expect("map arena");
    let mut cache = JitCache::with_arena(Arc::clone(&arena));
    let mut backend = crate::dynasm::DynasmBackend::with_arena(Arc::clone(&arena));
    let stats = JitPerfStats::default();
    let mut results = Vec::new();
    for i in 0..count {
        let pc = 0x1000 + i * 4;
        results.push(compile_block_on_miss(
            &mut cache,
            &stats,
            &mut backend,
            JitTier::Dynasm,
            pc,
            &[make_add(pc)],
        ));
    }
    (cache, arena, stats, results)
}

/// Issue #105: once blocks were packed into one bounded arena, a full
/// arena made `compile_block` return `None`, which the miss path records
/// as a reject -- so past the first few thousand blocks the guest would
/// have been interpreted for good. A full arena must flush, not reject.
#[cfg(feature = "backend-dynasm")]
#[test]
fn a_full_arena_flushes_and_compiles_instead_of_rejecting() {
    let (cache, arena, stats, results) = fill_small_arena(3000);
    assert!(
        results
            .iter()
            .all(|r| matches!(r, CompileOnMiss::Cached { .. })),
        "a miss was refused instead of flushing the arena"
    );
    assert!(arena.generation() > 0, "the arena never filled up");
    assert_eq!(stats.arena_flushes.get(), arena.generation());
    assert_eq!(stats.blocks_compiled.get(), 3000);
    assert!(
        cache.rejected(BlockKey::from(0x1000 + 2999 * 4)).is_none(),
        "a reject was recorded"
    );
}

/// Issue #105: a flush resets the arena, so every earlier block's code is
/// about to be overwritten. A block left in the cache would run whatever
/// was compiled over it. The flush must drop them all.
#[cfg(feature = "backend-dynasm")]
#[test]
fn blocks_from_before_an_arena_flush_are_gone_from_the_cache() {
    let (cache, arena, _stats, _) = fill_small_arena(1);
    assert!(cache.lookup(0x1000).is_some(), "the first block is cached");
    drop((cache, arena));

    let (cache, arena, _stats, _) = fill_small_arena(3000);
    assert!(arena.generation() > 0);
    let early = (0..16u64).filter(|i| cache.lookup(0x1000 + i * 4).is_some());
    assert_eq!(
        early.count(),
        0,
        "blocks from an earlier generation survive"
    );
    let newest = cache.lookup(0x1000 + 2999 * 4).expect("newest block");
    assert_eq!(newest.generation(), Some(arena.generation()));
}

/// Issue #105: with one arena per tier a chain between a baseline block
/// and a hot-tier block could exceed `jmp rel32` reach (and a flush could
/// not free both). Every tier must compile into the cache's arena.
#[cfg(all(feature = "backend-stencil", feature = "backend-dynasm"))]
#[test]
fn baseline_and_hot_tier_share_one_arena() {
    let mut cache = None;
    let mut backend: Option<Box<dyn JitBackend>> = None;
    let mut hot_backend: Option<Box<dyn JitBackend>> = None;
    let mut trace_cache = None;
    let mut trace_recorder = None;
    let mode = ensure_aarch64_jit_runtime_state(
        &mut cache,
        &mut backend,
        &mut hot_backend,
        &mut trace_cache,
        &mut trace_recorder,
        Aarch64JitBackendPolicy::Tiered,
        CodeMemory::Rwx,
    )
    .unwrap();
    assert_eq!(mode, Aarch64JitBackendMode::Tiered);

    let insns = [make_add(0x1000)];
    let baseline = backend
        .as_mut()
        .and_then(|b| b.compile_block(0x1000, &insns))
        .expect("baseline block");
    let hot = hot_backend
        .as_mut()
        .and_then(|b| b.compile_block(0x1000, &insns))
        .expect("hot-tier block");

    let arena = cache.as_mut().expect("cache").arena().clone();
    assert!(arena.contains(baseline.entry as *const u8));
    assert!(arena.contains(hot.entry as *const u8));
    let trace_arena = trace_cache.as_mut().expect("trace cache").arena().clone();
    assert!(Arc::ptr_eq(&arena, &trace_arena));
}

/// Compile a `cbnz x0, +0x10` block and its target (`add x2, x2, 1`) with
/// the runtime's own backend and arena, chain them, and return the byte at
/// the patched exit (read through the executable view) and the X2 the
/// chained pair leaves behind.
// SAFETY (allow below): the helper reads a byte of the patched RX code and
// calls the JIT-compiled block entry with a valid register array; running
// generated code is inherently `unsafe`.
#[allow(unsafe_code)]
#[cfg(feature = "backend-dynasm")]
fn chain_two_blocks(memory: CodeMemory) -> (u8, u64) {
    let mut cache = None;
    let mut backend: Option<Box<dyn JitBackend>> = None;
    let mut hot_backend: Option<Box<dyn JitBackend>> = None;
    let mut trace_cache = None;
    let mut trace_recorder = None;
    ensure_aarch64_jit_runtime_state(
        &mut cache,
        &mut backend,
        &mut hot_backend,
        &mut trace_cache,
        &mut trace_recorder,
        Aarch64JitBackendPolicy::DynasmOnly,
        memory,
    )
    .unwrap();
    let cache = cache.as_mut().unwrap();
    assert_eq!(cache.arena().mode(), memory);

    let mut cbnz = Instruction::zeroed();
    cbnz.opcode = Opcode::Cbnz;
    cbnz.pc = 0x1000;
    cbnz.imm = 0x10;
    cbnz.sf = true;
    let mut add = make_add(0x1010);
    add.rd = 2;
    add.rn = 2;
    add.imm = 1;
    add.sf = true;
    let backend = backend.as_mut().unwrap();
    let source = backend.compile_block(0x1000, &[cbnz]).unwrap();
    let target = backend.compile_block(0x1010, &[add]).unwrap();
    cache.insert(source);
    cache.insert(target);
    cache.link_waiters(0x1010);

    let source = cache.lookup(0x1000).unwrap();
    let site = source
        .patch_sites
        .iter()
        .find(|s| s.target_pc == 0x1010)
        .expect("taken exit");
    assert!(site.linked);
    let patched = unsafe { *source.code_rx().unwrap().add(site.byte_offset) };

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 1;
    let exit = unsafe { (source.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    (patched, regs[2])
}

/// Issue #107: a chain patch is written through the RW view, so the CPU
/// only runs the new `jmp` if the RX view shows it. Chaining in a
/// split-wx arena must behave exactly as in an RWX one.
#[cfg(feature = "backend-dynasm")]
#[test]
fn split_wx_chained_blocks_run_like_rwx() {
    let rwx = chain_two_blocks(CodeMemory::Rwx);
    let split = chain_two_blocks(CodeMemory::SplitWx);
    assert_eq!(split.0, 0xE9, "patch site must read back as jmp rel32");
    assert_eq!(split, rwx);
    assert_eq!(split.1, 1, "the chained target must run");
}
