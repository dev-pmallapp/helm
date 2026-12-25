//! `HelmSim` debug-connection, memory, board and device accessors.

use crate::address_space::HelmAddressSpace;
use crate::session::Aarch64Core;
use crate::sim::HelmSim;
use crate::sim_debug::{
    debug_connection_arch_label, debug_connection_mode_label, debug_connection_role_label,
    HelmSimGdbTarget,
};
use crate::{session, Isa};
use helm_arch::Aarch64ArchState;
use helm_hw_char::Pl011;
use helm_hw_intc::GicSharedState;
use helm_probe::CpuProbes;

impl HelmSim {
    pub fn debug_connections(&self) -> Vec<helm_debug::DebugConnectionView> {
        let view = match self {
            Self::VirtualTiming(e) => e.session.machine_coordination_view(),
            Self::IntervalTiming(e) => e.session.machine_coordination_view(),
            Self::AccurateTiming(e) => e.session.machine_coordination_view(),
        };
        let selected = match self {
            Self::VirtualTiming(e) => e.selected_debug_runtime_id().0,
            Self::IntervalTiming(e) => e.selected_debug_runtime_id().0,
            Self::AccurateTiming(e) => e.selected_debug_runtime_id().0,
        };
        view.runtimes
            .into_iter()
            .map(|runtime| helm_debug::DebugConnectionView {
                runtime_id: runtime.id.0,
                label: runtime.label,
                arch: debug_connection_arch_label(runtime.isa),
                mode: runtime.mode.map(debug_connection_mode_label),
                role: debug_connection_role_label(runtime.role),
                domain: runtime.domain.0,
                active: runtime.id.0 == selected,
            })
            .collect()
    }

    pub fn active_debug_connection(&self) -> Option<helm_debug::DebugConnectionView> {
        self.debug_connections()
            .into_iter()
            .find(|runtime| runtime.active)
    }

    pub fn select_debug_connection(&mut self, runtime_id: usize) -> bool {
        let id = session::HelmCoreId(runtime_id);
        match self {
            Self::VirtualTiming(e) => {
                if e.session.runtimes.runtime(id).is_some() {
                    e.debug_runtime = Some(id);
                    true
                } else {
                    false
                }
            }
            Self::IntervalTiming(e) => {
                if e.session.runtimes.runtime(id).is_some() {
                    e.debug_runtime = Some(id);
                    true
                } else {
                    false
                }
            }
            Self::AccurateTiming(e) => {
                if e.session.runtimes.runtime(id).is_some() {
                    e.debug_runtime = Some(id);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Mutable reference to the CPU probe bundle.
    pub fn probes_mut(&mut self) -> &mut CpuProbes {
        match self {
            Self::VirtualTiming(e) => &mut e.probes,
            Self::IntervalTiming(e) => &mut e.probes,
            Self::AccurateTiming(e) => &mut e.probes,
        }
    }

    /// Mutable reference to the JIT probe bundle.
    #[cfg(feature = "jit")]
    pub fn jit_probes_mut(&mut self) -> &mut helm_probe::JitProbes {
        match self {
            Self::VirtualTiming(e) => &mut e.jit_probes,
            Self::IntervalTiming(e) => &mut e.jit_probes,
            Self::AccurateTiming(e) => &mut e.jit_probes,
        }
    }

    /// Run a closure against the live AArch64 architectural state when present.
    pub fn with_a64_state_mut<R>(
        &mut self,
        f: impl FnOnce(&mut Aarch64ArchState) -> R,
    ) -> Option<R> {
        match self {
            Self::VirtualTiming(e) => e.with_a64_state_mut(f),
            Self::IntervalTiming(e) => e.with_a64_state_mut(f),
            Self::AccurateTiming(e) => e.with_a64_state_mut(f),
        }
    }

    /// Run a closure against the live RISC-V architectural state when present.
    pub fn with_rv64_state_mut<R>(
        &mut self,
        f: impl FnOnce(&mut session::RiscvCore) -> R,
    ) -> Option<R> {
        match self {
            Self::VirtualTiming(e) => e.with_rv64_state_mut(f),
            Self::IntervalTiming(e) => e.with_rv64_state_mut(f),
            Self::AccurateTiming(e) => e.with_rv64_state_mut(f),
        }
    }

    /// Run a closure against the live system-memory surface when a system board
    /// is currently realized.
    pub fn with_system_memory_mut<R>(
        &mut self,
        f: impl FnOnce(&mut HelmAddressSpace) -> R,
    ) -> Option<R> {
        match self {
            Self::VirtualTiming(e) => e.with_system_memory_mut(f),
            Self::IntervalTiming(e) => e.with_system_memory_mut(f),
            Self::AccurateTiming(e) => e.with_system_memory_mut(f),
        }
    }

    /// Run a closure against the live system-memory surface (immutable).
    pub fn with_system_memory<R>(&self, f: impl FnOnce(&HelmAddressSpace) -> R) -> Option<R> {
        match self {
            Self::VirtualTiming(e) => e.with_system_memory(f),
            Self::IntervalTiming(e) => e.with_system_memory(f),
            Self::AccurateTiming(e) => e.with_system_memory(f),
        }
    }

    /// Read `size` bytes from guest memory (for debugging).
    /// Read up to 8 bytes of guest memory, little-endian, for inspection.
    ///
    /// Routes through the address space that is live for the current
    /// `ExecMode` — the board's `HelmAddressSpace` in FS mode, the SE `FlatMem`
    /// otherwise — translating through the active vCPU's MMU when `translate`
    /// is set. Returns `0xDEAD` when the read cannot be satisfied, preserving
    /// the previous sentinel.
    pub fn read_mem_ex(&mut self, addr: u64, size: usize, translate: bool) -> u64 {
        let Some(bytes) = self.inspect_memory_ex(addr, size, translate) else {
            return 0xDEAD;
        };
        let mut val = 0u64;
        for (i, b) in bytes.iter().take(8).enumerate() {
            val |= u64::from(*b) << (i * 8);
        }
        val
    }

    /// [`Self::read_mem_ex`] with MMU translation enabled.
    pub fn read_mem(&mut self, addr: u64, size: usize) -> u64 {
        self.read_mem_ex(addr, size, true)
    }

    /// Read a byte range of guest memory, honouring the active address space.
    pub fn inspect_memory_ex(&mut self, addr: u64, len: usize, translate: bool) -> Option<Vec<u8>> {
        match self {
            Self::VirtualTiming(e) => e.debug_read_memory(addr, len, translate),
            Self::IntervalTiming(e) => e.debug_read_memory(addr, len, translate),
            Self::AccurateTiming(e) => e.debug_read_memory(addr, len, translate),
        }
    }

    /// Write a byte range of guest memory, honouring the active address space.
    pub fn write_memory_ex(&mut self, addr: u64, data: &[u8], translate: bool) -> bool {
        match self {
            Self::VirtualTiming(e) => e.debug_write_memory(addr, data, translate),
            Self::IntervalTiming(e) => e.debug_write_memory(addr, data, translate),
            Self::AccurateTiming(e) => e.debug_write_memory(addr, data, translate),
        }
    }

    /// Start a blocking GDB RSP server on localhost and serve the current simulator.
    pub fn serve_gdb(&mut self, port: u16) -> Result<(), helm_debug::DebugError> {
        let server = helm_debug::RspServer::new(port);
        let mut target = HelmSimGdbTarget::new(self);
        server
            .listen(&mut target)
            .map_err(helm_debug::DebugError::from)
    }

    /// Apply an ARM core model, setting MIDR_EL1 and ID registers.
    ///
    /// `model_name` is case-insensitive: `"cortex-a55"`, `"neoverse-n1"`, etc.
    /// Returns `Err(String)` for unknown names.
    pub fn set_cpu_model(&mut self, model_name: &str) -> Result<(), String> {
        self.set_cpu_model_with(model_name, None, None)
    }

    /// Apply an ARM core model at an architecture version (`"v8.3"`,
    /// `"v9.3"`; default: the model's own) with a pointer-authentication
    /// algorithm (`"qarma5"`, the default, or `"qarma3"`, Armv8.3 and up).
    /// The version decides which pointer authentication is advertised: none
    /// before v8.3, FEAT_PAuth from v8.3, FEAT_PAuth2 + FEAT_FPAC +
    /// FEAT_FPACCOMBINE from v8.6. Issue #296.
    pub fn set_cpu_model_with(
        &mut self,
        model_name: &str,
        arch_version: Option<&str>,
        pauth: Option<&str>,
    ) -> Result<(), String> {
        use helm_arch::aarch64::pauth::PacAlgorithm;
        let m = helm_arch::ArmCoreModel::from_name(model_name)
            .ok_or_else(|| format!(
                "Unknown ARM core model '{model_name}'. Valid: generic, cortex-a53, cortex-a55, cortex-a73, \
                 neoverse-n1, cortex-a78, cortex-x1, cortex-a510, cortex-a710"
            ))?;
        let version = match arch_version {
            None => m.arch_version(),
            Some(v) => helm_arch::ArmArchVersion::from_name(v).ok_or_else(|| {
                format!("Unknown Arm architecture version '{v}' (expected v8.0 .. v9.5)")
            })?,
        };
        let alg = match pauth.map(str::to_ascii_lowercase).as_deref() {
            None | Some("qarma5") => PacAlgorithm::Qarma5,
            Some("qarma3") => PacAlgorithm::Qarma3,
            Some(other) => {
                return Err(format!(
                    "Unknown pointer-authentication algorithm '{other}' (expected qarma5 or qarma3)"
                ))
            }
        };
        helm_arch::aarch64::core_model::check_pauth_algorithm(version, alg)?;
        fn apply_all<T: helm_timing::TimingModel>(
            e: &mut crate::HelmEngine<T>,
            apply: impl Fn(&mut helm_arch::Aarch64ArchState),
        ) {
            if let Some(s) = e.session.aarch64_mut().and_then(Aarch64Core::state_mut) {
                apply(s);
            }
            if let Some(machine) = e.session.aarch64_mut().and_then(Aarch64Core::machine_mut) {
                for vcpu in &mut machine.vcpus {
                    apply(&mut vcpu.arch);
                }
            }
        }
        let apply = |a: &mut helm_arch::Aarch64ArchState| {
            m.apply_with(a, version, alg)
                .expect("version and algorithm were checked");
        };
        // Blocks built under the old ID registers may hold a PAC hint compiled
        // as a NOP (`pac_hints_are_nops`, #295); the new model can make it
        // sign, so drop all compiled code, as `IC IALLU` does (#296).
        fn flush_compiled_code<T: helm_timing::TimingModel>(e: &mut crate::HelmEngine<T>) {
            #[cfg(feature = "jit")]
            {
                if let Some(cache) = e.jit_cache.as_mut() {
                    cache.flush();
                }
                e.invalidate_jit_traces(helm_jit::trace::exit::TraceInvalidationEvent::CodePatch);
            }
            #[cfg(not(feature = "jit"))]
            let _ = e;
        }
        match self {
            Self::VirtualTiming(e) => {
                apply_all(e, apply);
                flush_compiled_code(e);
            }
            Self::IntervalTiming(e) => {
                apply_all(e, apply);
                flush_compiled_code(e);
            }
            Self::AccurateTiming(e) => {
                apply_all(e, apply);
                flush_compiled_code(e);
            }
        }
        Ok(())
    }

    /// Set the virtual-time scale factor for all vCPUs.
    /// Each instruction advances the tick counter by `scale` instead of 1.
    /// Higher values make delay loops and timer waits complete faster.
    pub fn set_tick_scale(&mut self, scale: u64) {
        let scale = scale.max(1);
        let apply = |machine: &mut crate::session::HelmBoard| {
            for vcpu in &mut machine.vcpus {
                vcpu.fs.tick_scale = scale;
            }
        };
        match self {
            Self::VirtualTiming(e) => {
                if let Some(machine) = e.session.aarch64_mut().and_then(Aarch64Core::machine_mut) {
                    apply(machine);
                }
            }
            Self::IntervalTiming(e) => {
                if let Some(machine) = e.session.aarch64_mut().and_then(Aarch64Core::machine_mut) {
                    apply(machine);
                }
            }
            Self::AccurateTiming(e) => {
                if let Some(machine) = e.session.aarch64_mut().and_then(Aarch64Core::machine_mut) {
                    apply(machine);
                }
            }
        }
    }

    // ── Device introspection ────────────────────────────────────────────────

    /// Immutable reference to the RISC-V architectural state (if ISA == RiscV).
    pub fn rv64_state(&self) -> Option<&session::RiscvCore> {
        match self {
            Self::VirtualTiming(e) => e.session.riscv(),
            Self::IntervalTiming(e) => e.session.riscv(),
            Self::AccurateTiming(e) => e.session.riscv(),
        }
    }

    /// Read a general-purpose register (ISA-agnostic).
    ///
    /// For AArch64: x0-x30 plus x31=SP.
    /// For RISC-V: x0-x31 (x0 always 0).
    pub fn read_gpr(&self, n: usize) -> Option<u64> {
        if let Some(a64) = self.a64_state() {
            Some(if n < 31 { a64.x[n] } else { a64.current_sp() })
        } else if let Some(rv) = self.rv64_state() {
            if n < 32 {
                Some(rv.iregs[n])
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Query GICv2 pending interrupt mask for a given 32-IRQ register bank.
    ///
    /// `reg_index` selects which group of 32 IRQs: 0 = IRQs 0-31 (private to
    /// `cpu`), 1 = IRQs 32-63, etc. For private IRQs (reg 0), the per-CPU
    /// banked pending bits are returned.
    pub fn gic_pending_mask(&self, cpu: usize, reg_index: usize) -> Option<u32> {
        self.with_gicv2_state(|gic| {
            if reg_index == 0 {
                gic.private_pending_for_cpu(cpu)
            } else if reg_index < gic.dist.pending.len() {
                gic.dist.pending[reg_index]
            } else {
                0
            }
        })
    }

    /// Query GICv2 enabled interrupt mask for a given 32-IRQ register bank.
    pub fn gic_enabled_mask(&self, cpu: usize, reg_index: usize) -> Option<u32> {
        self.with_gicv2_state(|gic| {
            if reg_index == 0 {
                gic.private_enabled_for_cpu(cpu)
            } else if reg_index < gic.dist.enabled.len() {
                gic.dist.enabled[reg_index]
            } else {
                0
            }
        })
    }

    /// Query GICv2 active interrupt mask for a given 32-IRQ register bank.
    pub fn gic_active_mask(&self, cpu: usize, reg_index: usize) -> Option<u32> {
        self.with_gicv2_state(|gic| {
            if reg_index == 0 {
                gic.private_active_for_cpu(cpu)
            } else if reg_index < gic.dist.active.len() {
                gic.dist.active[reg_index]
            } else {
                0
            }
        })
    }

    /// Run a closure against the live GICv2 shared state (if present).
    pub(crate) fn with_gicv2_state<R>(&self, f: impl FnOnce(&GicSharedState) -> R) -> Option<R> {
        let board = self.board()?;
        match board.gic.as_ref()? {
            session::HelmGic::V2(shared) => {
                let state = shared.lock().ok()?;
                Some(f(&state))
            }
            session::HelmGic::V3(_) => None,
        }
    }

    // ── UART (PL011) introspection ─────────────────────────────────────

    /// Total bytes transmitted through the platform UART.
    pub fn uart_tx_count(&self) -> Option<u64> {
        let board = self.board()?;
        let uart_idx = board.devs.uart_idx;
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(|u| u.tx_count.get()))?
    }

    /// Total bytes received (read from RX FIFO) through the platform UART.
    pub fn uart_rx_count(&self) -> Option<u64> {
        let board = self.board()?;
        let uart_idx = board.devs.uart_idx;
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(|u| u.rx_count.get()))?
    }

    /// Borrow the platform UART's `(tx_count, rx_count)` `PerfCounter`
    /// handles. Used by helm-python's SimObject-tree walker to adopt
    /// them into the registry under the canonical path the user
    /// gave the `Pl011` pyclass (e.g. `system.uart`).
    ///
    /// Returns `None` if no aarch64 board exists or no PL011 is
    /// configured.
    pub fn pl011_perf_counters(
        &self,
    ) -> Option<(helm_stats::PerfCounter, helm_stats::PerfCounter)> {
        let board = self.board()?;
        let uart_idx = board.devs.uart_idx;
        self.with_system_memory(|sys| {
            sys.device_as::<Pl011>(uart_idx)
                .map(|u| (u.tx_count.clone(), u.rx_count.clone()))
        })?
    }

    /// Whether the UART transmit FIFO is full (always false in simulation).
    pub fn uart_is_tx_full(&self) -> Option<bool> {
        let board = self.board()?;
        let uart_idx = board.devs.uart_idx;
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(|u| u.is_tx_full()))?
    }

    /// Whether the UART receive FIFO is empty.
    pub fn uart_is_rx_empty(&self) -> Option<bool> {
        let board = self.board()?;
        let uart_idx = board.devs.uart_idx;
        self.with_system_memory(|sys| sys.device_as::<Pl011>(uart_idx).map(|u| u.is_rx_empty()))?
    }

    /// Immutable reference to the FS-mode board (if present).
    pub(crate) fn board(&self) -> Option<&session::HelmBoard> {
        match self {
            Self::VirtualTiming(e) => e.session.aarch64().and_then(Aarch64Core::machine),
            Self::IntervalTiming(e) => e.session.aarch64().and_then(Aarch64Core::machine),
            Self::AccurateTiming(e) => e.session.aarch64().and_then(Aarch64Core::machine),
        }
    }

    /// Return the ISA of the current simulation.
    pub fn isa(&self) -> Isa {
        match self {
            Self::VirtualTiming(e) => e.isa,
            Self::IntervalTiming(e) => e.isa,
            Self::AccurateTiming(e) => e.isa,
        }
    }
}
