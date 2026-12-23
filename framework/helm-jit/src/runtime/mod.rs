//! Runtime-facing JIT boundary types.
//!
//! This module is the start of the crate boundary move from `helm-engine`
//! into `helm-jit`: shared runtime policy/config should live here, while the
//! engine implements the host side.
//!
//! `JitPerfStats` is interior-mutable (atomic `PerfCounter` / `LabelCounter`
//! fields, see `framework/helm-stats/src/jit.rs`), so every runtime helper
//! in this module takes it by shared reference (`stats: &JitPerfStats`).
//! Hosts expose it via the [`JitRuntimeHost::jit_stats`] accessor.

mod config;
mod dispatch;
mod fallback;
mod types;

#[cfg(test)]
mod tests;

#[cfg(feature = "backend-stencil")]
pub use config::ensure_rv64_jit_runtime_state;
pub use config::{
    ensure_aarch64_jit_runtime_state, prepare_aarch64_jit_dispatch_context, Aarch64JitBackendMode,
    Aarch64JitBackendPolicy, Aarch64JitMemoryMode, JitMemReadFn, JitMemWriteFn, JitRuntimeConfig,
    DEFAULT_RUNTIME_CONFIG,
};
pub use dispatch::{
    compile_block_on_miss, dispatch_trace, execute_cache_hit, execute_compiled_block,
    maybe_promote_and_execute, plan_aarch64_trace_recording, probe_block_cache,
    record_aarch64_trace_candidate,
};
pub use fallback::{
    handle_unsupported_start_fallback, handoff_to_interpreter, resolve_aarch64_compile_miss,
    resolve_rejected_start, run_bounded_interpreter_fallback,
};
pub use types::{
    BlockCacheProbe, CompileMissResolution, CompileOnMiss, InterpreterFallback, JitRuntimeHost,
    PromotionResolution, TraceDispatch, TraceGuardInfo, TraceRecordPlan, TraceRecordResult,
};
