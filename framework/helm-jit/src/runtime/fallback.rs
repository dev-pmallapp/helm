//! Interpreter fallback and compile-miss / rejected-start resolution.

use super::*;

use helm_arch::Aarch64Insn;

use crate::backend::JitBackend;
use crate::cache::{BlockKey, JitCache, JitTier};

/// Handle fallback when block compilation fails at the first instruction.
pub fn handle_unsupported_start_fallback<H: JitRuntimeHost>(
    host: &mut H,
    flat_regs: &mut [u64],
    retired: &mut u64,
    budget_remaining: u64,
    unsupported_opcode: Option<&str>,
    reject_reason: Option<&'static str>,
    config: JitRuntimeConfig,
) -> InterpreterFallback<H::StopReason> {
    host.prepare_interpreter_fallback(flat_regs, *retired);
    *retired = 0;

    let fallback_reason = reject_reason.or(Some("unsupported-start"));

    // The labels below allocate, and this runs for every interpreted
    // instruction of a hot guest loop. Skip them when nothing records them.
    let stats_live = std::mem::size_of::<helm_stats::LabelCounter>() != 0;
    if stats_live {
        let stats = host.jit_stats();
        stats.fallback_count.inc();
        stats.unsupported_block_starts.inc();
        if let Some(opcode) = unsupported_opcode {
            stats.unsupported_opcodes.bump_dynamic(opcode);
        }
        // Cross-tab: which opcodes dominate each reject reason.
        // Skip when neither dimension is known (no signal to record).
        let breakdown_key = match (reject_reason, unsupported_opcode) {
            (Some(r), Some(op)) => Some(format!("{r}:{op}")),
            (Some(r), None) => Some(format!("{r}:<unknown>")),
            (None, Some(op)) => Some(format!("<unknown>:{op}")),
            (None, None) => None,
        };
        if let Some(key) = breakdown_key {
            stats.reject_breakdown.bump_dynamic(key);
        }
    }

    match run_bounded_interpreter_fallback(host, budget_remaining, config) {
        InterpreterFallback::Resume {
            consumed,
            budget_remaining,
        } => {
            let stats = host.jit_stats();
            stats.fallback_insns.add(consumed);
            host.record_interpreter_fallback(consumed, fallback_reason);
            match host.restore_jit_state_after_interpreter(flat_regs) {
                Ok(()) => InterpreterFallback::Resume {
                    consumed,
                    budget_remaining,
                },
                Err(stop) => InterpreterFallback::Stop {
                    stop,
                    consumed,
                    budget_remaining,
                },
            }
        }
        InterpreterFallback::Stop {
            stop,
            consumed,
            budget_remaining,
        } => {
            let stats = host.jit_stats();
            stats.fallback_insns.add(consumed);
            host.record_interpreter_fallback(consumed, fallback_reason);
            InterpreterFallback::Stop {
                stop,
                consumed,
                budget_remaining,
            }
        }
    }
}

/// Exit the JIT loop and hand the remaining budget to the interpreter.
pub fn handoff_to_interpreter<H: JitRuntimeHost>(
    host: &mut H,
    flat_regs: &mut [u64],
    retired: &mut u64,
    budget_remaining: u64,
) -> H::StopReason {
    host.prepare_interpreter_fallback(flat_regs, *retired);
    *retired = 0;
    host.run_interpreter_batch(budget_remaining)
}

/// Resolve a decoded AArch64 block cache miss.
///
/// A refused block start is noted in the cache and returned as
/// [`CompileMissResolution::Refused`]; the caller interprets past it, after
/// it has let go of `cache`. `unsupported_opcode` names the first instruction
/// and is only called when the start is refused, as formatting it allocates.
pub fn resolve_aarch64_compile_miss<H: JitRuntimeHost, B: JitBackend + ?Sized>(
    host: &mut H,
    cache: &mut JitCache,
    backend: Option<&mut B>,
    fallback_backend: Option<&mut B>,
    key: impl Into<BlockKey>,
    decoded_insns: &[Aarch64Insn],
    flat_regs: &mut [u64],
    retired: &mut u64,
    budget_remaining: u64,
    unsupported_opcode: impl FnOnce() -> Option<String>,
) -> CompileMissResolution<H::StopReason> {
    let key = key.into();
    if decoded_insns.is_empty() {
        return CompileMissResolution::Stop {
            stop: handoff_to_interpreter(host, flat_regs, retired, budget_remaining),
        };
    }

    let Some(backend) = backend else {
        return CompileMissResolution::Stop {
            stop: handoff_to_interpreter(host, flat_regs, retired, budget_remaining),
        };
    };

    let primary_tier = match backend.name() {
        "dynasm" => JitTier::Dynasm,
        _ => JitTier::Stencil,
    };

    match compile_block_on_miss(
        cache,
        host.jit_stats(),
        backend,
        primary_tier,
        key,
        decoded_insns,
    ) {
        CompileOnMiss::Cached { insn_count } => CompileMissResolution::Cached { insn_count },
        CompileOnMiss::UnsupportedStart { reason } => {
            if let Some(fallback_backend) = fallback_backend {
                let fallback_tier = match fallback_backend.name() {
                    "dynasm" => JitTier::Dynasm,
                    _ => JitTier::Stencil,
                };
                if let CompileOnMiss::Cached { insn_count } = compile_block_on_miss(
                    cache,
                    host.jit_stats(),
                    fallback_backend,
                    fallback_tier,
                    key,
                    decoded_insns,
                ) {
                    return CompileMissResolution::Cached { insn_count };
                }
            }

            let opcode = unsupported_opcode().map(|name| crate::cache::intern_opcode_name(&name));
            cache.note_rejected(key, reason, opcode);
            match cache.rejected(key) {
                Some(rejected) => CompileMissResolution::Refused(*rejected),
                None => unreachable!("a refusal was just noted"),
            }
        }
    }
}

/// Interpret past a block start that no backend can compile.
pub fn resolve_rejected_start<H: JitRuntimeHost>(
    host: &mut H,
    flat_regs: &mut [u64],
    retired: &mut u64,
    budget_remaining: u64,
    opcode: Option<&str>,
    reason: Option<&'static str>,
    config: JitRuntimeConfig,
) -> CompileMissResolution<H::StopReason> {
    match handle_unsupported_start_fallback(
        host,
        flat_regs,
        retired,
        budget_remaining,
        opcode,
        reason,
        config,
    ) {
        InterpreterFallback::Resume {
            budget_remaining, ..
        } => CompileMissResolution::Resume { budget_remaining },
        InterpreterFallback::Stop { stop, .. } => CompileMissResolution::Stop { stop },
    }
}

/// Execute the shared bounded interpreter-fallback policy.
pub fn run_bounded_interpreter_fallback<H: JitRuntimeHost>(
    host: &mut H,
    budget_remaining: u64,
    config: JitRuntimeConfig,
) -> InterpreterFallback<H::StopReason> {
    let batch = config.interp_fallback_batch_insns.min(budget_remaining);
    let before = host.insns_retired();
    let stop = host.run_interpreter_batch(batch);
    let consumed = host.insns_retired().saturating_sub(before);
    let budget_remaining = budget_remaining.saturating_sub(consumed);

    if H::is_resumable_stop(&stop) && budget_remaining > 0 {
        InterpreterFallback::Resume {
            consumed,
            budget_remaining,
        }
    } else {
        InterpreterFallback::Stop {
            stop,
            consumed,
            budget_remaining,
        }
    }
}
