//! Compiled translation block wrapper.

#![allow(missing_docs, unsafe_code)]

use crate::arena::CodeArena;
use std::any::Any;
use std::pin::Pin;
use std::sync::Arc;

/// Exit codes returned by JIT-compiled blocks in `rax`.
pub const EXIT_END_OF_BLOCK: u64 = 0;
pub const EXIT_SYSCALL: u64 = 1;
/// Block hit a memory fault during execution.
pub const EXIT_EXCEPTION: u64 = 2;
/// Block performed an EL transition (SVC/HVC/SMC/ERET/BRK in FS mode).
/// Arch state (PC, SPSR, ELR, CurrentEL, etc.) was updated by the helper.
/// JIT loop should rebuild dispatch context and continue.
pub const EXIT_EL_CHANGE: u64 = 3;
/// Block encountered a PSCI call that the engine must handle.
/// X0-X3 contain PSCI arguments.
pub const EXIT_PSCI: u64 = 4;
/// WFI instruction -- JIT should yield to the engine.
pub const EXIT_WFI: u64 = 5;
/// Guest requested exit (PSCI SYSTEM_OFF/SYSTEM_RESET).
pub const EXIT_EXIT: u64 = 6;
/// Never returned by compiled code: the dispatcher did not enter the block,
/// because it holds more instructions than the caller's budget has left
/// (#119). Nothing retired and PC is unchanged; the caller finishes the
/// budget in the interpreter.
pub const EXIT_BUDGET: u64 = 7;

/// Maximum guest instructions that may retire through block chaining before
/// the JIT bails out to the runtime for a budget check.  Prevents infinite
/// loops when a tight guest loop chains back to itself.
pub const MAX_CHAIN_BUDGET: i32 = 4096;

/// Most guest instructions one compiled block holds, in any backend: the
/// decoder stops a block there, and the dynasm backend compiles no more.
/// [`chain_limit`] relies on it as the most a chained block can retire.
pub const MAX_BLOCK_INSNS: u32 = 64;

/// How many instructions a dispatch entered with `budget_remaining` left to
/// run may retire before its chained exits stop jumping on (#119).
///
/// A chained exit jumps on only while the instructions retired so far in the
/// dispatch are below it. The block it jumps to retires at most
/// [`MAX_BLOCK_INSNS`], so the dispatch as a whole retires at most
/// `budget_remaining`: the last few instructions of a run are left to the
/// dispatcher, which can stop exactly. With a large budget this is
/// `MAX_CHAIN_BUDGET`, as before.
#[inline]
pub fn chain_limit(budget_remaining: u64) -> u64 {
    // budget + 1 - MAX_BLOCK_INSNS, clamped to 0..=MAX_CHAIN_BUDGET; written
    // so the common case, a budget far larger than that, is one compare.
    const FULL: u64 = MAX_CHAIN_BUDGET as u64 + MAX_BLOCK_INSNS as u64 - 1;
    if budget_remaining >= FULL {
        MAX_CHAIN_BUDGET as u64
    } else {
        (budget_remaining + 1).saturating_sub(u64::from(MAX_BLOCK_INSNS))
    }
}

/// What the dispatcher stores in `REG_JIT_RETIRED` before entering a block
/// with `budget_remaining` instructions left, and subtracts from it after.
///
/// Chained exits compare the slot against the constant `MAX_CHAIN_BUDGET`, so
/// starting it this far above zero makes them stop at
/// [`chain_limit`]`(budget_remaining)` retired instructions instead, without
/// another instruction or memory operand in compiled code. It is 0 -- the
/// old behaviour -- whenever the budget is large.
#[inline]
pub fn chain_bias(budget_remaining: u64) -> u64 {
    MAX_CHAIN_BUDGET as u64 - chain_limit(budget_remaining)
}

/// Function pointer type for compiled block entry points.
///
/// # Arguments
/// - `regs`: `*mut u64` — pointer to the flat register array (`[u64; 48]`)
/// - `mem`:  `*mut u8`  — opaque pointer to `FlatMem` (passed to memory helpers)
///
/// # Returns
/// Exit code in `rax` (see `EXIT_*` constants).
pub type JitBlockFn = unsafe extern "C" fn(regs: *mut u64, mem: *mut u8) -> u64;

// ── Patch sites (Phase 2-B: block chaining) ─────────────────────────────────

/// A patchable 5-byte exit slot at the end of a compiled block.
///
/// In the unlinked state the slot holds `ret + nop×4`.
/// When the target block is compiled, `JitCache::link_waiters()` overwrites
/// the slot with `jmp rel32` pointing at the target's entry.
#[derive(Debug, Clone)]
pub struct PatchSite {
    /// Byte offset of the 5-byte slot within the block's code span.
    pub byte_offset: usize,
    /// Guest PC that this exit should jump to when linked.
    pub target_pc: u64,
    /// Whether this site is currently patched with `jmp rel32` (true) or
    /// the default `ret+nop×4` (false).
    pub linked: bool,
}

// ── CompiledBlock ────────────────────────────────────────────────────────────

/// A compiled translation block with chaining metadata.
///
/// Two storage variants are supported:
/// - **Opaque**: backed by an arbitrary `dyn Any + Send + Sync` buffer (used by
///   the stencil backend until it moves into the arena). Not patchable.
/// - **Arena**: a span of a shared [`CodeArena`]. The block holds an `Arc` to
///   the arena, so the mapping outlives it; `JitCache` chains blocks by
///   writing into the span through [`CodeArena::writable`].
pub struct CompiledBlock {
    inner: BlockInner,
    /// Entry point function pointer.
    pub entry: JitBlockFn,
    /// Guest PC at which this block starts.
    pub guest_pc: u64,
    /// Number of guest instructions compiled into this block.
    pub insn_count: u32,
    /// Patchable exit slots for block chaining (Phase 2-B).
    /// The current chaining model patches `ret+nop×4` into `jmp rel32` rather
    /// than returning a dedicated chain exit code to the runtime.
    pub patch_sites: Vec<PatchSite>,
}

#[allow(dead_code)]
enum BlockInner {
    /// Opaque buffer (stencil).
    Opaque(Pin<Box<dyn Any + Send + Sync>>),
    /// A span of the shared code arena.
    Arena {
        arena: Arc<CodeArena>,
        rx: *const u8,
        len: usize,
        entry_offset: usize,
        generation: u64,
    },
}

impl CompiledBlock {
    /// Create a block from an opaque backend buffer.
    ///
    /// # Safety
    /// `entry` must point into valid executable memory owned by `buf`.
    pub unsafe fn new(
        buf: impl Any + Send + Sync,
        entry: JitBlockFn,
        guest_pc: u64,
        insn_count: u32,
    ) -> Self {
        Self {
            inner: BlockInner::Opaque(Box::pin(buf)),
            entry,
            guest_pc,
            insn_count,
            patch_sites: Vec::new(),
        }
    }

    /// Create a patchable block from `len` bytes at `rx` in `arena`.
    ///
    /// `entry_offset` is the offset of the entry point within the span; patch
    /// site offsets are relative to `rx`.
    ///
    /// # Safety
    /// `[rx, rx + len)` must have been allocated from `arena` in its current
    /// generation, and the code at `entry_offset` must follow the JIT calling
    /// convention (rdi=regs, rsi=mem, returns exit code in rax).
    pub unsafe fn new_in_arena(
        arena: Arc<CodeArena>,
        rx: *const u8,
        len: usize,
        entry_offset: usize,
        guest_pc: u64,
        insn_count: u32,
    ) -> Self {
        let entry: JitBlockFn = std::mem::transmute(rx.add(entry_offset));
        let generation = arena.generation();
        Self {
            inner: BlockInner::Arena {
                arena,
                rx,
                len,
                entry_offset,
                generation,
            },
            entry,
            guest_pc,
            insn_count,
            patch_sites: Vec::new(),
        }
    }

    /// The arena holding this block's code, or `None` for an opaque block.
    pub fn arena(&self) -> Option<&Arc<CodeArena>> {
        match &self.inner {
            BlockInner::Arena { arena, .. } => Some(arena),
            BlockInner::Opaque(_) => None,
        }
    }

    /// Whether the block lives in an arena and so can be chain-patched.
    pub fn is_patchable(&self) -> bool {
        self.arena().is_some()
    }

    /// Pointer to the first byte of the block's code (the executable view).
    /// Used as the `site_rx` base for computing `jmp rel32` offsets.
    pub fn code_rx(&self) -> Option<*const u8> {
        match &self.inner {
            BlockInner::Arena { rx, .. } => Some(*rx),
            BlockInner::Opaque(_) => None,
        }
    }

    /// Size in bytes of the block's span in the arena.
    pub fn code_len(&self) -> Option<usize> {
        match &self.inner {
            BlockInner::Arena { len, .. } => Some(*len),
            BlockInner::Opaque(_) => None,
        }
    }

    /// Arena generation the block was compiled in.
    pub fn generation(&self) -> Option<u64> {
        match &self.inner {
            BlockInner::Arena { generation, .. } => Some(*generation),
            BlockInner::Opaque(_) => None,
        }
    }
}

// SAFETY: the raw `rx` pointer targets the arena mapping, which the block's
// `Arc<CodeArena>` keeps alive; writes go through the arena.
unsafe impl Send for CompiledBlock {}
unsafe impl Sync for CompiledBlock {}

#[cfg(test)]
mod tests {
    use super::*;

    /// #119: with the slot biased by `chain_bias(b)`, a dispatch chains on only
    /// while it has retired fewer, and the block it then enters retires at
    /// most `MAX_BLOCK_INSNS` -- so it never retires more than `b`. A budget
    /// too small for one more block chains nowhere; an unbounded one keeps
    /// the old `MAX_CHAIN_BUDGET` (and must not overflow on the way).
    #[test]
    fn chain_limit_leaves_room_for_exactly_one_more_block() {
        let max = u64::from(MAX_BLOCK_INSNS);
        for budget in [0, 1, max - 1, max, max + 1, 1_000, 4_200, 10_000] {
            let limit = chain_limit(budget);
            if limit > 0 {
                assert!(limit - 1 + max <= budget, "budget {budget}: limit {limit}");
            }
        }
        assert_eq!(chain_limit(max - 1), 0);
        assert_eq!(chain_limit(max), 1);
        assert_eq!(chain_limit(u64::MAX), MAX_CHAIN_BUDGET as u64);
        assert_eq!(chain_bias(u64::MAX), 0);
        assert_eq!(chain_bias(0), MAX_CHAIN_BUDGET as u64);
    }
}
