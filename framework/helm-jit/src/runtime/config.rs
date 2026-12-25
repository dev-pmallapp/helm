//! Runtime config, backend policy, arena setup and dispatch-context preparation.

use std::io;
use std::sync::Arc;

use helm_stats::JitPerfStats;

use crate::arena::{CodeArena, CodeMemory};
use crate::backend::JitBackend;
use crate::cache::JitCache;
use crate::helpers::{self, JitSeTlb};
use crate::regs::{REG_JIT_MEM_READ, REG_JIT_MEM_WRITE, REG_JIT_SE_TLB};
use crate::trace::exit::TraceCache;
use crate::trace::recorder::TraceRecorder;

/// JIT runtime policy knobs shared between host and executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitRuntimeConfig {
    /// Maximum interpreter instructions to run after a JIT fallback before
    /// re-entering the JIT loop.
    pub interp_fallback_batch_insns: u64,
    /// Whether compiled traces may execute ahead of block-JIT dispatch.
    ///
    /// This remains off by default even though guard exits and retirement are
    /// wired through the runtime path; broader activation is a host/runtime
    /// policy choice rather than a missing boundary contract.
    pub trace_dispatch_enabled: bool,
}

impl Default for JitRuntimeConfig {
    fn default() -> Self {
        Self {
            interp_fallback_batch_insns: 256,
            trace_dispatch_enabled: false,
        }
    }
}

/// Default runtime policy for the current JIT loop.
pub const DEFAULT_RUNTIME_CONFIG: JitRuntimeConfig = JitRuntimeConfig {
    interp_fallback_batch_insns: 256,
    trace_dispatch_enabled: false,
};

/// Backend activation policy for AArch64 JIT execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aarch64JitBackendPolicy {
    /// Use dynasm as the sole AArch64 backend.
    DynasmOnly,
    /// Use stencil as the sole AArch64 backend.
    StencilOnly,
    /// Use stencil for baseline blocks and dynasm for hot-tier promotion.
    Tiered,
}

/// Result of ensuring AArch64 runtime JIT state exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aarch64JitBackendMode {
    /// The requested backend policy is not available in the current build.
    Unavailable,
    /// Dynasm-only execution is active.
    DynasmOnly,
    /// Stencil-only execution is active.
    StencilOnly,
    /// Tiered stencil + dynasm execution is active.
    Tiered,
}

/// Map the one code arena an engine's JIT shares across every tier.
///
/// An error (logged) if the mapping fails, which leaves the JIT unavailable.
/// A split-wx request that cannot be honoured is an error, never a silent
/// fallback to RWX.
pub(super) fn new_runtime_arena(memory: CodeMemory) -> io::Result<Arc<CodeArena>> {
    CodeArena::with_mode(crate::arena::RUNTIME_ARENA_CAPACITY, memory).inspect_err(|err| {
        log::error!("helm-jit: cannot map the {memory:?} code arena, JIT disabled: {err}");
    })
}

/// Drop every compiled block and trace and reuse the arena from the start.
///
/// The code arena is full (QEMU's policy: flush everything rather than
/// evict). Traces in the shared arena die with the generation bump; see
/// `TraceCache::lookup`.
pub(super) fn flush_full_arena(cache: &mut JitCache, stats: &JitPerfStats) {
    let arena = Arc::clone(cache.arena());
    cache.flush();
    arena.reset();
    stats.arena_flushes.inc();
}

/// Ensure the shared runtime state required for AArch64 JIT execution exists.
///
/// `memory` selects how the code arena is mapped when it has to be created
/// (issue #107); an existing cache keeps the arena it has.
///
/// # Errors
/// The code arena could not be mapped.
pub fn ensure_aarch64_jit_runtime_state(
    cache: &mut Option<JitCache>,
    backend: &mut Option<Box<dyn JitBackend>>,
    _hot_backend: &mut Option<Box<dyn JitBackend>>,
    trace_cache: &mut Option<TraceCache>,
    trace_recorder: &mut Option<TraceRecorder>,
    policy: Aarch64JitBackendPolicy,
    memory: CodeMemory,
) -> io::Result<Aarch64JitBackendMode> {
    // With no backend compiled in, nothing below touches `backend`.
    #[cfg(not(any(feature = "backend-dynasm", feature = "backend-stencil")))]
    let _ = &backend;
    // One arena for every tier, so a chain between any two blocks is always
    // within `jmp rel32` reach, and one flush frees everything.
    if cache.is_none() {
        *cache = Some(JitCache::with_arena(new_runtime_arena(memory)?));
    }
    let arena = match cache.as_mut() {
        Some(cache) => Arc::clone(cache.arena()),
        None => return Ok(Aarch64JitBackendMode::Unavailable),
    };
    if trace_cache.is_none() {
        *trace_cache = Some(TraceCache::with_arena(Arc::clone(&arena)));
    }
    if trace_recorder.is_none() {
        *trace_recorder = Some(TraceRecorder::default());
    }

    Ok(match policy {
        Aarch64JitBackendPolicy::DynasmOnly => {
            #[cfg(feature = "backend-dynasm")]
            {
                if backend.is_none() {
                    *backend = Some(Box::new(crate::dynasm::DynasmBackend::with_arena(
                        Arc::clone(&arena),
                    )));
                }
                Aarch64JitBackendMode::DynasmOnly
            }
            #[cfg(not(feature = "backend-dynasm"))]
            {
                Aarch64JitBackendMode::Unavailable
            }
        }
        Aarch64JitBackendPolicy::StencilOnly => {
            #[cfg(feature = "backend-stencil")]
            {
                if backend.is_none() {
                    *backend = Some(Box::new(
                        crate::stencil::StencilBackend::with_arena_aarch64(Arc::clone(&arena)),
                    ));
                }
                Aarch64JitBackendMode::StencilOnly
            }
            #[cfg(not(feature = "backend-stencil"))]
            {
                Aarch64JitBackendMode::Unavailable
            }
        }
        Aarch64JitBackendPolicy::Tiered => {
            #[cfg(all(feature = "backend-stencil", feature = "backend-dynasm"))]
            {
                if backend.is_none() {
                    *backend = Some(Box::new(
                        crate::stencil::StencilBackend::with_arena_aarch64(Arc::clone(&arena)),
                    ));
                }
                if _hot_backend.is_none() {
                    *_hot_backend = Some(Box::new(crate::dynasm::DynasmBackend::with_arena(
                        Arc::clone(&arena),
                    )));
                }
                Aarch64JitBackendMode::Tiered
            }
            #[cfg(not(all(feature = "backend-stencil", feature = "backend-dynasm")))]
            {
                Aarch64JitBackendMode::Unavailable
            }
        }
    })
}

/// Ensure the shared runtime state required for RISC-V64 stencil JIT exists.
///
/// `memory` selects how the code arena is mapped when it has to be created
/// (issue #107).
///
/// # Errors
/// The code arena could not be mapped.
#[cfg(feature = "backend-stencil")]
pub fn ensure_rv64_jit_runtime_state(
    cache: &mut Option<JitCache>,
    backend: &mut Option<Box<crate::stencil::StencilBackendRv64>>,
    memory: CodeMemory,
) -> io::Result<()> {
    if cache.is_none() {
        *cache = Some(JitCache::with_arena(new_runtime_arena(memory)?));
    }
    if backend.is_none() {
        if let Some(cache) = cache.as_mut() {
            let arena = Arc::clone(cache.arena());
            *backend = Some(Box::new(crate::stencil::StencilBackendRv64::with_arena(
                arena,
            )));
        }
    }
    Ok(())
}

/// Host-provided AArch64 memory/MMU surface for one JIT dispatch step.
pub enum Aarch64JitMemoryMode<'a> {
    /// SE-mode direct RAM access with the inline JIT TLB fast path.
    Se {
        /// Opaque pointer passed to SE-mode JIT memory helpers.
        mem_ptr: *mut u8,
        /// Backing storage for the SE-mode inline TLB register slot.
        se_tlb: &'a mut JitSeTlb,
    },
    /// Memory access through functions owned by the host, for FS mode.
    ///
    /// The host passes the same memory path its interpreter uses, so that a
    /// compiled access cannot behave differently from an interpreted one.
    Host {
        /// Opaque pointer handed to both functions as their first argument.
        mem_ptr: *mut u8,
        /// Loads `size` bytes from a guest address.
        read_fn: JitMemReadFn,
        /// Stores `size` bytes to a guest address.
        write_fn: JitMemWriteFn,
        /// First entry of the host's [`helpers::JitFsTlb`], or `None` to send
        /// every access to `read_fn` / `write_fn`. Compiled code serves hits
        /// itself and calls the functions on a miss; the host fills the TLB
        /// from them and owns its invalidation.
        fs_tlb: Option<*mut helpers::JitFsTlbEntry>,
    },
}

/// `fn(mem, guest_addr, size, out) -> fault`, where a non-zero result is a fault.
pub type JitMemReadFn = extern "C" fn(*mut u8, u64, u32, *mut u64) -> u64;

/// `fn(mem, guest_addr, value, size) -> fault`, where a non-zero result is a fault.
pub type JitMemWriteFn = extern "C" fn(*mut u8, u64, u64, u32) -> u64;

/// Populate the flat-register helper slots and return the opaque memory/context
/// pointer for one AArch64 JIT dispatch step.
pub fn prepare_aarch64_jit_dispatch_context(
    flat_regs: &mut [u64; crate::regs::REG_COUNT],
    memory_mode: Aarch64JitMemoryMode<'_>,
) -> *mut u8 {
    match memory_mode {
        Aarch64JitMemoryMode::Se { mem_ptr, se_tlb } => {
            flat_regs[REG_JIT_MEM_READ] = helpers::jit_mem_read as *const () as u64;
            flat_regs[REG_JIT_MEM_WRITE] = helpers::jit_mem_write as *const () as u64;
            flat_regs[REG_JIT_SE_TLB] = se_tlb.entries.as_ptr() as u64;
            mem_ptr
        }
        Aarch64JitMemoryMode::Host {
            mem_ptr,
            read_fn,
            write_fn,
            fs_tlb,
        } => {
            flat_regs[REG_JIT_MEM_READ] = read_fn as *const () as u64;
            flat_regs[REG_JIT_MEM_WRITE] = write_fn as *const () as u64;
            // 0 turns the inline TLB off: every access goes through the host.
            flat_regs[REG_JIT_SE_TLB] = fs_tlb.map_or(0, |entries| entries as u64);
            mem_ptr
        }
    }
}
