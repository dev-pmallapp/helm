//! `helm-engine` — simulation kernel.
//!
//! # Key types
//! - [`HelmEngine<T>`] — generic simulation kernel; `T` is the `TimingModel`
//! - [`HelmSim`]       — enum wrapping all timing variants; the PyO3 boundary
//! - [`Isa`]           — which ISA is active (dispatch once per `run()` call)
//! - [`ExecMode`]      — functional / syscall-emulation / full-system
//! - [`FlatMem`]       — sparse RAM backend re-exported from `helm-memory`
//! - [`StopReason`]    — why `run()` returned
//!
//! # Inner loop contract
//! The inner loop (`step_*`) is hot. No allocations, no trait objects, no
//! dynamic dispatch. All cross-component refs are stored during `elaborate()`.

#![allow(
    missing_docs,
    clippy::pedantic,
    clippy::large_enum_variant,
    clippy::missing_const_for_thread_local,
    clippy::needless_range_loop,
    clippy::new_without_default,
    clippy::nonminimal_bool,
    clippy::ptr_arg,
    clippy::useless_vec
)]

mod aarch64_decode_cache;
pub mod address_space;
mod build;
mod classify;
pub mod dispatch;
mod engine;
pub mod fs;
mod instrumented_mem;
#[cfg(feature = "jit")]
mod jit;
#[cfg(feature = "jit")]
pub use helm_jit::debug::{DispatchDecision, JitDebugController, JitTraceWindow};
pub mod loader;
mod machine;
pub mod platform;
pub mod se;
pub mod session;
mod sim;
mod sim_access;
mod sim_debug;
pub mod stats_walker;
mod timing_mem;
mod timing_operands;

pub use helm_arch;
pub use helm_core::{AccessType, MemFault, MemInterface};
pub use helm_memory::FlatMem;
pub use helm_plugin;
pub use helm_stats::{
    CpuStats, IntcStats, IoStats, IommuStats, JitPerfStats, MemStats, PerfCounter, PerfFormula,
    PerfHistogram, StatsProducer, StatsRegistry, StatsRegistryRead, StatsScope,
};

pub use build::{
    build_simulator, build_simulator_from_request, FrozenSimulatorConfig, SimulatorBuildRequest,
    TimingChoice,
};
pub use engine::{GuestCounter, HelmEngine};
pub use sim::HelmSim;
pub use timing_mem::{TimingCacheConfig, TimingMemModelConfig};

use classify::{
    classify_aarch64_opcode, classify_branch_kind, probe_branch_kind, to_probe_class,
    to_timing_class,
};
use timing_mem::{aarch64_timing_info_for, estimate_timing_mem_access, TimingMemModel};
#[cfg(test)]
use {
    engine::next_timer_countdown,
    helm_timing::VirtualTiming,
    session::{Aarch64Core, RiscvCore},
    sim_debug::HelmSimGdbTarget,
};

use crate::platform::arm_virt;
use helm_core::HartException;
use helm_event::{EventData, Tick};
use helm_timing::TimingModel;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineLoadError {
    #[error("{0}")]
    Elf(#[from] loader::ElfLoadError),
    #[error("{0}")]
    Arm64Kernel(#[from] loader::Arm64KernelLoadError),
    #[error("{0}")]
    BootPolicy(#[from] arm_virt::ArmVirtBootPolicyError),
    #[error("{0}")]
    BoardInstall(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UnimplementedInstructionSite {
    pc: u64,
    raw: u32,
    opcode_name: &'static str,
}

const TIMER_CHECK_INTERVAL: u32 = 1024;

const TIMER_CHECK_MAX: u32 = 4096;

const IRQ_POLL_INTERVAL: u8 = 16;

const ENGINE_EVENT_CALLBACK_CLASS: u32 = u32::MAX;

/// Simulated-tick period between PL011 receive polls.
///
/// Small enough that console input feels immediate (tens of microseconds of
/// guest time at typical clocks) and large enough that the poll is lost in the
/// noise next to the instructions executed between firings.
const UART_RX_POLL_INTERVAL: Tick = 100_000;

struct EngineCallbackEvent<T: TimingModel> {
    callback: Box<dyn FnOnce(&mut HelmEngine<T>) + Send>,
}

type EngineEventHandler<T> = Box<dyn FnMut(&mut HelmEngine<T>, u64, EventData) + Send>;

#[derive(Debug, Clone, Copy)]
pub struct TickableDeviceEvent {
    pub device_idx: usize,
    pub cycles: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct TickableDeviceHandle {
    pub class_id: u32,
    pub device_idx: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct ArmVirtTickableDevices {
    pub rtc: TickableDeviceHandle,
}

// ── Isa ───────────────────────────────────────────────────────────────────────

/// Which ISA the engine is running.
///
/// Dispatched once per `run()` call via `match self.isa { ... }`.
/// Zero dispatch inside the per-instruction step functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isa {
    RiscV,
    AArch64,
    AArch32,
}

// ── ExecMode ──────────────────────────────────────────────────────────────────

/// Simulation execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecMode {
    /// Pure instruction execution — no syscall interception, no interrupts.
    Functional,
    /// Intercept `ecall` / `svc` and forward to the Linux ABI emulator.
    Syscall,
    /// Full-system: boot a real kernel, deliver interrupts, emulate MMU.
    System,
}

// ── StopReason ────────────────────────────────────────────────────────────────

/// Why `HelmEngine::run()` returned.
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// Ran the requested number of instructions.
    Quantum,
    /// Guest called `exit()`.
    Exit { code: i32 },
    /// Unhandled exception — simulation cannot continue.
    Exception(HartException),
    /// ISA not yet implemented.
    Unsupported,
    /// A JIT debug breakpoint was hit at the given PC.
    Breakpoint,
    /// `jit-verify` found a block whose architectural result disagrees with
    /// the interpreter, and `verify_stop` was set. `pc` is the block entry, so
    /// the caller can decode exactly the block that miscompiled.
    JitVerifyMismatch { pc: u64 },
}

#[cfg(test)]
mod tests;
