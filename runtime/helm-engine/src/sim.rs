//! `HelmSim`: the PyO3 boundary enum over the timing variants.

use crate::engine::{GuestCounter, HelmEngine};
use crate::platform::arm_virt;
use crate::{loader, session, EngineLoadError, Isa, StopReason};
use helm_arch::Aarch64ArchState;
use helm_event::Tick;
use helm_plugin::HelmPluginRegistry;
use helm_stats::{JitPerfStats, StatsProducer, StatsRegistry};
use helm_timing::{AccurateTiming, IntervalTiming, VirtualTiming};

// ── HelmSim ───────────────────────────────────────────────────────────────────

/// The PyO3 boundary — one enum variant per timing model.
///
/// Python calls `build_simulator()` which returns a `HelmSim`.
/// All Python-facing methods dispatch into the appropriate arm.
pub enum HelmSim {
    VirtualTiming(HelmEngine<VirtualTiming>),
    IntervalTiming(HelmEngine<IntervalTiming>),
    AccurateTiming(HelmEngine<AccurateTiming>),
}

#[derive(Clone, Copy)]
pub(crate) enum DebugArchDispatch {
    Aarch64,
    RiscV,
}

impl HelmSim {
    pub fn run(&mut self, max_insns: u64) -> StopReason {
        match self {
            Self::VirtualTiming(e) => e.run(max_insns),
            Self::IntervalTiming(e) => e.run(max_insns),
            Self::AccurateTiming(e) => e.run(max_insns),
        }
    }

    pub fn insns_retired(&self) -> u64 {
        match self {
            Self::VirtualTiming(e) => e.insns_retired,
            Self::IntervalTiming(e) => e.insns_retired,
            Self::AccurateTiming(e) => e.insns_retired,
        }
    }

    pub fn current_cycles(&self) -> Tick {
        match self {
            Self::VirtualTiming(e) => e.current_cycles(),
            Self::IntervalTiming(e) => e.current_cycles(),
            Self::AccurateTiming(e) => e.current_cycles(),
        }
    }

    /// See [`HelmEngine::guest_counter`].
    pub fn guest_counter(&self) -> Option<GuestCounter> {
        match self {
            Self::VirtualTiming(e) => e.guest_counter(),
            Self::IntervalTiming(e) => e.guest_counter(),
            Self::AccurateTiming(e) => e.guest_counter(),
        }
    }

    pub fn jit_perf_stats(&self) -> JitPerfStats {
        match self {
            Self::VirtualTiming(e) => e.jit_perf_stats(),
            Self::IntervalTiming(e) => e.jit_perf_stats(),
            Self::AccurateTiming(e) => e.jit_perf_stats(),
        }
    }

    /// Borrow the engine's hierarchical stats registry. See
    /// [`HelmEngine::stats_registry`] for semantics.
    pub fn stats_registry(&mut self) -> &mut StatsRegistry {
        match self {
            Self::VirtualTiming(e) => e.stats_registry(),
            Self::IntervalTiming(e) => e.stats_registry(),
            Self::AccurateTiming(e) => e.stats_registry(),
        }
    }

    /// Register a durable `StatsProducer` at `path`. Forwards to
    /// [`HelmEngine::register_producer`] for the active timing
    /// variant.
    pub fn register_producer(
        &mut self,
        path: impl Into<String>,
        producer: Box<dyn StatsProducer + Send + Sync + 'static>,
    ) {
        match self {
            Self::VirtualTiming(e) => e.register_producer(path, producer),
            Self::IntervalTiming(e) => e.register_producer(path, producer),
            Self::AccurateTiming(e) => e.register_producer(path, producer),
        }
    }

    pub fn jit_enabled(&self) -> bool {
        match self {
            Self::VirtualTiming(e) => e.jit_enabled(),
            Self::IntervalTiming(e) => e.jit_enabled(),
            Self::AccurateTiming(e) => e.jit_enabled(),
        }
    }

    pub fn user_stage2_insn_abort_stats(&self) -> Option<(u64, u64)> {
        match self {
            Self::VirtualTiming(e) => e.user_stage2_insn_abort_stats(),
            Self::IntervalTiming(e) => e.user_stage2_insn_abort_stats(),
            Self::AccurateTiming(e) => e.user_stage2_insn_abort_stats(),
        }
    }

    pub fn aarch64_mmu_stats(&self) -> Option<helm_arch::aarch64::mmu::TlbStats> {
        match self {
            Self::VirtualTiming(e) => e.aarch64_mmu_stats(),
            Self::IntervalTiming(e) => e.aarch64_mmu_stats(),
            Self::AccurateTiming(e) => e.aarch64_mmu_stats(),
        }
    }

    pub fn set_pc(&mut self, pc: u64) {
        match self {
            Self::VirtualTiming(e) => e.set_pc(pc),
            Self::IntervalTiming(e) => e.set_pc(pc),
            Self::AccurateTiming(e) => e.set_pc(pc),
        }
    }

    pub fn load_bytes(&mut self, addr: u64, bytes: &[u8]) {
        match self {
            Self::VirtualTiming(e) => e.load_bytes(addr, bytes),
            Self::IntervalTiming(e) => e.load_bytes(addr, bytes),
            Self::AccurateTiming(e) => e.load_bytes(addr, bytes),
        }
    }

    /// Load an AArch64 ELF binary and configure the engine for SE mode.
    pub fn load_aarch64_elf(
        &mut self,
        path: &str,
        argv: &[&str],
        envp: &[&str],
    ) -> Result<(), EngineLoadError> {
        match self {
            Self::VirtualTiming(e) => e.load_aarch64_elf(path, argv, envp),
            Self::IntervalTiming(e) => e.load_aarch64_elf(path, argv, envp),
            Self::AccurateTiming(e) => e.load_aarch64_elf(path, argv, envp),
        }
    }

    /// Load a static RISC-V 64 ELF binary and configure the simulator for SE mode.
    pub fn load_riscv64_elf(
        &mut self,
        path: &str,
        argv: &[&str],
        envp: &[&str],
    ) -> Result<(), EngineLoadError> {
        match self {
            Self::VirtualTiming(e) => e.load_riscv64_elf(path, argv, envp),
            Self::IntervalTiming(e) => e.load_riscv64_elf(path, argv, envp),
            Self::AccurateTiming(e) => e.load_riscv64_elf(path, argv, envp),
        }
    }

    /// Load an ARM64 Linux Image and configure the simulator for FS mode.
    ///
    /// `append` overrides the DTB `/chosen/bootargs` (highest precedence).
    pub fn load_aarch64_kernel(
        &mut self,
        kernel_path: &str,
        dtb_path: &str,
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        match self {
            Self::VirtualTiming(e) => e.load_aarch64_kernel(
                kernel_path,
                dtb_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::IntervalTiming(e) => e.load_aarch64_kernel(
                kernel_path,
                dtb_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::AccurateTiming(e) => e.load_aarch64_kernel(
                kernel_path,
                dtb_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
        }
    }

    /// Load an ARM64 Linux Image using a Rust-generated baseline DTB.
    pub fn load_aarch64_kernel_auto_dtb(
        &mut self,
        kernel_path: &str,
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        match self {
            Self::VirtualTiming(e) => e.load_aarch64_kernel_auto_dtb(
                kernel_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::IntervalTiming(e) => e.load_aarch64_kernel_auto_dtb(
                kernel_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::AccurateTiming(e) => e.load_aarch64_kernel_auto_dtb(
                kernel_path,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
        }
    }

    /// Load an ARM64 Linux Image using an in-memory DTB blob.
    pub fn load_aarch64_kernel_dtb_bytes(
        &mut self,
        kernel_path: &str,
        dtb_data: &[u8],
        initrd_path: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        boot_el: Option<u8>,
    ) -> Result<(), EngineLoadError> {
        match self {
            Self::VirtualTiming(e) => e.load_aarch64_kernel_dtb_bytes(
                kernel_path,
                dtb_data,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::IntervalTiming(e) => e.load_aarch64_kernel_dtb_bytes(
                kernel_path,
                dtb_data,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
            Self::AccurateTiming(e) => e.load_aarch64_kernel_dtb_bytes(
                kernel_path,
                dtb_data,
                initrd_path,
                append,
                num_cpus,
                gic_version,
                boot_el,
            ),
        }
    }

    /// Get mutable reference to the legacy callback-plugin registry.
    ///
    /// Prefer probe/session-backed observation (`helm-probe` / `helm-spy`)
    /// for new instrumentation code. This accessor remains for compatibility
    /// with existing plugin-backed helpers.
    pub fn plugins_mut(&mut self) -> &mut HelmPluginRegistry {
        match self {
            Self::VirtualTiming(e) => &mut e.plugins,
            Self::IntervalTiming(e) => &mut e.plugins,
            Self::AccurateTiming(e) => &mut e.plugins,
        }
    }

    /// Get the loaded ELF symbol table.
    pub fn symbols(&self) -> &[loader::ElfSymbol] {
        match self {
            Self::VirtualTiming(e) => &e.symbols,
            Self::IntervalTiming(e) => &e.symbols,
            Self::AccurateTiming(e) => &e.symbols,
        }
    }

    /// Resolve a symbol name to its address. Returns None if not found.
    pub fn resolve_symbol(&self, name: &str) -> Option<u64> {
        self.symbols()
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.addr)
    }

    pub fn has_unimplemented_instructions(&self) -> bool {
        match self {
            Self::VirtualTiming(e) => e.has_unimplemented_instructions(),
            Self::IntervalTiming(e) => e.has_unimplemented_instructions(),
            Self::AccurateTiming(e) => e.has_unimplemented_instructions(),
        }
    }

    pub fn unimplemented_instruction_count(&self) -> usize {
        match self {
            Self::VirtualTiming(e) => e.unimplemented_instruction_count(),
            Self::IntervalTiming(e) => e.unimplemented_instruction_count(),
            Self::AccurateTiming(e) => e.unimplemented_instruction_count(),
        }
    }

    /// Immutable reference to the AArch64 architectural state (if ISA == AArch64).
    pub fn a64_state(&self) -> Option<&Aarch64ArchState> {
        match self {
            Self::VirtualTiming(e) => e.aarch64_state_for_current_context(),
            Self::IntervalTiming(e) => e.aarch64_state_for_current_context(),
            Self::AccurateTiming(e) => e.aarch64_state_for_current_context(),
        }
    }

    /// Current program counter.
    pub fn pc(&self) -> u64 {
        match self {
            Self::VirtualTiming(e) => e
                .aarch64_state_for_current_context()
                .map_or_else(|| e.session.riscv().map_or(0, |r| r.pc), |s| s.pc),
            Self::IntervalTiming(e) => e
                .aarch64_state_for_current_context()
                .map_or_else(|| e.session.riscv().map_or(0, |r| r.pc), |s| s.pc),
            Self::AccurateTiming(e) => e
                .aarch64_state_for_current_context()
                .map_or_else(|| e.session.riscv().map_or(0, |r| r.pc), |s| s.pc),
        }
    }

    pub fn active_debug_arch(&self) -> Option<Isa> {
        match self {
            Self::VirtualTiming(e) => e
                .session
                .runtimes
                .runtime(e.selected_debug_runtime_id())
                .map(session::HelmCore::isa),
            Self::IntervalTiming(e) => e
                .session
                .runtimes
                .runtime(e.selected_debug_runtime_id())
                .map(session::HelmCore::isa),
            Self::AccurateTiming(e) => e
                .session
                .runtimes
                .runtime(e.selected_debug_runtime_id())
                .map(session::HelmCore::isa),
        }
    }

    pub fn debug_pc(&self) -> u64 {
        match self.active_debug_arch() {
            Some(Isa::AArch64) => match self {
                Self::VirtualTiming(e) => e
                    .debug_aarch64_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
                Self::IntervalTiming(e) => e
                    .debug_aarch64_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
                Self::AccurateTiming(e) => e
                    .debug_aarch64_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
            },
            Some(Isa::RiscV) => match self {
                Self::VirtualTiming(e) => e
                    .debug_riscv_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
                Self::IntervalTiming(e) => e
                    .debug_riscv_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
                Self::AccurateTiming(e) => e
                    .debug_riscv_state_for_selected_runtime()
                    .map_or(0, |state| state.pc),
            },
            _ => 0,
        }
    }

    pub fn debug_read_gpr(&self, n: usize) -> Option<u64> {
        match self.active_debug_arch()? {
            Isa::AArch64 => match self {
                Self::VirtualTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
            }
            .map(|state| {
                if n < 31 {
                    state.x[n]
                } else {
                    state.current_sp()
                }
            }),
            Isa::RiscV => match self {
                Self::VirtualTiming(e) => e.debug_riscv_state_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_riscv_state_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_riscv_state_for_selected_runtime(),
            }
            .and_then(|state| state.iregs.get(n).copied()),
            Isa::AArch32 => None,
        }
    }

    pub fn debug_sp(&self) -> Option<u64> {
        match self.active_debug_arch()? {
            Isa::AArch64 => self.debug_read_gpr(31),
            Isa::RiscV => self.debug_read_gpr(2),
            Isa::AArch32 => None,
        }
    }

    pub fn debug_set_pc(&mut self, pc: u64) -> bool {
        match self.active_debug_arch() {
            Some(Isa::AArch64) => match self {
                Self::VirtualTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
            }
            .map(|state| state.pc = pc)
            .is_some(),
            Some(Isa::RiscV) => match self {
                Self::VirtualTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
            }
            .map(|state| state.pc = pc)
            .is_some(),
            _ => false,
        }
    }

    pub fn debug_write_gpr(&mut self, n: usize, val: u64) -> bool {
        match self.active_debug_arch() {
            Some(Isa::AArch64) => {
                if n > 31 {
                    return false;
                }
                match self {
                    Self::VirtualTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                    Self::IntervalTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                    Self::AccurateTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                }
                .map(|state| {
                    if n < 31 {
                        state.x[n] = val;
                    } else {
                        state.write_xsp(31, val);
                    }
                })
                .is_some()
            }
            Some(Isa::RiscV) => {
                if n >= 32 {
                    return false;
                }
                match self {
                    Self::VirtualTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                    Self::IntervalTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                    Self::AccurateTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                }
                .map(|state| {
                    if n != 0 {
                        state.iregs[n] = val;
                    }
                })
                .is_some()
            }
            _ => false,
        }
    }

    pub fn debug_vn(&self, n: usize) -> Option<(u64, u64)> {
        match self {
            Self::VirtualTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
            Self::IntervalTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
            Self::AccurateTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
        }
        .map(|state| {
            let val = state.v[n];
            (val as u64, (val >> 64) as u64)
        })
    }

    pub fn debug_nzcv(&self) -> Option<u32> {
        match self {
            Self::VirtualTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.nzcv),
            Self::IntervalTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.nzcv),
            Self::AccurateTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.nzcv),
        }
    }

    pub fn debug_current_el(&self) -> Option<u8> {
        match self {
            Self::VirtualTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.current_el),
            Self::IntervalTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.current_el),
            Self::AccurateTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.current_el),
        }
    }

    pub fn debug_daif(&self) -> Option<u32> {
        match self {
            Self::VirtualTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.daif),
            Self::IntervalTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.daif),
            Self::AccurateTiming(e) => e
                .debug_aarch64_state_for_selected_runtime()
                .map(|state| state.daif),
        }
    }

    pub fn save_debug_checkpoint_values(&self) -> Option<Vec<(String, u64)>> {
        match self.active_debug_arch()? {
            Isa::AArch64 => {
                let a64 = match self {
                    Self::VirtualTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
                    Self::IntervalTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
                    Self::AccurateTiming(e) => e.debug_aarch64_state_for_selected_runtime(),
                }?;
                let mut vals = Vec::with_capacity(34);
                vals.push(("pc".to_string(), a64.pc));
                vals.push(("sp".to_string(), a64.current_sp()));
                vals.push(("nzcv".to_string(), u64::from(a64.nzcv)));
                for (idx, reg) in a64.x.iter().enumerate() {
                    vals.push((format!("x{idx}"), *reg));
                }
                Some(vals)
            }
            Isa::RiscV => {
                let rv = match self {
                    Self::VirtualTiming(e) => e.debug_riscv_state_for_selected_runtime(),
                    Self::IntervalTiming(e) => e.debug_riscv_state_for_selected_runtime(),
                    Self::AccurateTiming(e) => e.debug_riscv_state_for_selected_runtime(),
                }?;
                let mut vals = Vec::with_capacity(33);
                vals.push(("pc".to_string(), rv.pc));
                for (idx, reg) in rv.iregs.iter().enumerate() {
                    vals.push((format!("x{idx}"), *reg));
                }
                Some(vals)
            }
            Isa::AArch32 => None,
        }
    }

    pub fn restore_debug_checkpoint_values(&mut self, restored: &[(String, u64)]) -> bool {
        match self.active_debug_arch() {
            Some(Isa::AArch64) => match self {
                Self::VirtualTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_aarch64_state_mut_for_selected_runtime(),
            }
            .map(|a64| {
                for (name, value) in restored {
                    if name.starts_with("debug.") {
                        continue;
                    } else if name == "pc" {
                        a64.pc = *value;
                    } else if name == "sp" {
                        a64.write_xsp(31, *value);
                    } else if name == "nzcv" {
                        a64.nzcv = *value as u32;
                    } else if let Some(idx) =
                        name.strip_prefix('x').and_then(|s| s.parse::<usize>().ok())
                    {
                        if idx < 31 {
                            a64.x[idx] = *value;
                        }
                    }
                }
            })
            .is_some(),
            Some(Isa::RiscV) => match self {
                Self::VirtualTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                Self::IntervalTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
                Self::AccurateTiming(e) => e.debug_riscv_state_mut_for_selected_runtime(),
            }
            .map(|rv| {
                for (name, value) in restored {
                    if name.starts_with("debug.") {
                        continue;
                    } else if name == "pc" {
                        rv.pc = *value;
                    } else if let Some(idx) =
                        name.strip_prefix('x').and_then(|s| s.parse::<usize>().ok())
                    {
                        if idx < rv.iregs.len() && idx != 0 {
                            rv.iregs[idx] = *value;
                        }
                    }
                }
                rv.iregs[0] = 0;
            })
            .is_some(),
            _ => false,
        }
    }
}
