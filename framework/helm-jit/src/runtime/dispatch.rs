//! Hot-path dispatch: cache probe, trace dispatch/recording, compile-on-miss and block execution.

use super::config::flush_full_arena;
use super::*;
use std::sync::Arc;

use helm_arch::Aarch64Insn;
use helm_stats::JitPerfStats;

use crate::backend::JitBackend;
use crate::block::CompiledBlock;
use crate::cache::{BlockKey, CacheLookup, JitCache, JitTier, PROMOTE_THRESHOLD};
use crate::regs::REG_PC;
use crate::trace::compiler::{note_trace_compiled, note_trace_executed, EXIT_GUARD_BASE};
use crate::trace::exit::handle_guard_exit_with_stats;
use crate::trace::exit::TraceCache;
use crate::trace::recorder::TraceRecorder;

/// Probe the JIT block cache and update shared hit/miss counters.
pub fn probe_block_cache(
    cache: &mut JitCache,
    stats: &JitPerfStats,
    key: impl Into<BlockKey>,
) -> BlockCacheProbe {
    let key = key.into();
    if let Some(hit) = cache.lookup_hot(key) {
        stats.block_cache_hits.inc();
        return BlockCacheProbe::Hit(hit);
    }
    stats.block_cache_misses.inc();
    match cache.rejected(key) {
        Some(rejected) => BlockCacheProbe::Rejected(*rejected),
        None => BlockCacheProbe::Miss,
    }
}

/// Probe the trace cache ahead of block-JIT execution.
///
/// This uses the future trace-dispatch call shape already needed by the hot
/// loop, but while `trace_dispatch_enabled` is false it only updates lookup
/// counters and reports that dispatch was skipped.
/// # Safety
///
/// `mem_ptr` must point to the active memory/context object expected by the
/// compiled trace entry stub for the current execution mode, and must remain
/// valid for the duration of the call.
#[allow(unsafe_code)]
pub unsafe fn dispatch_trace(
    cache: Option<&mut TraceCache>,
    stats: &JitPerfStats,
    pc: u64,
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
    config: JitRuntimeConfig,
) -> TraceDispatch {
    let Some(cache) = cache else {
        return TraceDispatch::NotAvailable;
    };

    if cache.lookup(pc).is_none() {
        stats.trace_cache_misses.inc();
        return TraceDispatch::Miss;
    }

    stats.trace_cache_hits.inc();
    if !config.trace_dispatch_enabled {
        return TraceDispatch::SkippedDisabled;
    }

    let mut retire_trace = false;
    let mut guard_info = None;
    let exit_code;

    {
        let trace = cache
            .lookup_mut(pc)
            .expect("trace lookup should stay stable");
        // A trace runs to its end unless a guard exits it: never enter one
        // that could retire more than the caller has left (#119).
        if u64::from(trace.insn_count) > *budget_remaining {
            return TraceDispatch::SkippedBudget;
        }
        note_trace_executed(stats);
        exit_code = unsafe { (trace.block.entry)(flat_regs.as_mut_ptr(), mem_ptr) };

        let retired_guest_insns = if exit_code == crate::block::EXIT_END_OF_BLOCK {
            u64::from(trace.insn_count)
        } else if exit_code >= EXIT_GUARD_BASE {
            let guard = handle_guard_exit_with_stats(trace, exit_code, stats)
                .expect("guard exit should resolve for compiled trace");
            flat_regs[REG_PC] = guard.resume_pc;
            retire_trace = guard.retire_trace;
            guard_info = Some(TraceGuardInfo {
                guard_id: guard.guard_id,
                resume_pc: guard.resume_pc,
                miss_count: guard.miss_count,
                retiring: guard.retire_trace,
                retired_guest_insns: guard.retired_guest_insns,
            });
            u64::from(guard.retired_guest_insns)
        } else {
            0
        };

        *retired = retired.saturating_add(retired_guest_insns);
        *budget_remaining = budget_remaining.saturating_sub(retired_guest_insns);
    }

    if retire_trace {
        cache.retire_with_stats(pc, stats);
    }

    TraceDispatch::Executed {
        exit_code,
        guard: guard_info,
    }
}

/// Decide whether the current executed block should be decoded and recorded as
/// part of a hot-trace candidate.
pub fn plan_aarch64_trace_recording(
    recorder: &mut TraceRecorder,
    start_pc: u64,
    next_pc: u64,
) -> TraceRecordPlan {
    let was_recording = recorder.is_recording();
    let started_now = next_pc <= start_pc && recorder.on_backward_branch(next_pc);
    if was_recording || (started_now && start_pc == next_pc) {
        TraceRecordPlan::DecodeCurrentBlock
    } else {
        TraceRecordPlan::Ignore
    }
}

/// Feed a decoded AArch64 block into the trace recorder and compile/cache the
/// completed trace when the recording closes.
pub fn record_aarch64_trace_candidate(
    recorder: &mut TraceRecorder,
    mut cache: Option<&mut TraceCache>,
    stats: &JitPerfStats,
    decoded_insns: &[Aarch64Insn],
) -> TraceRecordResult {
    let Some((trace_start, trace_insns)) = recorder.record_block(decoded_insns) else {
        return TraceRecordResult::Pending;
    };

    // Without a cache nothing would keep the trace, and compiling it needs an
    // arena; skip rather than map one per compile.
    let Some(trace_cache) = cache.as_deref_mut() else {
        return TraceRecordResult::CompileMiss;
    };
    let arena = Arc::clone(trace_cache.arena());
    // A nearly full arena is flushed by the next block-cache miss, which owns
    // the block cache; traces are optional, so just do not compile one now.
    if arena.needs_flush() {
        return TraceRecordResult::CompileMiss;
    }
    let Some(trace) = crate::trace::compiler::compile_trace(&arena, &trace_insns, trace_start)
    else {
        return TraceRecordResult::CompileMiss;
    };

    let insn_count = trace.insn_count;
    note_trace_compiled(stats, &trace);
    if let Some(cache) = cache {
        cache.insert(trace);
    }

    TraceRecordResult::Compiled {
        start_pc: trace_start,
        insn_count,
    }
}

/// Compile a decoded AArch64 block after a cache miss and insert it into the cache.
pub fn compile_block_on_miss<B: JitBackend + ?Sized>(
    cache: &mut JitCache,
    stats: &JitPerfStats,
    backend: &mut B,
    tier: JitTier,
    key: impl Into<BlockKey>,
    insns: &[Aarch64Insn],
) -> CompileOnMiss {
    let key = key.into();
    // Flush before compiling, not after failing: a half-full arena would
    // otherwise surface as a reject and keep the block interpreted for good.
    if cache.arena().needs_flush() {
        flush_full_arena(cache, stats);
    }
    let mut compiled = backend.compile_block(key.pc, insns);
    if compiled.is_none() && cache.arena().needs_flush() {
        // The arena filled under this compile (another tier shares it): that
        // is not a verdict on the block. Flush and try once more.
        flush_full_arena(cache, stats);
        compiled = backend.compile_block(key.pc, insns);
    }
    match compiled {
        Some(block) => {
            let insn_count = block.insn_count;
            stats.blocks_compiled.inc();
            stats.compiled_guest_insns.add(u64::from(insn_count));
            cache.insert_tagged(block, tier, key.page);
            cache.link_waiters(key);
            cache.link_exits(key);
            CompileOnMiss::Cached { insn_count }
        }
        None => CompileOnMiss::UnsupportedStart {
            reason: backend.last_reject_reason(),
        },
    }
}

/// Execute a cached compiled block and update shared execution counters.
///
/// # Safety
/// The compiled block entry must follow the JIT ABI for the provided flat
/// register slice and opaque memory pointer.
#[allow(unsafe_code)]
pub unsafe fn execute_compiled_block(
    stats: &JitPerfStats,
    block: &CompiledBlock,
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
) -> u64 {
    debug_assert!(
        block_is_current(block),
        "block compiled before an arena flush is about to run"
    );
    unsafe {
        execute_compiled_entry(
            stats,
            block.entry,
            block.insn_count,
            flat_regs,
            mem_ptr,
            retired,
            budget_remaining,
        )
    }
}

/// Whether `block`'s code is still in its arena: no flush since it was compiled.
pub(super) fn block_is_current(block: &CompiledBlock) -> bool {
    match (block.arena(), block.generation()) {
        (Some(arena), Some(generation)) => arena.generation() == generation,
        _ => true,
    }
}

/// Execute a cache hit without touching the block it came from (#126).
///
/// # Safety
/// As [`execute_compiled_block`].
#[allow(unsafe_code)]
pub(super) unsafe fn execute_cached(
    cache: &JitCache,
    stats: &JitPerfStats,
    hit: &CacheLookup,
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
) -> u64 {
    debug_assert!(
        cache.block_of(hit).is_some_and(block_is_current),
        "a cache hit is about to run a block that is gone or predates an arena flush"
    );
    unsafe {
        execute_compiled_entry(
            stats,
            hit.entry(),
            hit.insn_count(),
            flat_regs,
            mem_ptr,
            retired,
            budget_remaining,
        )
    }
}

/// Run the compiled code at `entry`, which retires at most `insn_count`
/// guest instructions, and account for what it retired.
///
/// # Safety
/// As [`execute_compiled_block`]; `entry` must stay mapped while it runs.
#[allow(unsafe_code)]
pub(super) unsafe fn execute_compiled_entry(
    stats: &JitPerfStats,
    entry: crate::block::JitBlockFn,
    insn_count: u32,
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
) -> u64 {
    // Start the per-exit retired slot at the chain bias rather than 0 (see
    // below). The bias is 0 unless fewer than a chain budget's worth of
    // instructions are left; only then can the block itself be too long.
    let bias = crate::block::chain_bias(*budget_remaining);
    if bias != 0 && u64::from(insn_count) > *budget_remaining {
        return crate::block::EXIT_BUDGET;
    }
    stats.blocks_executed.inc();
    // Starting the per-exit retired slot at the bias rather than 0 keeps
    // stale values from earlier blocks out of the count when the current
    // block doesn't set it, and makes chained exits stop jumping on once the
    // dispatch could not retire one more block without overrunning the
    // budget (#119). Every exit adds to the slot; the bias comes off below.
    if let Some(slot) = flat_regs.get_mut(crate::regs::REG_JIT_RETIRED) {
        *slot = bias;
    }
    let exit_code = entry(flat_regs.as_mut_ptr(), mem_ptr);
    // Re-zero XZR: stencils like SUBS_IMM (used for CMP) write their result
    // to rd which may be the XZR slot. Without this, the next block sees a
    // non-zero XZR and ORR-based MOV (MOV Xd, Xm = ORR Xd, XZR, Xm) breaks.
    if let Some(slot) = flat_regs.get_mut(crate::regs::REG_XZR) {
        *slot = 0;
    }
    // Use the actual retired count written by the exit path, falling back
    // to the compiled block count for blocks that don't set it (stencil,
    // trace, test stubs).
    let actual_retired = flat_regs
        .get(crate::regs::REG_JIT_RETIRED)
        .map_or(0, |slot| slot.saturating_sub(bias));
    // A faulting access exits before the block's own epilogue, so the count
    // it wrote is authoritative even when it is zero -- the faulting
    // instruction has not retired and the engine is about to re-run it
    // through the interpreter. Falling back to `insn_count` here would bill
    // the guest twice for it.
    let block_insns = if actual_retired > 0 || exit_code == crate::block::EXIT_EXCEPTION {
        actual_retired
    } else {
        u64::from(insn_count)
    };
    *retired = retired.saturating_add(block_insns);
    *budget_remaining = budget_remaining.saturating_sub(block_insns);
    exit_code
}

/// Attempt hot-tier promotion for a cached block and execute the promoted block.
///
/// # Safety
///
/// `mem_ptr` must point to a valid runtime memory/context object compatible
/// with the compiled block entry stubs being executed.
#[allow(unsafe_code)]
pub unsafe fn maybe_promote_and_execute<B: JitBackend + ?Sized>(
    cache: &mut JitCache,
    stats: &JitPerfStats,
    hot_backend: Option<&mut B>,
    pc: u64,
    exec_count: u32,
    tier: JitTier,
    decoded_insns: &[Aarch64Insn],
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
) -> PromotionResolution {
    if exec_count != PROMOTE_THRESHOLD || tier != JitTier::Stencil || decoded_insns.is_empty() {
        return PromotionResolution::NotPromoted;
    }

    let Some(hot_backend) = hot_backend else {
        return PromotionResolution::NotPromoted;
    };

    // The block being promoted is held by the caller, so the arena cannot be
    // reset here; the next block-cache miss flushes it.
    if cache.arena().needs_flush() {
        return PromotionResolution::NotPromoted;
    }

    let Some(promoted) = hot_backend.compile_block(pc, decoded_insns) else {
        return PromotionResolution::NotPromoted;
    };

    let _ = cache.promote(pc, promoted, JitTier::Dynasm);
    match probe_block_cache(cache, stats, pc) {
        BlockCacheProbe::Hit(hit) => PromotionResolution::Executed {
            exit_code: execute_cached(
                cache,
                stats,
                &hit,
                flat_regs,
                mem_ptr,
                retired,
                budget_remaining,
            ),
        },
        BlockCacheProbe::Miss | BlockCacheProbe::Rejected(_) => PromotionResolution::NotPromoted,
    }
}

/// Execute a probed cache hit, optionally attempting hot-tier promotion first.
///
/// # Safety
///
/// `mem_ptr` must point to a valid runtime memory/context object compatible
/// with the compiled block entry stub selected by `hit`.
#[allow(unsafe_code)]
pub unsafe fn execute_cache_hit<B: JitBackend + ?Sized>(
    cache: &mut JitCache,
    stats: &JitPerfStats,
    hit: CacheLookup,
    hot_backend: Option<&mut B>,
    pc: u64,
    promotion_insns: Option<&[Aarch64Insn]>,
    flat_regs: &mut [u64],
    mem_ptr: *mut u8,
    retired: &mut u64,
    budget_remaining: &mut u64,
) -> u64 {
    if let Some(decoded_insns) = promotion_insns {
        match maybe_promote_and_execute(
            cache,
            stats,
            hot_backend,
            pc,
            hit.exec_count,
            hit.tier,
            decoded_insns,
            flat_regs,
            mem_ptr,
            retired,
            budget_remaining,
        ) {
            PromotionResolution::Executed { exit_code } => return exit_code,
            PromotionResolution::NotPromoted => {}
        }
    }

    execute_cached(
        cache,
        stats,
        &hit,
        flat_regs,
        mem_ptr,
        retired,
        budget_remaining,
    )
}
