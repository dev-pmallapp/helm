//! Runtime boundary types: probe/resolution enums and the [`JitRuntimeHost`] trait.

use helm_stats::JitPerfStats;

use crate::cache::{CacheLookup, RejectedStart};

/// Result of probing the block cache with hotness tracking.
pub enum BlockCacheProbe {
    /// A compiled block was found in the cache.
    Hit(CacheLookup),
    /// No compiled block exists for the requested guest PC.
    Miss,
    /// The block cannot be compiled: its first instruction was refused before.
    Rejected(RejectedStart),
}

/// Result of compiling a block after a cache miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileOnMiss {
    /// A block was compiled, inserted into the cache, and any waiters were linked.
    Cached {
        /// Number of guest instructions compiled into the cached block.
        insn_count: u32,
    },
    /// The backend could not compile the first instruction in the block.
    UnsupportedStart {
        /// Why the stencil lookup or backend rejected the first instruction.
        reason: Option<&'static str>,
    },
}

/// Result of resolving a decoded block cache miss.
#[derive(Clone)]
pub enum CompileMissResolution<S> {
    /// The block was compiled and inserted into the cache.
    Cached {
        /// Number of guest instructions compiled into the cached block.
        insn_count: u32,
    },
    /// The host resumed JIT execution after a bounded interpreter batch.
    Resume {
        /// Remaining JIT budget after interpreter fallback.
        budget_remaining: u64,
    },
    /// The miss path terminated JIT execution and returned a stop reason.
    Stop {
        /// Host-specific stop reason.
        stop: S,
    },
    /// No backend could compile the first instruction; the refusal is now
    /// remembered in the cache. Nothing was interpreted, so the host has no
    /// cache borrow alive when it interprets past the start with
    /// [`resolve_rejected_start`] -- which may invalidate that very cache.
    Refused(RejectedStart),
}

impl<S: PartialEq> PartialEq for CompileMissResolution<S> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Cached { insn_count: a }, Self::Cached { insn_count: b }) => a == b,
            (
                Self::Resume {
                    budget_remaining: a,
                },
                Self::Resume {
                    budget_remaining: b,
                },
            ) => a == b,
            (Self::Stop { stop: a }, Self::Stop { stop: b }) => a == b,
            (Self::Refused(a), Self::Refused(b)) => a.reason == b.reason && a.opcode == b.opcode,
            _ => false,
        }
    }
}

impl<S: Eq> Eq for CompileMissResolution<S> {}

impl<S: std::fmt::Debug> std::fmt::Debug for CompileMissResolution<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cached { insn_count } => f
                .debug_struct("Cached")
                .field("insn_count", insn_count)
                .finish(),
            Self::Resume { budget_remaining } => f
                .debug_struct("Resume")
                .field("budget_remaining", budget_remaining)
                .finish(),
            Self::Stop { stop } => f.debug_struct("Stop").field("stop", stop).finish(),
            Self::Refused(rejected) => f
                .debug_struct("Refused")
                .field("reason", &rejected.reason)
                .field("opcode", &rejected.opcode)
                .finish(),
        }
    }
}

/// Result of attempting hot-tier promotion for a cached block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionResolution {
    /// No promotion was attempted or completed.
    NotPromoted,
    /// A promoted block was executed and returned an exit code.
    Executed {
        /// Exit code returned by the promoted block.
        exit_code: u64,
    },
}

/// Result of probing the trace cache before block-JIT dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceDispatch {
    /// Trace dispatch is not available at the current call site.
    NotAvailable,
    /// No compiled trace is cached for the requested guest PC.
    Miss,
    /// A compiled trace exists, but live dispatch remains disabled.
    SkippedDisabled,
    /// A compiled trace exists, but it could retire more instructions than
    /// the caller has left in its budget (#119).
    SkippedBudget,
    /// A compiled trace executed and returned an exit code.
    Executed {
        /// Exit code returned by the trace body.
        exit_code: u64,
        /// Guard-exit metadata when the trace side-exited through a guard.
        guard: Option<TraceGuardInfo>,
    },
}

/// Additional metadata for a trace guard exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceGuardInfo {
    /// Stable recorder-assigned identifier for the guard that fired.
    pub guard_id: u32,
    /// Guest PC where block-JIT execution should resume after the side exit.
    pub resume_pc: u64,
    /// Number of misses recorded for this guard after applying the current exit.
    pub miss_count: u32,
    /// Whether the runtime marked the parent trace for retirement.
    pub retiring: bool,
    /// Number of guest instructions retired by the trace before the guard exit.
    pub retired_guest_insns: u32,
}

/// Decision for whether the current executed block should be decoded and fed
/// into the trace recorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceRecordPlan {
    /// The current block does not participate in trace recording.
    Ignore,
    /// Decode the current block and feed it into the active trace recording.
    DecodeCurrentBlock,
}

/// Result of feeding a decoded block into the trace recorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceRecordResult {
    /// Recording is still in progress and no compiled trace was produced yet.
    Pending,
    /// The recorded path could not be compiled into a trace.
    CompileMiss,
    /// A trace was compiled from the recorded path.
    Compiled {
        /// Guest PC at the start of the trace.
        start_pc: u64,
        /// Number of guest instructions compiled into the trace.
        insn_count: u32,
    },
}

/// Result of executing a bounded interpreter fallback batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpreterFallback<S> {
    /// The interpreter consumed a bounded batch and the JIT loop may resume.
    Resume {
        /// Number of instructions retired by the interpreter batch.
        consumed: u64,
        /// Remaining JIT budget after the interpreter batch completed.
        budget_remaining: u64,
    },
    /// The host produced a terminal or non-resumable stop reason.
    Stop {
        /// Host-specific stop reason returned by the interpreter batch.
        stop: S,
        /// Number of instructions retired by the interpreter batch.
        consumed: u64,
        /// Remaining JIT budget after the interpreter batch completed.
        budget_remaining: u64,
    },
}

/// Minimal host-side hook for JIT/interpreter cooperation.
///
/// The full `run_jit()` loop still lives in `helm-engine` today, but this
/// trait establishes the host boundary that later slices can build on.
pub trait JitRuntimeHost {
    /// Host-specific stop-reason type returned by interpreter batches.
    type StopReason;

    /// Shared access to the host-owned JIT runtime counters.
    ///
    /// `JitPerfStats` is interior-mutable, so callers can drive
    /// `.inc()` / `.add()` / `.bump_*()` through the returned reference
    /// without needing exclusive access to the host.
    fn jit_stats(&self) -> &JitPerfStats;

    /// Total retired instructions visible to the host.
    fn insns_retired(&self) -> u64;

    /// Run a bounded interpreter batch from the current architectural state.
    fn run_interpreter_batch(&mut self, max_insns: u64) -> Self::StopReason;

    /// Return `true` when the stop reason allows the JIT loop to resume.
    fn is_resumable_stop(stop: &Self::StopReason) -> bool;

    /// Flush current JIT-side state into the host before interpreter fallback
    /// and commit any already-retired JIT instructions.
    fn prepare_interpreter_fallback(&mut self, flat_regs: &mut [u64], retired_insns: u64);

    /// Rebuild JIT-side state from the host after a resumable interpreter batch.
    fn restore_jit_state_after_interpreter(
        &mut self,
        flat_regs: &mut [u64],
    ) -> Result<(), Self::StopReason>;

    /// Record an interpreter fallback batch for external observability.
    fn record_interpreter_fallback(&mut self, consumed: u64, reason: Option<&'static str>);
}
