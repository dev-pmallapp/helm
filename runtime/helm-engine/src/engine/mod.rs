//! The `HelmEngine<T>` simulation kernel, split by method group.

mod board;
mod construct;
mod events;
mod exec_context;
mod fs_sched;
mod load;
mod riscv;
mod run;
mod select;
mod stats;

use crate::aarch64_decode_cache::Aarch64DecodeCache;
use crate::address_space::HelmAddressSpace;
use crate::fs::FsState;
use crate::session::{HelmBoard, HelmGic, HelmMachine, HelmVcpu};
use crate::timing_mem::TimingMemModel;
use crate::{
    fs, loader, session, EngineEventHandler, ExecMode, Isa, UnimplementedInstructionSite,
    TIMER_CHECK_INTERVAL, TIMER_CHECK_MAX,
};
use helm_arch::Aarch64ArchState;
use helm_devices::MessageInterruptEmitter;
use helm_event::EventQueue;
use helm_memory::FlatMem;
use helm_platform::QuirkSet;
use helm_plugin::HelmPluginRegistry;
use helm_probe::CpuProbes;
use helm_stats::{CpuStats, JitPerfStats, StatsProducer, StatsRegistry};
use helm_timing::TimingModel;
use std::collections::HashMap;

pub(crate) fn build_single_vcpu_aarch64_system_board(
    sys_mem: HelmAddressSpace,
    devs: crate::platform::arm_virt::ArmVirtDevices,
    irq_lines: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    quirks: QuirkSet,
    gic: Option<HelmGic>,
    pci_msi: Option<MessageInterruptEmitter>,
) -> HelmBoard {
    let mut cpu = Aarch64ArchState::new();
    cpu.current_el = 1;
    cpu.spsel = true;

    HelmBoard {
        sys_mem: Box::new(sys_mem),
        vcpus: vec![HelmVcpu {
            arch: cpu,
            fs: FsState::new(),
            powered_on: true,
        }],
        next_vcpu: 0,
        devs,
        quirks,
        irq_lines,
        gic,
        pci_msi,
        clock: 0,
        clock_rem: 0,
        running: 1,
    }
}

/// Compute the next timer check countdown from the nearest enabled timer deadline.
///
/// If a timer is enabled and its compare value is in the future, the countdown is
/// the distance to that deadline (clamped to `TIMER_CHECK_MAX`). If no timer is
/// enabled or the deadline has already passed, falls back to `TIMER_CHECK_INTERVAL`.
/// The guest's generic counter, as [`HelmEngine::guest_counter`] reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestCounter {
    /// The system counter, in ticks: what the guest reads as `CNTVCT_EL0`.
    pub ticks: u64,
    /// `CNTFRQ_EL0`: the counter frequency the guest is told, in Hz.
    pub frequency_hz: u64,
}

impl GuestCounter {
    /// Guest time in seconds: `ticks / frequency_hz`, or `None` if the
    /// frequency is zero (no meaningful time).
    pub fn seconds(&self) -> Option<f64> {
        (self.frequency_hz != 0).then(|| self.ticks as f64 / self.frequency_hz as f64)
    }
}

pub(crate) fn next_timer_countdown(a64: &helm_arch::Aarch64ArchState, fs: &fs::FsState) -> u32 {
    let mut nearest = u64::MAX;

    // Physical timer (CNTP)
    if a64.cntp_ctl_el0 & 1 != 0 {
        // ENABLE=1
        if a64.cntp_cval_el0 > fs.tick {
            nearest = nearest.min(a64.cntp_cval_el0 - fs.tick);
        } else {
            // Already expired — check soon
            return TIMER_CHECK_INTERVAL;
        }
    }

    // Virtual timer (CNTV)
    if a64.cntv_ctl_el0 & 1 != 0 {
        if a64.cntv_cval_el0 > fs.tick {
            nearest = nearest.min(a64.cntv_cval_el0 - fs.tick);
        } else {
            return TIMER_CHECK_INTERVAL;
        }
    }

    // Hypervisor physical timer (CNTHP)
    if a64.cnthp_ctl_el2 & 1 != 0 {
        if a64.cnthp_cval_el2 > fs.tick {
            nearest = nearest.min(a64.cnthp_cval_el2 - fs.tick);
        } else {
            return TIMER_CHECK_INTERVAL;
        }
    }

    if nearest == u64::MAX {
        TIMER_CHECK_INTERVAL
    } else {
        nearest.min(u64::from(TIMER_CHECK_MAX)) as u32
    }
}

// ── HelmEngine<T> ─────────────────────────────────────────────────────────────

/// The simulation kernel, generic over timing model `T`.
///
/// Monomorphized at compile time — one binary specialization per timing variant.
/// The `HelmSim` enum selects which specialization to construct.
pub struct HelmEngine<T: TimingModel> {
    pub isa: Isa,
    pub mode: ExecMode,
    pub timing: T,
    pub(crate) timing_mem_model: TimingMemModel,

    /// HelmCore session state. Today this wraps a homogeneous runtime
    /// collection, but the shape is intended to evolve toward heterogeneous
    /// systems.
    pub(crate) session: HelmMachine,

    pub(crate) mem_size: usize,
    pub memory: FlatMem,
    pub(crate) aarch64_decode_cache: Aarch64DecodeCache,
    pub events: EventQueue,

    /// Total instructions retired.
    pub insns_retired: u64,
    /// Lightweight JIT instrumentation counters for performance debugging.
    pub(crate) jit_stats: JitPerfStats,
    /// Per-vCPU CPU-side counters (commit, branch, ...). Sized
    /// lazily: starts with one slot for the primary vCPU, grows
    /// to `machine.vcpus.len()` on the first `stats_registry()`
    /// call once the FS-mode board is installed. Each `CpuStats`
    /// is ZST when `helm-stats/stats` is off so the release build
    /// pays nothing.
    pub(crate) cpu_stats: Vec<CpuStats>,
    /// Hierarchical stats registry. ZST when `helm-stats/stats` is
    /// off, so the field is free in release builds. Populated lazily
    /// on the first call to `stats_registry()` / `dump_stats()`.
    pub(crate) stats_registry: StatsRegistry,
    /// Whether the durable producers (the JIT producer, plus any
    /// caller-supplied producers via `register_producer`) have been
    /// walked once. Re-entrant: subsequent `stats_registry()` calls
    /// only refresh the snapshot-style producers.
    pub(crate) stats_registered: bool,
    /// Caller-registered durable producers, keyed by canonical
    /// dot-path. Walked once on the first `stats_registry()` call.
    /// `'static + Send + Sync` so the engine remains `Send` and we
    /// can hand the registry across threads (matters for the FS-mode
    /// quantum scheduler).
    pub(crate) durable_producers: Vec<(String, Box<dyn StatsProducer + Send + Sync + 'static>)>,

    /// Countdown for the FS-mode periodic timer check (fires at 0, resets to TIMER_CHECK_INTERVAL).
    pub(crate) timer_countdown: u32,
    /// Countdown for IRQ line polling (poll every 16 instructions instead of every instruction).
    pub(crate) irq_poll_countdown: u8,
    /// How many times [`Self::drain_ready_events`] ran an event callback or
    /// handler. Transient, not simulated state: the JIT compares it around an
    /// interpreted instruction to tell whether anything but that instruction
    /// touched the machine (#111).
    pub(crate) events_drained: u64,
    /// Countdown for throttled SMP progress logging in FS mode.
    pub(crate) fs_status_countdown: u32,
    /// Index of the FS-mode vCPU selected by the most recent system-mode step.
    pub(crate) active_fs_vcpu: usize,
    /// Runtime selected for generic debug connections. Falls back to the
    /// execution-active runtime when unset.
    pub(crate) debug_runtime: Option<session::HelmCoreId>,

    /// Plugin callback registry.
    pub plugins: HelmPluginRegistry,

    /// Typed probe bundle — zero-cost in release builds.
    pub probes: CpuProbes,

    pub(crate) next_event_class_id: u32,
    pub(crate) event_handlers: HashMap<u32, EngineEventHandler<T>>,

    /// ELF symbol table (populated after load_aarch64_elf).
    pub symbols: Vec<loader::ElfSymbol>,

    /// Unique stubbed instruction sites encountered during execution.
    pub(crate) unimplemented_instruction_sites:
        std::collections::HashSet<UnimplementedInstructionSite>,

    /// JIT translation block cache (only present when `jit` feature is enabled
    /// and `set_jit(true)` has been called).
    #[cfg(feature = "jit")]
    pub(crate) jit_cache: Option<helm_jit::cache::JitCache>,
    /// Primary JIT compilation backend (stencil in tiered mode, or the sole backend).
    #[cfg(feature = "jit")]
    pub(crate) jit_backend: Option<Box<dyn helm_jit::backend::JitBackend>>,
    /// Hot-tier backend for recompiling promoted blocks (dynasm in tiered mode).
    #[cfg(feature = "jit")]
    pub(crate) jit_hot_backend: Option<Box<dyn helm_jit::backend::JitBackend>>,
    /// RISC-V64 stencil JIT backend (separate from AArch64 backend).
    #[cfg(feature = "jit-stencil")]
    pub(crate) jit_rv64_backend: Option<Box<helm_jit::stencil::StencilBackendRv64>>,
    /// Whether JIT execution is enabled (set via `set_jit(true)`).
    #[cfg(feature = "jit")]
    pub(crate) jit_enabled: bool,
    /// How the JIT code arena is mapped (issue #107). Configuration, not
    /// architectural state: JIT caches are not checkpointed.
    #[cfg(feature = "jit")]
    pub(crate) jit_code_memory: helm_jit::arena::CodeMemory,
    /// Runtime policy knobs for shared JIT execution helpers.
    #[cfg(feature = "jit")]
    pub(crate) jit_runtime_config: helm_jit::runtime::JitRuntimeConfig,
    /// Reusable buffer for decoded instructions during JIT block compilation.
    /// Cleared and reused on each cache miss to avoid per-miss heap allocation.
    #[cfg(feature = "jit")]
    pub(crate) jit_decode_buf: Vec<helm_arch::aarch64::insn::Instruction>,
    /// SE-mode inline TLB for JIT blocks. Populated lazily; flushed on `brk`/`mmap`.
    #[cfg(feature = "jit")]
    pub jit_se_tlb: Option<Box<helm_jit::helpers::JitSeTlb>>,
    /// Conservative trace cache placeholder for future trace-JIT activation.
    #[cfg(feature = "jit")]
    pub(crate) jit_trace_cache: Option<helm_jit::trace::exit::TraceCache>,
    /// Hot backward-branch tracker for future trace-JIT activation.
    #[cfg(feature = "jit")]
    pub(crate) jit_trace_recorder: Option<helm_jit::trace::recorder::TraceRecorder>,
    /// FS JIT (#10): the active vCPU's X, SP, PC, NZCV and V registers live
    /// in `run_jit`'s flat image, not in its architectural state, which is
    /// stale until the image is written back. Only ever true inside
    /// `run_jit`, between a plain block exit and the next thing outside
    /// compiled code that reads those registers; every way out of `run_jit`
    /// writes the image back first. Not simulator state: never checkpointed.
    #[cfg(feature = "jit")]
    pub(crate) jit_fs_flat_dirty: bool,
    /// JIT debug/trace controller (breakpoints, trace windows, insn-count triggers).
    #[cfg(feature = "jit")]
    pub jit_debug: helm_jit::debug::JitDebugController,
    /// When set, PCs in [start, end) fall back to interpreter instead of JIT.
    /// When `jit_interp_invert` is true, PCs OUTSIDE the range use interpreter (JIT-only mode).
    #[cfg(feature = "jit")]
    pub jit_interp_range: Option<(u64, u64)>,
    #[cfg(feature = "jit")]
    pub jit_interp_invert: bool,
    /// JIT-specific typed probe bundle -- zero-cost in release builds.
    #[cfg(feature = "jit")]
    pub jit_probes: helm_probe::JitProbes,
}
