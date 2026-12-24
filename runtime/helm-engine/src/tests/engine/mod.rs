use crate::address_space::{drain_pci_bus_remaps, HelmAddressSpace};
use crate::fs::FsState;
use crate::platform::arm_virt::ArmVirtDevices;
use crate::session::{HelmBoard, HelmCore, HelmGic, HelmMachine, HelmVcpu};
use crate::{
    build_simulator_from_request, classify_aarch64_opcode, Aarch64Core, ExecMode, FlatMem,
    HelmEngine, HelmSim, Isa, SimulatorBuildRequest, TimingChoice, VirtualTiming,
};
use helm_arch::aarch64::insn::Opcode;
use helm_arch::Aarch64ArchState;
use helm_core::{AccessType, HartException, MemInterface};
use helm_debug::{GdbTarget, Inspectable};
use helm_hw_pci::{config::PciConfigSpace, Bdf, PciBus, PciEndpoint};
#[cfg(feature = "jit-tiered")]
use helm_jit::cache::PROMOTE_THRESHOLD;
#[cfg(feature = "jit")]
use helm_jit::runtime::{JitRuntimeConfig, DEFAULT_RUNTIME_CONFIG};
#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
use helm_jit::trace::compiler::CompiledTrace;
#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
use helm_jit::trace::exit::TraceInvalidationEvent;
#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
use helm_jit::trace::GUARD_MISS_THRESHOLD;
use helm_platform::{BuiltInPlatform, QuirkSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

mod basics;
mod debug;
mod fs_dispatch;
#[cfg(feature = "jit")]
mod fs_sysreg;
mod helpers;
mod inline_tlb;
#[cfg(feature = "jit")]
mod jit_fs;
#[cfg(feature = "jit")]
mod jit_fs_mmu;
#[cfg(feature = "jit")]
mod jit_se;
#[cfg(feature = "jit")]
mod jit_system;
mod timers_idle;
