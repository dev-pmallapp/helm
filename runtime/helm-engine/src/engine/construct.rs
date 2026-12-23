//! `HelmEngine` construction, memory/PC access and unimplemented-instruction accounting.

use super::{GuestCounter, HelmEngine};
use crate::aarch64_decode_cache::Aarch64DecodeCache;
use crate::se::SyscallHandler;
use crate::session::{Aarch64Core, HelmCore, HelmCoreSet, HelmMachine, RiscvCore};
use crate::timing_mem::{TimingMemModel, TimingMemModelConfig};
use crate::{
    session, ExecMode, Isa, UnimplementedInstructionSite, IRQ_POLL_INTERVAL, TIMER_CHECK_INTERVAL,
};
use helm_arch::aarch64::mmu;
use helm_arch::Aarch64ArchState;
use helm_core::{AccessType, MemInterface};
use helm_event::{EventQueue, Tick};
use helm_memory::FlatMem;
use helm_plugin::HelmPluginRegistry;
use helm_probe::CpuProbes;
use helm_stats::{CpuStats, JitPerfStats, StatsRegistry};
use helm_timing::TimingModel;
use std::collections::HashMap;

impl<T: TimingModel> HelmEngine<T> {
    pub fn new(isa: Isa, mode: ExecMode, timing: T, mem_base: u64, mem_size: usize) -> Self {
        let runtimes = match (isa, mode) {
            (Isa::RiscV, _) => HelmCoreSet::new_primary(HelmCore::Riscv(RiscvCore::default())),
            (Isa::AArch64, ExecMode::Functional) => HelmCoreSet::new_primary(HelmCore::Aarch64(
                Aarch64Core::Functional(Aarch64ArchState::new()),
            )),
            (Isa::AArch64, _) => HelmCoreSet::new_primary(HelmCore::Aarch64(Aarch64Core::Disabled)),
            (Isa::AArch32, _) => HelmCoreSet::default(),
        };
        Self {
            isa,
            mode,
            timing,
            timing_mem_model: TimingMemModel::new(TimingMemModelConfig::default()),
            session: HelmMachine::from_runtimes(runtimes),
            mem_size,
            memory: FlatMem::new(mem_base, mem_size),
            aarch64_decode_cache: Aarch64DecodeCache::new(),
            events: EventQueue::new(),
            insns_retired: 0,
            jit_stats: JitPerfStats::default(),
            cpu_stats: vec![CpuStats::new()],
            stats_registry: StatsRegistry::new(),
            stats_registered: false,
            durable_producers: Vec::new(),
            timer_countdown: TIMER_CHECK_INTERVAL,
            irq_poll_countdown: IRQ_POLL_INTERVAL,
            events_drained: 0,
            fs_status_countdown: 50_000_000,
            active_fs_vcpu: 0,
            debug_runtime: None,
            plugins: HelmPluginRegistry::new(),
            probes: CpuProbes::default(),
            next_event_class_id: 1,
            event_handlers: HashMap::new(),
            symbols: Vec::new(),
            unimplemented_instruction_sites: std::collections::HashSet::new(),
            #[cfg(feature = "jit")]
            jit_cache: None,
            #[cfg(feature = "jit")]
            jit_backend: None,
            #[cfg(feature = "jit")]
            jit_hot_backend: None,
            #[cfg(feature = "jit")]
            jit_code_memory: helm_jit::arena::CodeMemory::Rwx,
            #[cfg(feature = "jit-stencil")]
            jit_rv64_backend: None,
            #[cfg(feature = "jit")]
            jit_enabled: false,
            #[cfg(feature = "jit")]
            jit_runtime_config: helm_jit::runtime::DEFAULT_RUNTIME_CONFIG,
            #[cfg(feature = "jit")]
            jit_decode_buf: Vec::with_capacity(64),
            #[cfg(feature = "jit")]
            jit_se_tlb: None,
            #[cfg(feature = "jit")]
            jit_trace_cache: None,
            #[cfg(feature = "jit")]
            jit_trace_recorder: None,
            #[cfg(feature = "jit")]
            jit_fs_flat_dirty: false,
            #[cfg(feature = "jit")]
            jit_debug: helm_jit::debug::JitDebugController::new(),
            #[cfg(feature = "jit")]
            jit_interp_range: None,
            #[cfg(feature = "jit")]
            jit_interp_invert: false,
            #[cfg(feature = "jit")]
            jit_probes: helm_probe::JitProbes::default(),
        }
        .with_initial_runtime_mode(mode)
    }

    pub fn with_timing_mem_model_config(mut self, config: TimingMemModelConfig) -> Self {
        self.timing_mem_model = TimingMemModel::new(config);
        self
    }

    pub(crate) fn with_initial_runtime_mode(mut self, mode: ExecMode) -> Self {
        let _ = self.session.set_riscv_mode(mode);
        self
    }

    /// Set the program counter (reset vector).
    pub fn set_pc(&mut self, pc: u64) {
        if let Some(rv) = self.session.riscv_mut() {
            rv.pc = pc;
        }
        if let Some(a64) = self.session.aarch64_mut().and_then(Aarch64Core::state_mut) {
            a64.pc = pc;
        }
        if let Some(machine) = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
        {
            if let Some(vcpu0) = machine.vcpus.first_mut() {
                vcpu0.arch.pc = pc;
                vcpu0.powered_on = true;
            }
        }
    }

    /// Load bytes into memory (e.g. from ELF loader).
    pub fn load_bytes(&mut self, addr: u64, bytes: &[u8]) {
        self.memory.load_bytes(addr, bytes);
    }

    // ── Debug memory access ─────────────────────────────────────────────────
    //
    // The hot-path `MemInterface::read_mem` on this engine always reads
    // `self.memory`, the SE-mode `FlatMem`. In `ExecMode::System` the guest's
    // memory lives in the board's `HelmAddressSpace` instead, so every
    // inspection path built on the SE accessor (`inspect_memory`, the GDB `m`
    // packet, `sim.read_memory()` from Python) silently returned zeros during
    // a full-system run. These accessors pick the address space that is
    // actually live for the current mode.

    /// Translate a debug VA through the active vCPU's MMU.
    ///
    /// Walks the page tables directly with `tlb: None` so an inspection never
    /// populates the guest's TLB — a debugger read must not perturb the state
    /// it is reporting on. Returns `addr` unchanged when the MMU is off.
    pub(crate) fn debug_translate_fs(&mut self, addr: u64, access: mmu::MmuAccess) -> Option<u64> {
        let active_fs_vcpu = self.active_fs_vcpu;
        let board = self
            .session
            .aarch64_mut()
            .and_then(session::Aarch64Core::machine_mut)?;
        let vcpu_idx = active_fs_vcpu.min(board.vcpus.len().saturating_sub(1));
        let cfg = mmu::MmuConfig::from_arch(&board.vcpus[vcpu_idx].arch);
        if !cfg.mmu_enabled() {
            return Some(addr);
        }
        mmu::translate_cfg(&cfg, addr, access, board.sys_mem.as_mut(), None).ok()
    }

    /// Read `len` bytes of guest memory for inspection.
    ///
    /// `translate` asks for the address to go through the active vCPU's MMU;
    /// pass `false` when the caller already holds a physical address. Returns
    /// `None` if translation fails, rather than falling back to treating the
    /// VA as a PA — a silent wrong answer is what this replaced.
    ///
    /// Translation is redone every 4 KiB because a range may span pages. 4 KiB
    /// is the smallest architectural granule, so a sub-range of it is always
    /// within one page regardless of the granule actually in use.
    pub fn debug_read_memory(&mut self, addr: u64, len: usize, translate: bool) -> Option<Vec<u8>> {
        if self.active_mode() != ExecMode::System {
            let mut out = Vec::with_capacity(len);
            for offset in 0..len as u64 {
                out.push(self.memory.read(addr + offset, 1, AccessType::Load).ok()? as u8);
            }
            return Some(out);
        }

        let mut out = Vec::with_capacity(len);
        let mut done: u64 = 0;
        while (done as usize) < len {
            let va = addr + done;
            let pa = if translate {
                self.debug_translate_fs(va, mmu::MmuAccess::Read)?
            } else {
                va
            };
            // Bytes left before the next 4 KiB boundary, capped by what remains.
            let in_page = 0x1000 - (va & 0xFFF);
            let chunk = in_page.min(len as u64 - done);
            let board = self
                .session
                .aarch64_mut()
                .and_then(session::Aarch64Core::machine_mut)?;
            for i in 0..chunk {
                let byte = board.sys_mem.read(pa + i, 1, AccessType::Load).ok()?;
                out.push(byte as u8);
            }
            done += chunk;
        }
        Some(out)
    }

    /// Write `data` into guest memory for debug purposes.
    ///
    /// Same address-space and translation rules as [`Self::debug_read_memory`].
    /// Returns `false` if translation failed or a write was rejected; a partial
    /// write may have landed in that case, which is the same contract the GDB
    /// `M` packet already had.
    pub fn debug_write_memory(&mut self, addr: u64, data: &[u8], translate: bool) -> bool {
        if self.active_mode() != ExecMode::System {
            self.memory.load_bytes(addr, data);
            return true;
        }

        let mut done: u64 = 0;
        while (done as usize) < data.len() {
            let va = addr + done;
            let pa = if translate {
                match self.debug_translate_fs(va, mmu::MmuAccess::Write) {
                    Some(pa) => pa,
                    None => return false,
                }
            } else {
                va
            };
            let in_page = 0x1000 - (va & 0xFFF);
            let chunk = in_page.min(data.len() as u64 - done);
            let Some(board) = self
                .session
                .aarch64_mut()
                .and_then(session::Aarch64Core::machine_mut)
            else {
                return false;
            };
            for i in 0..chunk {
                let byte = u64::from(data[(done + i) as usize]);
                if board
                    .sys_mem
                    .write(pa + i, 1, byte, AccessType::Store)
                    .is_err()
                {
                    return false;
                }
            }
            done += chunk;
        }
        true
    }

    /// Attach a syscall handler (required for `ExecMode::Syscall`).
    pub fn set_syscall_handler(&mut self, h: Box<dyn SyscallHandler>) {
        let _ = self.session.set_riscv_syscall_handler(Some(h));
        let _ = self.session.set_riscv_mode(ExecMode::Syscall);
    }

    pub(crate) fn note_unimplemented_instruction(
        &mut self,
        pc: u64,
        raw: u32,
        opcode_name: &'static str,
    ) -> bool {
        let site = UnimplementedInstructionSite {
            pc,
            raw,
            opcode_name,
        };
        if self.unimplemented_instruction_sites.insert(site) {
            log::warn!(
                "unimplemented instruction executed at pc={pc:#x} raw={raw:#010x} kind={opcode_name}; future encounters of this site will be ignored"
            );
            true
        } else {
            false
        }
    }

    pub fn has_unimplemented_instructions(&self) -> bool {
        !self.unimplemented_instruction_sites.is_empty()
    }

    pub fn unimplemented_instruction_count(&self) -> usize {
        self.unimplemented_instruction_sites.len()
    }

    #[allow(dead_code)]
    pub(crate) fn machine_coordination_state(&self) -> crate::machine::MachineCoordinationState {
        self.session.machine_coordination_state()
    }

    #[allow(dead_code)]
    pub(crate) fn machine_policy_feedback(&self) -> crate::machine::MachinePolicyFeedback {
        self.session.machine_policy_feedback()
    }

    pub fn current_cycles(&self) -> Tick {
        self.timing.current_cycles()
    }

    /// The guest's generic counter: the board's system counter in ticks (what
    /// every vCPU reads as `CNTVCT_EL0`) and the frequency the guest is told
    /// it runs at (`CNTFRQ_EL0` of vCPU 0). `None` outside AArch64 FS.
    ///
    /// This, not [`Self::current_cycles`], is the time the guest's kernel
    /// sees (#113).
    pub fn guest_counter(&self) -> Option<GuestCounter> {
        let board = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let frequency_hz = board.vcpus.first()?.arch.cntfrq_el0;
        Some(GuestCounter {
            ticks: board.clock,
            frequency_hz,
        })
    }

    /// Borrow the `CpuStats` slot for the active vCPU. Falls back
    /// to slot 0 if `cpu_stats` hasn't been resized yet (single-vCPU
    /// SE/Functional and the very first FS-mode steps before
    /// `stats_registry()` has run).
    #[inline]
    pub(crate) fn cpu_stats_active(&self) -> &CpuStats {
        let idx = self.active_fs_vcpu;
        self.cpu_stats.get(idx).unwrap_or(&self.cpu_stats[0])
    }

    /// Resize `cpu_stats` to match the active board's vCPU count.
    /// In SE / Functional mode the topology is single-vCPU and the
    /// existing one slot stays. In FS mode this grows the vec to
    /// `machine.vcpus.len()` so each vCPU gets its own
    /// `CpuStats`.
    pub(crate) fn ensure_cpu_stats_sized(&mut self) {
        let target = self
            .session
            .aarch64()
            .and_then(Aarch64Core::machine)
            .map(|m| m.vcpus.len().max(1))
            .unwrap_or(1);
        while self.cpu_stats.len() < target {
            self.cpu_stats.push(CpuStats::new());
        }
        // Shrink only on a down-resize (rare); preserves slot 0
        // (the SE / Functional accumulator).
        if self.cpu_stats.len() > target {
            self.cpu_stats.truncate(target);
        }
    }
}
