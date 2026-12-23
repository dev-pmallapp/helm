use helm_arch::aarch64::mmu::{self, MmuAccess, MmuConfig, TlbStats};
use helm_arch::aarch64_decode;
#[cfg(feature = "jit-stencil")]
use helm_arch::{riscv_decode, riscv_expand_c};
use helm_core::{AccessType, MemInterface};
use helm_jit::block::{
    EXIT_BUDGET, EXIT_EL_CHANGE, EXIT_EXCEPTION, EXIT_EXIT, EXIT_PSCI, EXIT_SYSCALL, EXIT_WFI,
};
use helm_jit::runtime::{
    dispatch_trace, ensure_aarch64_jit_runtime_state, execute_cache_hit, handoff_to_interpreter,
    plan_aarch64_trace_recording, prepare_aarch64_jit_dispatch_context, probe_block_cache,
    record_aarch64_trace_candidate, resolve_aarch64_compile_miss, resolve_rejected_start,
    Aarch64JitBackendMode, Aarch64JitBackendPolicy, Aarch64JitMemoryMode, BlockCacheProbe,
    CompileMissResolution, JitRuntimeHost, TraceDispatch, TraceRecordPlan,
};
use helm_jit::{block::EXIT_END_OF_BLOCK, regs};
use helm_probe::probe;
use helm_timing::TimingModel;

use crate::{session::Aarch64Core, ExecMode, FlatMem, HelmEngine, HelmSim, Isa, StopReason};
use helm_core::HartException;

#[cfg(test)]
thread_local! {
    /// How many times an FS dispatch rebuilt its register image and helper
    /// context from architectural state on this thread. Lets a test tell a
    /// dispatch loop that re-derives everything per block from one that
    /// carries it across plain block exits (#10).
    pub(crate) static FS_JIT_CONTEXT_REBUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times FS wrote the flat register image back into
    /// architectural state on this thread (#10).
    pub(crate) static FS_JIT_COMMITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times an FS dispatch translated its fetch address through the
    /// MMU (as opposed to reusing a translation it already had) on this thread
    /// (#116).
    pub(crate) static FS_JIT_FETCH_TRANSLATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl<T: TimingModel> JitRuntimeHost for HelmEngine<T> {
    type StopReason = StopReason;

    fn jit_stats(&self) -> &helm_stats::JitPerfStats {
        &self.jit_stats
    }

    fn insns_retired(&self) -> u64 {
        self.insns_retired
    }

    fn run_interpreter_batch(&mut self, max_insns: u64) -> Self::StopReason {
        // In FS the interpreter would otherwise start with the next vCPU,
        // not the one whose registers the JIT just committed.
        self.pin_active_fs_vcpu();
        self.run(max_insns)
    }

    fn is_resumable_stop(stop: &Self::StopReason) -> bool {
        matches!(stop, StopReason::Quantum)
    }

    fn prepare_interpreter_fallback(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
        // A fallback is always taken at the top of an FS dispatch, before any
        // block of it ran: the state is committed (#111) unless the blocks
        // before it deferred their write-back (#10), which happens now.
        if self.active_mode() == ExecMode::System {
            debug_assert_eq!(retired_insns, 0, "FS falls back with nothing retired");
            self.commit_deferred_aarch64_jit_state(flat_regs);
            debug_assert!(
                <&[u64; regs::REG_COUNT]>::try_from(&*flat_regs).is_ok_and(|flat| self
                    .aarch64_state_for_current_context()
                    .is_some_and(|a64| regs::arch_slots_match(a64, flat))),
                "FS JIT: falling back with an uncommitted flat image"
            );
            return;
        }
        self.commit_aarch64_jit_state(flat_regs, retired_insns);
    }

    fn restore_jit_state_after_interpreter(
        &mut self,
        flat_regs: &mut [u64],
    ) -> Result<(), Self::StopReason> {
        if self.active_mode() == ExecMode::System {
            // Bring the image back in step in place, keeping the helper slots:
            // the dispatcher may carry this dispatch context on (#111).
            let flat = <&mut [u64; regs::REG_COUNT]>::try_from(flat_regs)
                .map_err(|_| StopReason::Unsupported)?;
            let a64 = self
                .aarch64_state_for_current_context()
                .ok_or(StopReason::Unsupported)?;
            regs::arch_to_flat_into(a64, flat);
            regs::reset_dispatch_scratch(flat);
            return Ok(());
        }
        let restored = self
            .rebuild_aarch64_jit_flat_state()
            .ok_or(StopReason::Unsupported)?;
        flat_regs.copy_from_slice(&restored);

        Ok(())
    }

    fn record_interpreter_fallback(&mut self, consumed: u64, reason: Option<&'static str>) {
        self.emit_jit_fallback_event(consumed, reason);
    }
}

/// Whether a refused FS block start is one of the system-register
/// instructions the dispatcher interprets alone and may carry its context
/// past (#111): `MRS`, `MSR` (register and immediate forms) and `SYS`
/// (`TLBI`, `DC`, `IC`, `AT`). `ERET`, `WFI` and the rest always take the
/// full path. `opcode` is the refused instruction's `Opcode` as recorded by
/// the block cache.
fn is_lone_fs_sysreg(opcode: Option<&str>) -> bool {
    matches!(opcode, Some("Mrs" | "Msr" | "MsrImm" | "Sys"))
}

/// See [`HelmEngine::lone_fs_sysreg_snapshot`].
struct LoneSysregSnapshot {
    pc: u64,
    vcpu: usize,
    scr_el3: u64,
    events_drained: u64,
}

impl<T: TimingModel> HelmEngine<T> {
    fn current_jit_pc(&self) -> u64 {
        self.aarch64_state_for_current_context()
            .map_or_else(|| self.session.riscv().map_or(0, |r| r.pc), |s| s.pc)
    }

    fn emit_jit_fallback_event(&mut self, consumed: u64, reason: Option<&'static str>) {
        let pc = self.current_jit_pc();

        #[cfg(feature = "jit")]
        if self.jit_probes.any_active() && self.jit_debug.is_window_active() {
            probe!(
                self.jit_probes.fallback,
                helm_probe::JitFallbackEvent {
                    pc,
                    insns: consumed,
                    reason,
                }
            );
        }

        if self.plugins.has_jit_fallback_callbacks() {
            self.plugins.fire_jit_fallback(pc, reason);
        }

        if let Some(reason) = reason {
            // `reason` is `&'static str` from `data::reject` constants.
            self.jit_stats.reject_reasons.bump_static(reason);
        }
    }

    fn emit_jit_cache_event(&mut self, pc: u64, op: helm_probe::JitCacheOp, exec_count: u32) {
        #[cfg(feature = "jit")]
        if self.jit_probes.any_active() && self.jit_debug.is_window_active() {
            probe!(
                self.jit_probes.cache,
                helm_probe::JitCacheEvent { pc, op, exec_count }
            );
        }
    }

    fn emit_jit_guard_exit_event(
        &mut self,
        trace_pc: u64,
        guard_id: u32,
        resume_pc: u64,
        miss_count: u32,
        retiring: bool,
    ) {
        #[cfg(feature = "jit")]
        if self.jit_probes.any_active() && self.jit_debug.is_window_active() {
            probe!(
                self.jit_probes.guard_exit,
                helm_probe::JitGuardExitEvent {
                    trace_pc,
                    guard_id,
                    resume_pc,
                    miss_count,
                    retiring,
                }
            );
        }
    }

    fn emit_mmu_translate_event(
        &mut self,
        va: u64,
        access: MmuAccess,
        before: TlbStats,
        after: TlbStats,
    ) {
        if !self.probes.mmu.has_listeners() {
            return;
        }
        let tlb_hit = after.hits > before.hits;
        let tlb_miss = after.misses > before.misses;
        let stage1_walk = after.stage1_walks > before.stage1_walks;
        let stage2_walk = after.stage2_walks > before.stage2_walks;
        if !tlb_hit && !tlb_miss && !stage1_walk && !stage2_walk {
            return;
        }
        probe!(
            self.probes.mmu,
            helm_probe::MmuTranslateEvent {
                va,
                access: match access {
                    MmuAccess::Read => helm_probe::MmuAccessKind::Read,
                    MmuAccess::Write => helm_probe::MmuAccessKind::Write,
                    MmuAccess::Execute => helm_probe::MmuAccessKind::Execute,
                },
                tlb_hit,
                tlb_miss,
                stage1_walk,
                stage2_walk,
            }
        );
    }

    pub(crate) fn effective_jit_runtime_config(&self) -> helm_jit::runtime::JitRuntimeConfig {
        let mut config = self.jit_runtime_config;
        if self.active_mode() == ExecMode::System {
            config.trace_dispatch_enabled = false;
            // Every interpreted instruction of a compiled FS guest must be
            // followed by a scheduling decision, interrupt check and timer
            // check, and those happen at dispatch.
            config.interp_fallback_batch_insns = 1;
        }
        config
    }

    fn jit_block_context_from_flat(
        flat_regs: &[u64; regs::REG_COUNT],
    ) -> helm_probe::JitBlockContext {
        let mut x = [0u64; 31];
        x.copy_from_slice(&flat_regs[regs::REG_X0..regs::REG_X0 + 31]);
        helm_probe::JitBlockContext {
            x,
            sp: flat_regs[regs::REG_SP],
            pc: flat_regs[regs::REG_PC],
            nzcv: flat_regs[regs::REG_NZCV] as u32,
            current_el: flat_regs[regs::REG_CURRENT_EL] as u8,
        }
    }

    fn is_aarch64_jit_block_terminator(insn: &helm_arch::Aarch64Insn) -> bool {
        matches!(
            insn.opcode,
            helm_arch::aarch64::insn::Opcode::B
                | helm_arch::aarch64::insn::Opcode::Bl
                | helm_arch::aarch64::insn::Opcode::Br
                | helm_arch::aarch64::insn::Opcode::Blr
                | helm_arch::aarch64::insn::Opcode::Ret
                | helm_arch::aarch64::insn::Opcode::Svc
                | helm_arch::aarch64::insn::Opcode::Hvc
                | helm_arch::aarch64::insn::Opcode::Smc
                | helm_arch::aarch64::insn::Opcode::Eret
                | helm_arch::aarch64::insn::Opcode::RetAut
                | helm_arch::aarch64::insn::Opcode::BrAut
                | helm_arch::aarch64::insn::Opcode::BlrAut
                | helm_arch::aarch64::insn::Opcode::BrAutZ
                | helm_arch::aarch64::insn::Opcode::BlrAutZ
                | helm_arch::aarch64::insn::Opcode::EretAut
        )
    }

    /// In FS mode, ISB/DSB/MSR-to-control-regs must terminate blocks so the
    /// dispatch loop refreshes the MmuConfig snapshot. Without this, stores
    /// after an MMU-enabling MSR+ISB sequence use a stale MmuConfig and the
    /// VA->PA translation produces wrong results.
    fn is_aarch64_jit_fs_block_terminator(insn: &helm_arch::Aarch64Insn) -> bool {
        Self::is_aarch64_jit_block_terminator(insn)
            || matches!(
                insn.opcode,
                helm_arch::aarch64::insn::Opcode::Isb | helm_arch::aarch64::insn::Opcode::Dsb
            )
    }

    /// Fill the helper slots of `flat_regs` and return the memory context
    /// pointer compiled code passes to its load/store helpers.
    ///
    /// In FS mode the context is `*fs_mem`, which the caller keeps in a local
    /// that outlives every block run with the returned pointer.
    ///
    /// `resumed`: an FS dispatch that carries on from a plain block exit of
    /// the same vCPU (see `run_jit`). Its `*fs_mem` and the helper slots of
    /// `flat_regs` are still exact: the board, the vCPU and its inline TLB
    /// cannot have moved, and its MMU configuration cannot have changed,
    /// since only engine bookkeeping ran. What compiled code itself can
    /// change -- the TLB generation (a store to a page table) and the
    /// exclusive monitor (a store) -- is checked as on every dispatch.
    fn build_aarch64_jit_dispatch_context(
        &mut self,
        flat_regs: &mut [u64; regs::REG_COUNT],
        fs_mem: &mut Option<crate::fs::JitFsMem>,
        resumed: bool,
    ) -> Option<*mut u8> {
        if let (true, Some(ctx)) = (resumed, fs_mem.as_mut()) {
            let board = self
                .session
                .aarch64_mut()
                .and_then(Aarch64Core::machine_mut)?;
            debug_assert!(std::ptr::eq(board as *const _, ctx.board));
            let vcpu = &mut board.vcpus[ctx.vcpu_idx];
            debug_assert!(
                MmuConfig::from_arch(&vcpu.arch) == ctx.mmu_cfg,
                "FS JIT: the MMU configuration changed between blocks without a rebuild"
            );
            debug_assert_eq!(
                flat_regs[regs::REG_JIT_ARCH_STATE],
                &vcpu.arch as *const _ as u64
            );
            let tlb_generation = vcpu.fs.tlb.generation();
            let exclusive_active = vcpu.arch.exclusive_addr.is_some();
            let current = vcpu.fs.jit_tlb_key.is_some_and(|k| {
                k.tlb_generation == tlb_generation && k.exclusive_active == exclusive_active
            });
            if !current {
                vcpu.fs.jit_tlb.clear();
                vcpu.fs.jit_fetch.clear();
                vcpu.fs.jit_tlb_key = Some(crate::fs::JitTlbKey {
                    mmu: ctx.mmu_cfg,
                    tlb_generation,
                    exclusive_active,
                });
            } else {
                #[cfg(feature = "jit-tlb-verify")]
                {
                    crate::fs::audit_jit_tlb(&ctx.mmu_cfg, &vcpu.fs.jit_tlb, &mut board.sys_mem);
                    crate::fs::audit_jit_fetch(
                        &ctx.mmu_cfg,
                        &vcpu.fs.jit_fetch,
                        &mut board.sys_mem,
                    );
                }
            }
            return Some(ctx as *mut crate::fs::JitFsMem as *mut u8);
        }
        if self.active_mode() == ExecMode::System {
            let a64_ref = self.aarch64_state_for_current_context()?;
            let mmu_cfg = helm_arch::aarch64::mmu::MmuConfig::from_arch(a64_ref);
            // Store arch state pointer for MRS/MSR helper access.
            flat_regs[regs::REG_JIT_ARCH_STATE] =
                a64_ref as *const _ as *mut helm_arch::aarch64::Aarch64ArchState as u64;
            let exclusive_active = a64_ref.exclusive_addr.is_some();
            let active_fs_vcpu = self.active_fs_vcpu;
            let probes = &self.probes as *const helm_probe::CpuProbes;
            // An MMU probe must see every translation, which inline accesses
            // would skip.
            let mmu_probed = self.probes.mmu.has_listeners();
            let board = self
                .session
                .aarch64_mut()
                .and_then(Aarch64Core::machine_mut)?;
            let vcpu_idx = active_fs_vcpu.min(board.vcpus.len().saturating_sub(1));
            // The inline TLB is valid for as long as nothing it was derived
            // from changed; see `JitTlbKey` for what that covers.
            #[cfg(feature = "jit-tlb-verify")]
            let sys_mem = &mut board.sys_mem;
            let fs = &mut board.vcpus[vcpu_idx].fs;
            let key = crate::fs::JitTlbKey {
                mmu: mmu_cfg,
                tlb_generation: fs.tlb.generation(),
                exclusive_active,
            };
            if fs.jit_tlb_key != Some(key) {
                fs.jit_tlb.clear();
                fs.jit_fetch.clear();
                fs.jit_tlb_key = Some(key);
            } else {
                // The entries claim to be current: check that they are.
                #[cfg(feature = "jit-tlb-verify")]
                {
                    crate::fs::audit_jit_tlb(&mmu_cfg, &fs.jit_tlb, sys_mem);
                    crate::fs::audit_jit_fetch(&mmu_cfg, &fs.jit_fetch, sys_mem);
                }
            }
            let fs_tlb = (!mmu_probed).then_some(fs.jit_tlb.entries.as_mut_ptr());
            let ctx = fs_mem.insert(crate::fs::JitFsMem {
                board: board as *mut _,
                vcpu_idx,
                mmu_cfg,
                probes,
            });
            Some(prepare_aarch64_jit_dispatch_context(
                flat_regs,
                Aarch64JitMemoryMode::Host {
                    mem_ptr: ctx as *mut crate::fs::JitFsMem as *mut u8,
                    read_fn: crate::fs::jit_fs_mem_read,
                    write_fn: crate::fs::jit_fs_mem_write,
                    fs_tlb,
                },
            ))
        } else {
            // Store arch state pointer for MRS/MSR helper access (SE mode too).
            if let Some(a64_ref) = self.aarch64_state_for_current_context() {
                flat_regs[regs::REG_JIT_ARCH_STATE] =
                    a64_ref as *const _ as *mut helm_arch::aarch64::Aarch64ArchState as u64;
            }
            let se_tlb = self
                .jit_se_tlb
                .get_or_insert_with(|| Box::new(helm_jit::helpers::JitSeTlb::new()));
            Some(prepare_aarch64_jit_dispatch_context(
                flat_regs,
                Aarch64JitMemoryMode::Se {
                    mem_ptr: &mut self.memory as *mut FlatMem as *mut u8,
                    se_tlb: se_tlb.as_mut(),
                },
            ))
        }
    }

    fn commit_aarch64_jit_state(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
        #[cfg(test)]
        if self.active_mode() == ExecMode::System {
            FS_JIT_COMMITS.with(|n| n.set(n.get() + 1));
        }
        let flat_regs = <&mut [u64; regs::REG_COUNT]>::try_from(flat_regs)
            .expect("aarch64 flat register image");
        let a64_mut = self
            .aarch64_state_mut_for_current_context()
            .expect("aarch64 state");
        regs::flat_to_arch(flat_regs, a64_mut);
        self.insns_retired += retired_insns;
        self.jit_fs_flat_dirty = false;
    }

    /// FS, after a plain block exit: count the block's instructions but leave
    /// its registers in the flat image, which stays the authoritative copy
    /// until something outside compiled code needs them (#10). Every such
    /// reader writes the image back first; see `jit_fs_flat_dirty`.
    fn defer_aarch64_jit_commit(&mut self, retired_insns: u64) {
        self.insns_retired += retired_insns;
        self.jit_fs_flat_dirty = true;
    }

    /// Write the flat image back if [`Self::defer_aarch64_jit_commit`] left
    /// it the only up-to-date copy of the active vCPU's registers.
    fn commit_deferred_aarch64_jit_state(&mut self, flat_regs: &mut [u64]) {
        if self.jit_fs_flat_dirty {
            self.commit_aarch64_jit_state(flat_regs, 0);
        }
    }

    /// Commit only GPRs and NZCV from the flat array to arch state after an
    /// EL-transition exit. The exception helper already updated PC, CurrentEL,
    /// DAIF, SPSel, SPSR, and ELR directly in arch state, so we must not
    /// overwrite those fields.
    fn commit_aarch64_jit_gprs_after_el_change(
        &mut self,
        flat_regs: &mut [u64],
        retired_insns: u64,
    ) {
        let flat_regs = <&mut [u64; regs::REG_COUNT]>::try_from(flat_regs)
            .expect("aarch64 flat register image");
        let a64_mut = self
            .aarch64_state_mut_for_current_context()
            .expect("aarch64 state");
        // Write back GPRs (X0-X30).
        for i in 0..31 {
            a64_mut.x[i] = flat_regs[regs::REG_X0 + i];
        }
        // Write back NZCV (not modified by exception helpers).
        a64_mut.nzcv = flat_regs[regs::REG_NZCV] as u32;
        // Write back SIMD registers (V0-V31).
        for i in 0..32 {
            a64_mut.v[i] = flat_regs[regs::REG_V_BASE + i * 2] as u128
                | ((flat_regs[regs::REG_V_BASE + i * 2 + 1] as u128) << 64);
        }
        // Write back SP using the PRE-exception banking. The helper changed
        // current_el/spsel, but the SP in flat_regs corresponds to the
        // banked SP at the time the block was entered (before the exception).
        // The exception entry code does not modify SP itself; it only switches
        // the bank via current_el/spsel. We need to write the flat SP back
        // to the bank that was active BEFORE the exception.
        //
        // However, we don't know the pre-exception EL here. The simplest
        // correct approach: the flat_to_arch function uses current_el/spsel
        // to decide which SP bank to write. Since the helper has already
        // changed current_el, flat_to_arch would write to the wrong bank.
        //
        // Instead, we write SP to the bank indicated by the flat DAIF/CurrentEL
        // slots (which are stale, reflecting the pre-exception state).
        let pre_exc_el = flat_regs[regs::REG_CURRENT_EL] as u8;
        let pre_exc_spsel = flat_regs[regs::REG_SPSEL] != 0;
        if pre_exc_el >= 1 && pre_exc_spsel {
            match pre_exc_el {
                1 => a64_mut.sp_el1 = flat_regs[regs::REG_SP],
                2 => a64_mut.sp_el2 = flat_regs[regs::REG_SP],
                3 => a64_mut.sp_el3 = flat_regs[regs::REG_SP],
                _ => a64_mut.sp = flat_regs[regs::REG_SP],
            }
        } else {
            a64_mut.sp = flat_regs[regs::REG_SP];
        }
        // Re-zero XZR sentinel.
        flat_regs[regs::REG_XZR] = 0;
        self.insns_retired += retired_insns;
        // Everything the flat image holds that the helper did not set is
        // written back above, deferred blocks before this one included.
        self.jit_fs_flat_dirty = false;
    }

    /// Perform FS-mode bookkeeping after a JIT block that retired
    /// `block_retired` instructions on the active vCPU: advance its tick
    /// counter, run the timer check, and advance the timing model and the
    /// event queue (which hosts UART receive polling). The architectural state
    /// must already be committed. Interrupt polling and delivery are done by
    /// the dispatcher, which picks the vCPU before every block.
    ///
    /// Returns whether an event callback or handler ran; see
    /// [`Self::drain_ready_events`].
    ///
    /// Events get the whole engine, so a flat image whose write-back was
    /// deferred (#10) is written back before any runs.
    fn jit_fs_bookkeeping(&mut self, block_retired: u64, flat_regs: &mut [u64]) -> bool {
        let active_fs_vcpu = self.active_fs_vcpu;
        if let Some(board) = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
        {
            let vcpu_idx = active_fs_vcpu.min(board.vcpus.len().saturating_sub(1));
            let vcpu = &board.vcpus[vcpu_idx];
            let a64 = &vcpu.arch;

            // Advance the board's counter by the retired instructions, scaled
            // only while no vCPU has a live timer (#84).
            let tick_scale = {
                let phys_live = (a64.cntp_ctl_el0 & 1 != 0) && (a64.cntp_ctl_el0 & 2 == 0);
                let virt_live = (a64.cntv_ctl_el0 & 1 != 0) && (a64.cntv_ctl_el0 & 2 == 0);
                let hyp_live = (a64.cnthp_ctl_el2 & 1 != 0) && (a64.cnthp_ctl_el2 & 2 == 0);
                if phys_live || virt_live || hyp_live {
                    1u64
                } else {
                    vcpu.fs.tick_scale
                }
            };
            Self::advance_shared_clock(
                board,
                vcpu_idx,
                block_retired,
                block_retired.saturating_mul(tick_scale),
            );

            // Timer check: inject the timers of every vCPU periodically.
            self.timer_countdown = self
                .timer_countdown
                .saturating_sub(block_retired.min(u64::from(u32::MAX)) as u32);
            if self.timer_countdown == 0 {
                self.timer_countdown = Self::inject_all_timers(board);
            }
        }

        // The interpreter charges the timing model per instruction and lets
        // due events run after each one; compiled code does both per block.
        self.timing.on_insns(block_retired);
        if self.jit_fs_flat_dirty && self.ready_events_due() {
            self.commit_aarch64_jit_state(flat_regs, 0);
        }
        self.drain_ready_events()
    }

    /// Pick the vCPU the next FS dispatch runs and make it the active one,
    /// exactly as the interpreter's step does. `Ok(None)`: every vCPU is idle.
    ///
    /// `resume` is the vCPU whose last block ended in a plain exit with
    /// nothing but engine bookkeeping run since (see `run_jit`). If it is
    /// picked again, only its view of the counter needs refreshing: it is
    /// already active, the GIC already points at it, its security state
    /// cannot have changed (that needs an EL change or an `MSR SCR_EL3`,
    /// neither of which ends a block plainly) and it is not in WFI.
    ///
    /// If the active vCPU's registers are still only in `flat_regs` (#10) and
    /// it is not picked again -- another vCPU runs, or none does -- they are
    /// written back into it before anything else happens.
    fn pick_and_activate_fs_vcpu(
        &mut self,
        resume: Option<usize>,
        flat_regs: &mut [u64; regs::REG_COUNT],
    ) -> Result<Option<usize>, StopReason> {
        let HelmEngine {
            ref mut session,
            ref mut active_fs_vcpu,
            ref mut jit_fs_flat_dirty,
            ..
        } = *self;
        let machine = session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .ok_or(StopReason::Unsupported)?;
        let picked = Self::pick_next_fs_vcpu(machine);
        if *jit_fs_flat_dirty && picked != resume {
            debug_assert_eq!(resume, Some(*active_fs_vcpu));
            regs::flat_to_arch(flat_regs, &mut machine.vcpus[*active_fs_vcpu].arch);
            *jit_fs_flat_dirty = false;
            #[cfg(test)]
            FS_JIT_COMMITS.with(|n| n.set(n.get() + 1));
        }
        Ok(picked.inspect(|&idx| {
            if resume == Some(idx) {
                debug_assert_eq!(*active_fs_vcpu, idx);
                machine.refresh_view(idx);
            } else {
                Self::activate_fs_vcpu(machine, active_fs_vcpu, idx);
            }
        }))
    }

    /// Make the interpreter's next FS step run the active vCPU rather than
    /// the one after it. A no-op outside FS.
    fn pin_active_fs_vcpu(&mut self) {
        if self.active_mode() != ExecMode::System {
            return;
        }
        let active_fs_vcpu = self.active_fs_vcpu;
        if let Some(board) = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
        {
            board.next_vcpu = active_fs_vcpu;
        }
    }

    /// Whether the active vCPU has an unmasked IRQ pending, which only the
    /// interpreter's step knows how to take.
    fn active_fs_vcpu_takes_irq(&self) -> bool {
        self.session
            .aarch64()
            .and_then(Aarch64Core::machine)
            .and_then(|board| {
                let vcpu = board
                    .vcpus
                    .get(self.active_fs_vcpu.min(board.vcpus.len().saturating_sub(1)))?;
                Some(
                    (vcpu.fs.irq_pending
                        && !helm_arch::aarch64::exception::physical_irq_masked(&vcpu.arch))
                        || helm_arch::aarch64::vgic::virtual_irq_taken(&vcpu.arch),
                )
            })
            .unwrap_or(false)
    }

    /// What [`Self::lone_fs_sysreg_left_context_intact`] compares against:
    /// the state, taken just before a lone system-register instruction is
    /// interpreted, that the dispatch context and vCPU activation depend on.
    fn lone_fs_sysreg_snapshot(&self, pc: u64) -> LoneSysregSnapshot {
        let scr_el3 = self
            .aarch64_state_for_current_context()
            .map_or(0, |a64| a64.scr_el3);
        LoneSysregSnapshot {
            pc,
            vcpu: self.active_fs_vcpu,
            scr_el3,
            events_drained: self.events_drained,
        }
    }

    /// Whether the interpreted system-register instruction behind `before`
    /// left the dispatch context of `fs_mem` exact, so the next dispatch may
    /// carry it on as after a plain block exit (#111).
    ///
    /// It did if the instruction retired normally on the same vCPU and
    /// nothing else ran: PC moved on by four (no exception was taken, no
    /// interrupt delivered instead), the vCPU is still the active one and not
    /// in WFI, no engine event ran, the MMU configuration (EL included) is the
    /// one the context was built for, and `SCR_EL3`, which decides the vCPU's
    /// security state at activation, is unchanged. What else such an
    /// instruction can change is either in the flat image, which the
    /// fallback brought back in step (`arch_to_flat_into`), or checked on
    /// every dispatch anyway: the TLB generation (a `TLBI`) and the exclusive
    /// monitor. A `MSR` to a timer or GIC register is handled by the
    /// interpreter step itself, and the next dispatch still samples the IRQ
    /// line before running anything.
    fn lone_fs_sysreg_left_context_intact(
        &self,
        before: &LoneSysregSnapshot,
        fs_mem: Option<&crate::fs::JitFsMem>,
    ) -> bool {
        let Some(ctx) = fs_mem else {
            return false;
        };
        if self.active_fs_vcpu != before.vcpu
            || ctx.vcpu_idx != before.vcpu
            || self.events_drained != before.events_drained
        {
            return false;
        }
        let Some(board) = self.session.aarch64().and_then(Aarch64Core::machine) else {
            return false;
        };
        let Some(vcpu) = board.vcpus.get(before.vcpu) else {
            return false;
        };
        let a64 = &vcpu.arch;
        !vcpu.fs.wfi_idle
            && a64.pc == before.pc.wrapping_add(4)
            && a64.scr_el3 == before.scr_el3
            && MmuConfig::from_arch(a64) == ctx.mmu_cfg
    }

    /// Run exactly one FS instruction in the interpreter. The architectural
    /// state is already committed, so nothing is written back and the flat
    /// registers need no rebuilding: the next dispatch picks a vCPU and does
    /// that. `pin`: run the active vCPU instead of the scheduler's choice.
    /// The instruction is charged at least one against the budget.
    fn interpret_one_fs_step(
        &mut self,
        pin: bool,
        budget_remaining: &mut u64,
        reason: &'static str,
    ) -> Result<(), StopReason> {
        debug_assert!(
            !self.jit_fs_flat_dirty,
            "FS JIT: interpreting over a flat image that was not written back"
        );
        if pin {
            self.pin_active_fs_vcpu();
        }
        let before = self.insns_retired;
        let stop = self.run(1);
        let consumed = self.insns_retired.saturating_sub(before).max(1);
        *budget_remaining = budget_remaining.saturating_sub(consumed);
        self.emit_jit_fallback_event(consumed, Some(reason));
        if stop != StopReason::Quantum {
            return Err(stop);
        }
        Ok(())
    }

    #[cfg(feature = "jit-stencil")]
    fn commit_rv64_jit_state(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
        let flat_regs = <&mut [u64; regs::REG_COUNT_RV64]>::try_from(flat_regs)
            .expect("rv64 flat register image");
        let rv_mut = self.session.riscv_mut().expect("riscv state");
        regs::flat_to_arch_rv64(flat_regs, &mut rv_mut.iregs, &mut rv_mut.pc);
        self.insns_retired += retired_insns;
    }

    #[cfg(feature = "jit-stencil")]
    fn handoff_rv64_jit_to_interpreter(
        &mut self,
        flat_regs: &mut [u64],
        retired: &mut u64,
        budget_remaining: u64,
        reason: Option<&'static str>,
    ) -> StopReason {
        let before = self.insns_retired;
        self.commit_rv64_jit_state(flat_regs, *retired);
        *retired = 0;
        let stop = self.run(budget_remaining);
        let consumed = self.insns_retired.saturating_sub(before);
        self.emit_jit_fallback_event(consumed, reason);
        stop
    }

    /// Act on a pending `IC` of an SE-mode guest: drop the blocks compiled
    /// from the page it named (or all of them) and the traces built on them.
    fn apply_se_icache_flush(&mut self) {
        use helm_arch::aarch64::IcacheFlush;
        let Some(flush) = self
            .aarch64_state_mut_for_current_context()
            .and_then(|a64| a64.icache_flush.take())
        else {
            return;
        };
        let Some(cache) = self.jit_cache.as_mut() else {
            return;
        };
        let dropped = match flush {
            IcacheFlush::Va(va) => cache.invalidate_range(va & !0xFFF, 0x1000),
            IcacheFlush::All => {
                cache.flush();
                1
            }
        };
        if dropped > 0 {
            self.invalidate_jit_traces(helm_jit::trace::exit::TraceInvalidationEvent::CodePatch);
        }
    }

    fn rebuild_aarch64_jit_flat_state(&mut self) -> Option<[u64; regs::REG_COUNT]> {
        debug_assert!(
            !self.jit_fs_flat_dirty,
            "FS JIT: rebuilding the flat image would drop registers not written back"
        );
        let a64 = self.aarch64_state_for_current_context()?;
        Some(regs::arch_to_flat(a64))
    }

    /// Deliver a memory fault raised inside a compiled block.
    ///
    /// A block that exits with `EXIT_EXCEPTION` has committed nothing of the
    /// faulting access -- no destination register, no index writeback -- and
    /// left `PC` on the faulting instruction itself. Rather than re-derive
    /// FAR_EL1 / ESR_EL1 here, step exactly that one instruction through the
    /// interpreter: it takes the same fault and routes it through the abort
    /// path in `fs.rs`, so the guest enters the same vector with the same
    /// syndrome it would have under `--no-jit`.
    ///
    /// Before this existed the JIT swallowed the fault and ran on with a
    /// stale register or an unwritten store, which no kernel that pages on
    /// demand can survive (issue #698).
    fn deliver_aarch64_jit_mem_fault(
        &mut self,
        flat_regs: &mut [u64; regs::REG_COUNT],
        retired: &mut u64,
        budget_remaining: &mut u64,
    ) -> Result<(), StopReason> {
        self.interpret_one_aarch64_jit_insn(flat_regs, retired, budget_remaining, "mem-fault")
    }

    /// Commit, run exactly one instruction in the interpreter, and rebuild the
    /// flat registers from whatever it left behind (an exception entry
    /// included). The instruction is charged at least one against the budget,
    /// so the dispatch loop cannot spin on the same PC.
    fn interpret_one_aarch64_jit_insn(
        &mut self,
        flat_regs: &mut [u64; regs::REG_COUNT],
        retired: &mut u64,
        budget_remaining: &mut u64,
        reason: &'static str,
    ) -> Result<(), StopReason> {
        if self.active_mode() == ExecMode::System {
            debug_assert_eq!(*retired, 0);
            self.commit_deferred_aarch64_jit_state(flat_regs);
            return self.interpret_one_fs_step(true, budget_remaining, reason);
        }
        self.commit_aarch64_jit_state(flat_regs, *retired);
        *retired = 0;

        let before = self.insns_retired;
        let stop = self.run(1);
        // The instruction is charged even if the interpreter reported it as an
        // exception rather than a retirement; without a floor of one the
        // dispatch loop could spin on the same PC forever.
        let consumed = self.insns_retired.saturating_sub(before).max(1);
        *budget_remaining = budget_remaining.saturating_sub(consumed);
        self.emit_jit_fallback_event(consumed, Some(reason));

        if stop != StopReason::Quantum {
            return Err(stop);
        }

        *flat_regs = self
            .rebuild_aarch64_jit_flat_state()
            .ok_or(StopReason::Unsupported)?;
        Ok(())
    }

    /// The physical page the active vCPU's fetch cache maps `va` to, if it
    /// holds `va`'s page: a guess for prefetching, not a translation (#126).
    /// Before `build_aarch64_jit_dispatch_context` the cache may still be
    /// keyed for an earlier translation regime; a stale answer only makes the
    /// guess wrong.
    #[inline]
    fn peek_aarch64_jit_fetch_page(&self, va: u64) -> Option<u64> {
        let board = self.session.aarch64()?.machine()?;
        let vcpu = board.vcpus.get(self.active_fs_vcpu)?;
        vcpu.fs.jit_fetch.lookup(va).map(|pa| pa >> 12)
    }

    /// Translate `va` for instruction fetch through the active vCPU's TLB, as
    /// the interpreter's fetch does. Identity while the MMU is off; `None` when
    /// the translation faults.
    /// The physical address a dispatch at `va` fetches from, for its block key.
    /// Answered from the vCPU's [`crate::fs::JitFetchCache`] when it holds the
    /// page; that is sound only here, after `build_aarch64_jit_dispatch_context`
    /// has brought the cache's key up to date for this dispatch.
    fn translate_aarch64_jit_dispatch_fetch(&mut self, va: u64) -> Option<u64> {
        self.translate_aarch64_jit_fetch_with(va, true)
    }

    fn translate_aarch64_jit_fetch(&mut self, va: u64) -> Option<u64> {
        self.translate_aarch64_jit_fetch_with(va, false)
    }

    /// Translate an instruction fetch at `va`. With `cached`, consult and fill
    /// the vCPU's fetch cache, except while an MMU probe is listening: it must
    /// see every translation.
    #[inline]
    fn translate_aarch64_jit_fetch_with(&mut self, va: u64, cached: bool) -> Option<u64> {
        let active_fs_vcpu = self.active_fs_vcpu;
        let mmu_probed = self.probes.mmu.has_listeners();
        let cached = cached && !mmu_probed;
        let (pa, mmu_stats) = {
            let board = self
                .session
                .aarch64_mut()
                .and_then(Aarch64Core::machine_mut)?;
            let vcpu_idx = active_fs_vcpu.min(board.vcpus.len().saturating_sub(1));
            let vcpu = &mut board.vcpus[vcpu_idx];
            if cached {
                if let Some(pa) = vcpu.fs.jit_fetch.lookup(va) {
                    return Some(pa);
                }
            }
            let mmu_cfg = MmuConfig::from_arch(&vcpu.arch);
            if mmu_cfg.mmu_enabled() {
                let before = mmu_probed.then(|| vcpu.fs.tlb.stats());
                #[cfg(test)]
                FS_JIT_FETCH_TRANSLATIONS.with(|n| n.set(n.get() + 1));
                let result = mmu::translate_cfg(
                    &mmu_cfg,
                    va,
                    MmuAccess::Execute,
                    board.sys_mem.as_mut(),
                    Some(&mut vcpu.fs.tlb),
                )
                .ok();
                let after = before.map(|_| vcpu.fs.tlb.stats());
                let pa = result?;
                if cached {
                    vcpu.fs.jit_fetch.insert(va, pa);
                }
                (pa, before.zip(after))
            } else {
                (va, None)
            }
        };
        if let Some((before, after)) = mmu_stats {
            self.emit_mmu_translate_event(va, MmuAccess::Execute, before, after);
        }
        Some(pa)
    }

    fn fetch_aarch64_jit_word(&mut self, pc: u64) -> Option<u32> {
        if self.active_mode() != ExecMode::System {
            return self.memory.fetch32(pc).ok();
        }

        let pa = self.translate_aarch64_jit_fetch(pc)?;
        let board = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)?;
        board
            .sys_mem
            .read(pa, 4, AccessType::Load)
            .ok()
            .map(|word| word as u32)
    }

    fn decode_aarch64_jit_block(&mut self, pc: u64) -> Vec<helm_arch::Aarch64Insn> {
        // Reuse the decode buffer to avoid per-miss or per-promotion allocation.
        let mut insns = std::mem::take(&mut self.jit_decode_buf);
        insns.clear();
        let mut decode_pc = pc;
        let fs_mode = self.active_mode() == ExecMode::System;
        for _ in 0..helm_jit::block::MAX_BLOCK_INSNS {
            // An FS block is keyed by the physical page of its first
            // instruction, and the next virtual page may sit in any frame.
            if fs_mode && decode_pc != pc && decode_pc & 0xFFF == 0 {
                break;
            }
            let Some(raw) = self.fetch_aarch64_jit_word(decode_pc) else {
                break;
            };
            match aarch64_decode(raw, decode_pc) {
                Ok(insn) => {
                    let terminates_block = if self.active_mode() == ExecMode::System {
                        Self::is_aarch64_jit_fs_block_terminator(&insn)
                    } else {
                        Self::is_aarch64_jit_block_terminator(&insn)
                    };
                    insns.push(insn);
                    decode_pc += 4;
                    if terminates_block {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        insns
    }

    #[cfg(feature = "jit")]
    fn maybe_note_aarch64_trace_candidate(&mut self, start_pc: u64, next_pc: u64) {
        let should_decode = {
            let recorder = self
                .jit_trace_recorder
                .get_or_insert_with(helm_jit::trace::recorder::TraceRecorder::default);
            plan_aarch64_trace_recording(recorder, start_pc, next_pc)
                == TraceRecordPlan::DecodeCurrentBlock
        };
        if !should_decode {
            return;
        }

        let insns = self.decode_aarch64_jit_block(start_pc);
        let recorder = self
            .jit_trace_recorder
            .as_mut()
            .expect("trace recorder should remain available");
        let trace_result = record_aarch64_trace_candidate(
            recorder,
            self.jit_trace_cache.as_mut(),
            &self.jit_stats,
            &insns,
        );
        if let helm_jit::runtime::TraceRecordResult::Compiled {
            start_pc,
            insn_count,
        } = trace_result
        {
            helm_probe::update_probe_insn_count(self.insns_retired);
            probe!(
                self.jit_probes.trace_compile,
                helm_probe::JitTraceCompileEvent {
                    start_pc,
                    insn_count,
                    guard_count: 0, // not available at this level
                }
            );
        }

        self.jit_decode_buf = insns;
    }

    /// Decode a block for a verification report.
    ///
    /// Re-fetches the raw words through the same path the JIT fetcher uses, so
    /// an FS block is read through the active vCPU's MMU. Returns an empty
    /// vector if the block can no longer be fetched; a report without a
    /// disassembly is still better than no report.
    fn describe_aarch64_jit_block(
        &mut self,
        pc: u64,
        insn_count: usize,
    ) -> Vec<helm_probe::JitVerifyInsn> {
        let mut out = Vec::with_capacity(insn_count);
        for i in 0..insn_count {
            let insn_pc = pc + (i as u64) * 4;
            let Some(raw) = self.fetch_aarch64_jit_word(insn_pc) else {
                break;
            };
            let (opcode, sf) = match aarch64_decode(raw, insn_pc) {
                Ok(insn) => (format!("{:?}", insn.opcode), insn.sf),
                Err(_) => ("<undecodable>".to_string(), false),
            };
            out.push(helm_probe::JitVerifyInsn {
                pc: insn_pc,
                raw,
                opcode,
                sf,
            });
        }
        out
    }

    /// Re-run a just-executed JIT block through the interpreter and compare
    /// architectural state. Returns `true` if anything disagreed.
    ///
    /// Restores the JIT's post-block state before returning either way, so a
    /// caller that does not want to stop can carry on exactly as before. Note
    /// the state restored on mismatch is the *JIT's*, i.e. the wrong one —
    /// that is what `verify_stop` exists to avoid.
    ///
    /// Only general-purpose registers, SP, PC and NZCV are compared. A block
    /// that wrote the wrong value to memory is invisible here until something
    /// reads it back.
    fn verify_aarch64_jit_block(
        &mut self,
        pc: u64,
        snapshot: [u64; regs::REG_COUNT],
        flat_regs: &mut [u64; regs::REG_COUNT],
        retired_before: u64,
        retired: u64,
        cached_tier: helm_jit::cache::JitTier,
    ) -> bool {
        static REG_NAMES: [&str; 31] = [
            "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
            "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25",
            "x26", "x27", "x28", "x29", "x30",
        ];

        let jit_regs: [u64; 31] = {
            let mut x = [0u64; 31];
            x.copy_from_slice(&flat_regs[regs::REG_X0..regs::REG_X0 + 31]);
            x
        };
        let jit_sp = flat_regs[regs::REG_SP];
        let jit_pc = flat_regs[regs::REG_PC];
        let jit_nzcv = flat_regs[regs::REG_NZCV];
        let blk_insns = retired.saturating_sub(retired_before);

        // Restore pre-block state, then describe the block from there: the
        // fetcher translates through the arch state it finds, and block entry
        // is the context the block was actually compiled under.
        let mut check_regs = snapshot;
        self.commit_aarch64_jit_state(&mut check_regs, 0);
        let insns = self.describe_aarch64_jit_block(pc, blk_insns as usize);

        let _stop = self.run(blk_insns);
        let interp_state = self.rebuild_aarch64_jit_flat_state();

        let mut mismatched = false;
        if let Some(ref interp) = interp_state {
            let mut mismatches = Vec::new();
            for i in 0..31 {
                if jit_regs[i] != interp[regs::REG_X0 + i] {
                    mismatches.push(helm_probe::JitVerifyMismatch {
                        name: REG_NAMES[i],
                        jit_val: jit_regs[i],
                        interp_val: interp[regs::REG_X0 + i],
                    });
                }
            }
            if jit_sp != interp[regs::REG_SP] {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "sp",
                    jit_val: jit_sp,
                    interp_val: interp[regs::REG_SP],
                });
            }
            if jit_pc != interp[regs::REG_PC] {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "pc",
                    jit_val: jit_pc,
                    interp_val: interp[regs::REG_PC],
                });
            }
            if (jit_nzcv & 0xF000_0000) != (interp[regs::REG_NZCV] & 0xF000_0000) {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "nzcv",
                    jit_val: jit_nzcv,
                    interp_val: interp[regs::REG_NZCV],
                });
            }
            if !mismatches.is_empty() {
                mismatched = true;
                let backend_id = match cached_tier {
                    helm_jit::cache::JitTier::Stencil => helm_probe::JitBackendId::Stencil,
                    helm_jit::cache::JitTier::Dynasm => helm_probe::JitBackendId::Dynasm,
                };
                let disasm = if insns.is_empty() {
                    "<block not re-fetchable>".to_string()
                } else {
                    insns
                        .iter()
                        .map(|i| {
                            format!(
                                "{:#x}: {:08x} {}{}",
                                i.pc,
                                i.raw,
                                i.opcode,
                                if i.sf { "" } else { " (W-form)" }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                };
                log::warn!(
                    "jit-verify: {} mismatches at pc={:#x} ({} insns, {:?}): {} | block: {}",
                    mismatches.len(),
                    pc,
                    blk_insns,
                    backend_id,
                    mismatches
                        .iter()
                        .map(|m| format!(
                            "{}=jit:{:#x}/interp:{:#x}",
                            m.name, m.jit_val, m.interp_val
                        ))
                        .collect::<Vec<_>>()
                        .join(", "),
                    disasm
                );
                probe!(
                    self.jit_probes.verify,
                    helm_probe::JitVerifyEvent {
                        pc,
                        insn_count: blk_insns as u32,
                        backend: backend_id,
                        mismatches,
                        insns,
                    }
                );
            }
        }

        // Restore the JIT's post-block state and undo the interpreter's count.
        self.commit_aarch64_jit_state(flat_regs, retired_before);
        self.insns_retired -= blk_insns;
        mismatched
    }

    /// Choose whether the JIT code arena is mapped split-wx: one memfd mapped
    /// twice, RW and RX, so no address is writable and executable at once
    /// (QEMU's `-accel tcg,split-wx=on`, issue #107). Off (a single RWX
    /// mapping) by default.
    ///
    /// Changing the mode discards the JIT runtime state (blocks, traces and
    /// backends), so the next [`Self::set_jit`] builds a fresh arena of the new
    /// kind. This is safe because it only happens between calls, never while
    /// compiled code runs.
    pub fn set_jit_split_wx(&mut self, on: bool) {
        let mode = if on {
            helm_jit::arena::CodeMemory::SplitWx
        } else {
            helm_jit::arena::CodeMemory::Rwx
        };
        if mode == self.jit_code_memory {
            return;
        }
        self.jit_code_memory = mode;
        self.jit_cache = None;
        self.jit_trace_cache = None;
        self.jit_trace_recorder = None;
        self.jit_backend = None;
        self.jit_hot_backend = None;
        #[cfg(feature = "jit-stencil")]
        {
            self.jit_rv64_backend = None;
        }
    }

    /// Enable or disable HAJ (Helm Adaptive JIT).
    ///
    /// # Errors
    /// The code arena could not be mapped (for split-wx, e.g. memfd exec is
    /// forbidden by `vm.memfd_noexec=2`). The JIT then stays disabled.
    pub fn set_jit(&mut self, enabled: bool) -> Result<(), String> {
        self.jit_enabled = enabled;
        if enabled {
            let memory = self.jit_code_memory;
            let split = memory == helm_jit::arena::CodeMemory::SplitWx;
            let fail = |e: std::io::Error| {
                if split {
                    format!("split-wx JIT code memory could not be set up: {e}")
                } else {
                    format!("JIT code memory could not be mapped: {e}")
                }
            };
            if self.isa == Isa::RiscV {
                #[cfg(feature = "jit-stencil")]
                if self.jit_rv64_backend.is_none() {
                    if let Err(e) = helm_jit::runtime::ensure_rv64_jit_runtime_state(
                        &mut self.jit_cache,
                        &mut self.jit_rv64_backend,
                        memory,
                    ) {
                        self.jit_enabled = false;
                        return Err(fail(e));
                    }
                    log::info!("jit: RISC-V64 stencil backend enabled");
                }
            } else {
                let backend_was_none = self.jit_backend.is_none();
                let policy = {
                    #[cfg(feature = "jit-tiered")]
                    {
                        Aarch64JitBackendPolicy::Tiered
                    }
                    #[cfg(all(feature = "jit-stencil", not(feature = "jit-tiered")))]
                    {
                        Aarch64JitBackendPolicy::StencilOnly
                    }
                    #[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
                    {
                        Aarch64JitBackendPolicy::DynasmOnly
                    }
                    #[cfg(not(any(
                        feature = "jit-tiered",
                        feature = "jit-stencil",
                        feature = "jit-dynasm"
                    )))]
                    {
                        Aarch64JitBackendPolicy::DynasmOnly
                    }
                };

                let mode = match ensure_aarch64_jit_runtime_state(
                    &mut self.jit_cache,
                    &mut self.jit_backend,
                    &mut self.jit_hot_backend,
                    &mut self.jit_trace_cache,
                    &mut self.jit_trace_recorder,
                    policy,
                    memory,
                ) {
                    Ok(mode) => mode,
                    Err(e) => {
                        self.jit_enabled = false;
                        return Err(fail(e));
                    }
                };

                if backend_was_none {
                    match mode {
                        Aarch64JitBackendMode::Tiered => {
                            log::info!("jit: HAJ enabled (adaptive baseline + hot-tier promotion)");
                        }
                        Aarch64JitBackendMode::DynasmOnly => {
                            log::info!("jit: dynasm backend enabled");
                        }
                        Aarch64JitBackendMode::StencilOnly => {
                            log::info!("jit: stencil backend enabled");
                        }
                        Aarch64JitBackendMode::Unavailable => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Override shared JIT runtime policy knobs for this engine instance.
    pub fn set_jit_runtime_config(&mut self, config: helm_jit::runtime::JitRuntimeConfig) {
        self.jit_runtime_config = config;
    }

    /// Run up to `max_insns` instructions using the JIT backend.
    ///
    /// Falls back to the interpreter for unsupported opcodes. Works for
    /// AArch64 SE and FS modes.
    ///
    /// This path stays explicitly opt-in for now. `HelmEngine::run()` keeps
    /// the interpreter as the source of truth for per-instruction timing,
    /// event-queue advancement, and probe/plugin delivery until the JIT path
    /// is fully integrated with the same bookkeeping.
    #[allow(unsafe_code)]
    pub fn run_jit(&mut self, max_insns: u64) -> StopReason {
        if self.isa == Isa::RiscV {
            #[cfg(feature = "jit-stencil")]
            return self.run_jit_rv64(max_insns);
            #[cfg(not(feature = "jit-stencil"))]
            return self.run(max_insns);
        }

        if self.jit_cache.is_none() {
            return self.run(max_insns);
        }

        let mut flat_regs = match self.rebuild_aarch64_jit_flat_state() {
            Some(regs) => regs,
            None => return StopReason::Unsupported,
        };

        let mut retired: u64 = 0;
        let mut budget_remaining = max_insns;
        let runtime_config = self.effective_jit_runtime_config();
        let fs_mode = self.active_mode() == ExecMode::System;
        // Memory context compiled FS code reaches through `mem_ptr`; it must
        // outlive every block run in this loop.
        let mut fs_mem: Option<crate::fs::JitFsMem> = None;
        // FS: the vCPU whose state `flat_regs` still is, exactly (#10). Set
        // only where a block ended in a plain exit (`EXIT_END_OF_BLOCK`) and
        // the bookkeeping after it ran no event. Between that exit and the
        // next dispatch only engine code runs -- the shared clock, timer
        // injection (GIC and timer state only), the timing model and the
        // scheduler -- and none of it reads or writes a register the flat
        // image holds. Every other path back to the top of the loop (the
        // interpreter, an EL change, a fault, an event) leaves it `None`, so
        // the next dispatch rebuilds everything as before.
        //
        // The block's registers are not written back on that path either
        // (`defer_aarch64_jit_commit`): the image stays the only up-to-date
        // copy while compiled code keeps running on this vCPU. Whatever reads
        // them otherwise writes the image back first -- an event
        // (`jit_fs_bookkeeping`), a switch to another vCPU or to all-idle
        // (`pick_and_activate_fs_vcpu`), an interrupt, any interpreted
        // instruction (`prepare_interpreter_fallback`,
        // `interpret_one_aarch64_jit_insn`), any other block exit, and the
        // way out of this function. Debug builds assert it where the
        // interpreter is entered and where the image would be rebuilt.
        let mut fs_resume: Option<usize> = None;
        // The key of the last block start looked up, to guess the next one's.
        let mut last_key: Option<helm_jit::cache::BlockKey> = None;

        while budget_remaining > 0 {
            // Start loading the block-cache line of the likely next block
            // start, so that its probe after the per-dispatch work below
            // (vCPU pick, context, fetch translation) does not wait for memory
            // (#126). On the virtual page of the last block start, the code
            // comes from the same physical page; elsewhere the page is not
            // known until the fetch is translated. A wrong guess, such as a
            // PC an interrupt is about to replace, only wastes the load.
            if let (Some(cache), Some(last)) = (self.jit_cache.as_ref(), last_key) {
                let next_pc = flat_regs[regs::REG_PC];
                let page = if last.page == helm_jit::cache::BlockKey::UNTAGGED
                    || (next_pc ^ last.pc) >> 12 == 0
                {
                    Some(last.page)
                } else {
                    self.peek_aarch64_jit_fetch_page(next_pc)
                };
                if let Some(page) = page {
                    cache.prefetch(helm_jit::cache::BlockKey::tagged(next_pc, page));
                }
            }

            // SE has no address spaces to tell when the guest wrote code:
            // the `IC` it ran (in the interpreter, as compiled code never
            // contains one) is the only signal, and it is acted on before any
            // block is looked up. FS handles it right after the step instead.
            if !fs_mode {
                self.apply_se_icache_flush();
            }

            let mut resumed = false;
            if fs_mode {
                // Architectural state is committed at the top of every FS
                // dispatch, so the flat registers may still belong to a vCPU
                // that is no longer the one to run: pick first, then rebuild.
                debug_assert_eq!(retired, 0, "FS dispatch must start with nothing retired");
                let resume = fs_resume.take();
                if resume.is_none() {
                    // Back here without a block run on the resume path (a
                    // block was just compiled, say): rebuild from a written
                    // back state, as any dispatch without a resume does.
                    self.commit_deferred_aarch64_jit_state(&mut flat_regs);
                }
                match self.pick_and_activate_fs_vcpu(resume, &mut flat_regs) {
                    Err(stop) => return stop,
                    Ok(None) => {
                        // Every vCPU is idle in WFI: only the interpreter
                        // knows how to fast-forward the timers.
                        match self.interpret_one_fs_step(false, &mut budget_remaining, "all-idle") {
                            Ok(()) => continue,
                            Err(stop) => return stop,
                        }
                    }
                    Ok(Some(_)) => {}
                }
                if self.active_fs_vcpu_takes_irq() {
                    // The interpreter's step delivers the exception.
                    self.commit_deferred_aarch64_jit_state(&mut flat_regs);
                    match self.interpret_one_fs_step(true, &mut budget_remaining, "irq") {
                        Ok(()) => continue,
                        Err(stop) => return stop,
                    }
                }
                if resume == Some(self.active_fs_vcpu) {
                    // The image is the state just committed; only the scratch
                    // slots a rebuild would zero need resetting.
                    regs::reset_dispatch_scratch(&mut flat_regs);
                    // The registers compiled code owns may be ahead of the
                    // architectural state (their write-back is deferred); the
                    // rest must still be what the image was built from.
                    debug_assert!(
                        self.aarch64_state_for_current_context().is_some_and(|a64| {
                            if self.jit_fs_flat_dirty {
                                regs::arch_owned_slots_match(a64, &flat_regs)
                            } else {
                                regs::arch_slots_match(a64, &flat_regs)
                            }
                        }),
                        "FS JIT: the vCPU changed between blocks without a rebuild"
                    );
                } else {
                    flat_regs = match self.rebuild_aarch64_jit_flat_state() {
                        Some(r) => r,
                        None => return StopReason::Unsupported,
                    };
                    #[cfg(test)]
                    FS_JIT_CONTEXT_REBUILDS.with(|n| n.set(n.get() + 1));
                }
                resumed = resume.is_some_and(|idx| idx == self.active_fs_vcpu);
            }

            // FS-mode helpers carry a snapshotted MMU/EL view, so rebuild the
            // helper context each dispatch iteration before executing compiled
            // code or re-entering after interpreter fallback.
            let mem_ptr =
                match self.build_aarch64_jit_dispatch_context(&mut flat_regs, &mut fs_mem, resumed)
                {
                    Some(ptr) => ptr,
                    None => {
                        self.commit_deferred_aarch64_jit_state(&mut flat_regs);
                        return StopReason::Unsupported;
                    }
                };

            // Propagate runtime-selected helper addresses to backends so
            // stencil-compiled blocks call the correct helpers (SE vs FS).
            // They depend only on the mode, so a resumed FS dispatch already
            // pushed the same ones.
            if !resumed {
                let (mr, mw) = (
                    flat_regs[regs::REG_JIT_MEM_READ],
                    flat_regs[regs::REG_JIT_MEM_WRITE],
                );
                if let Some(b) = self.jit_backend.as_mut() {
                    b.set_mem_helpers(mr, mw);
                    b.set_system_mode(fs_mode);
                }
                if let Some(b) = self.jit_hot_backend.as_mut() {
                    b.set_mem_helpers(mr, mw);
                    b.set_system_mode(fs_mode);
                }
            }

            let pc = flat_regs[regs::REG_PC];

            // ── JIT interpreter fallback range ───────────────────────────
            if let Some((start, end)) = self.jit_interp_range {
                let in_range = pc >= start && pc < end;
                let use_interp = if self.jit_interp_invert {
                    !in_range
                } else {
                    in_range
                };
                if use_interp {
                    self.commit_aarch64_jit_state(&mut flat_regs, retired);
                    self.pin_active_fs_vcpu();
                    let batch = budget_remaining.min(1_000_000);
                    let insns_before = self.insns_retired;
                    let stop = self.run(batch);
                    let consumed = self.insns_retired.saturating_sub(insns_before);
                    retired = 0;
                    flat_regs = match self.rebuild_aarch64_jit_flat_state() {
                        Some(r) => r,
                        None => return StopReason::Unsupported,
                    };
                    budget_remaining = budget_remaining.saturating_sub(consumed);
                    if stop != StopReason::Quantum {
                        return stop;
                    }
                    continue;
                }
            }

            // ── Debug controller gate ────────────────────────────────────
            if self.jit_debug.is_active() {
                use helm_jit::debug::DispatchDecision;
                match self.jit_debug.on_block_entry(pc) {
                    DispatchDecision::Breakpoint => {
                        self.commit_aarch64_jit_state(&mut flat_regs, retired);
                        return StopReason::Breakpoint;
                    }
                    DispatchDecision::FallbackToInterpreter => {
                        self.commit_aarch64_jit_state(&mut flat_regs, retired);
                        self.pin_active_fs_vcpu();
                        return self.run(budget_remaining);
                    }
                    DispatchDecision::Execute => {}
                }
            }
            // Traces are an SE-only tier: FS blocks are keyed by physical page
            // and dynasm already chains them.
            #[cfg(feature = "jit")]
            if !fs_mode {
                let trace_retired_before = retired;
                match unsafe {
                    dispatch_trace(
                        self.jit_trace_cache.as_mut(),
                        &self.jit_stats,
                        pc,
                        &mut flat_regs,
                        mem_ptr,
                        &mut retired,
                        &mut budget_remaining,
                        runtime_config,
                    )
                } {
                    TraceDispatch::NotAvailable
                    | TraceDispatch::Miss
                    | TraceDispatch::SkippedDisabled
                    | TraceDispatch::SkippedBudget => {}
                    TraceDispatch::Executed { exit_code, guard } => {
                        let trace_retired = retired.saturating_sub(trace_retired_before) as u32;
                        if self.jit_probes.any_active() && self.jit_debug.is_window_active() {
                            helm_probe::update_probe_insn_count(
                                self.insns_retired.saturating_add(retired),
                            );
                            probe!(
                                self.jit_probes.trace_execute,
                                helm_probe::JitTraceExecuteEvent {
                                    start_pc: pc,
                                    exit_code,
                                    resume_pc: flat_regs[regs::REG_PC],
                                    insns_retired: trace_retired,
                                }
                            );
                        }

                        match exit_code {
                            EXIT_END_OF_BLOCK => continue,
                            EXIT_EL_CHANGE => {
                                self.commit_aarch64_jit_gprs_after_el_change(
                                    &mut flat_regs,
                                    retired,
                                );
                                retired = 0;
                                self.drain_pending_aarch64_exception_event();
                                flat_regs = match self.rebuild_aarch64_jit_flat_state() {
                                    Some(r) => r,
                                    None => return StopReason::Unsupported,
                                };
                                continue;
                            }
                            EXIT_EXCEPTION => {
                                match self.deliver_aarch64_jit_mem_fault(
                                    &mut flat_regs,
                                    &mut retired,
                                    &mut budget_remaining,
                                ) {
                                    Ok(()) => continue,
                                    Err(stop) => return stop,
                                }
                            }
                            code if code >= helm_jit::trace::compiler::EXIT_GUARD_BASE => {
                                if let Some(guard) = guard {
                                    self.emit_jit_guard_exit_event(
                                        pc,
                                        guard.guard_id,
                                        guard.resume_pc,
                                        guard.miss_count,
                                        guard.retiring,
                                    );
                                }
                                continue;
                            }
                            _ => break,
                        }
                    }
                }
            }

            // FS blocks are keyed by the physical page they were read from, so
            // a remapped virtual address cannot hit the old frame's block. A
            // PC that does not translate is not compiled: the interpreter
            // takes the instruction abort.
            let key = if fs_mode {
                match self.translate_aarch64_jit_dispatch_fetch(pc) {
                    Some(pa) => helm_jit::cache::BlockKey::tagged(pc, pa >> 12),
                    None => {
                        match self.interpret_one_aarch64_jit_insn(
                            &mut flat_regs,
                            &mut retired,
                            &mut budget_remaining,
                            "fetch-fault",
                        ) {
                            Ok(()) => continue,
                            Err(stop) => return stop,
                        }
                    }
                }
            } else {
                helm_jit::cache::BlockKey::from(pc)
            };
            last_key = Some(key);

            let probe = match self.jit_cache.as_mut() {
                Some(cache) => probe_block_cache(cache, &self.jit_stats, key),
                None => return StopReason::Unsupported,
            };
            let rejected = match probe {
                BlockCacheProbe::Hit(hit) => {
                    helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                    self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Hit, hit.exec_count);
                    let retired_before = retired;
                    let pre_block_snapshot = if self.jit_debug.verify {
                        Some(flat_regs)
                    } else {
                        None
                    };
                    let cached_tier = hit.tier;
                    let exit_code = if !fs_mode
                        && hit.exec_count == helm_jit::cache::PROMOTE_THRESHOLD
                        && hit.tier == helm_jit::cache::JitTier::Stencil
                    {
                        self.emit_jit_cache_event(
                            pc,
                            helm_probe::JitCacheOp::Promote,
                            hit.exec_count,
                        );
                        // Decode the block again for dynasm recompilation.
                        let insns = self.decode_aarch64_jit_block(pc);
                        let hot_backend = self
                            .jit_hot_backend
                            .as_mut()
                            .map(|b| b.as_mut() as *mut dyn helm_jit::backend::JitBackend);
                        let Some(cache) = self.jit_cache.as_mut() else {
                            return StopReason::Unsupported;
                        };
                        let exit_code = unsafe {
                            execute_cache_hit(
                                cache,
                                &self.jit_stats,
                                hit,
                                hot_backend.map(|ptr| &mut *ptr),
                                pc,
                                Some(&insns),
                                &mut flat_regs,
                                mem_ptr,
                                &mut retired,
                                &mut budget_remaining,
                            )
                        };
                        self.jit_decode_buf = insns;
                        exit_code
                    } else {
                        let Some(cache) = self.jit_cache.as_mut() else {
                            return StopReason::Unsupported;
                        };
                        unsafe {
                            execute_cache_hit::<dyn helm_jit::backend::JitBackend>(
                                cache,
                                &self.jit_stats,
                                hit,
                                None,
                                pc,
                                None,
                                &mut flat_regs,
                                mem_ptr,
                                &mut retired,
                                &mut budget_remaining,
                            )
                        }
                    };

                    #[cfg(feature = "jit")]
                    if !fs_mode && exit_code == EXIT_END_OF_BLOCK {
                        let next_pc = flat_regs[regs::REG_PC];
                        self.maybe_note_aarch64_trace_candidate(pc, next_pc);
                    }

                    // ── JIT block verification ────────────────────────────
                    // Snapshot before block, re-run via interpreter, compare.
                    // Only `EXIT_END_OF_BLOCK` is verifiable: the other exits
                    // (EL change, SVC, PSCI, WFI, exit) have already had their
                    // side effects applied by the JIT helper, so replaying the
                    // block through the interpreter would apply them twice.
                    if self.jit_debug.verify && exit_code == EXIT_END_OF_BLOCK {
                        if let Some(snapshot) = pre_block_snapshot {
                            let mismatched = self.verify_aarch64_jit_block(
                                pc,
                                snapshot,
                                &mut flat_regs,
                                retired_before,
                                retired,
                                cached_tier,
                            );
                            if mismatched && self.jit_debug.verify_stop {
                                // Leave the simulator on the offending block so
                                // the caller can decode it, rather than
                                // restoring the JIT's wrong state and racing on.
                                self.commit_aarch64_jit_state(&mut flat_regs, retired);
                                return StopReason::JitVerifyMismatch { pc };
                            }
                        }
                    }

                    // Notify debug controller and emit block-execute probe.
                    {
                        let next_pc = flat_regs[regs::REG_PC];
                        let blk_retired = retired.saturating_sub(retired_before) as u32;
                        // A block left unentered for the budget (#119) did not run.
                        if self.jit_probes.any_active()
                            && self.jit_debug.is_window_active()
                            && exit_code != EXIT_BUDGET
                        {
                            helm_probe::update_probe_insn_count(
                                self.insns_retired.saturating_add(retired),
                            );
                            let context = Self::jit_block_context_from_flat(&flat_regs);
                            probe!(
                                self.jit_probes.block_execute,
                                helm_probe::JitBlockExecuteEvent {
                                    pc,
                                    next_pc,
                                    insns_retired: blk_retired,
                                    exit_code,
                                    context: Some(context),
                                }
                            );
                        }
                        if self.plugins.has_jit_block_callbacks() && exit_code != EXIT_BUDGET {
                            let ctx = Self::jit_block_context_from_flat(&flat_regs);
                            self.plugins.fire_jit_block(&helm_plugin::JitBlockInfo {
                                pc,
                                next_pc,
                                insns_retired: blk_retired,
                                exit_code,
                                context: helm_plugin::ArchContext::Aarch64 {
                                    x: ctx.x,
                                    sp: ctx.sp,
                                    pc: ctx.pc,
                                    nzcv: ctx.nzcv,
                                    current_el: ctx.current_el,
                                    tpidrro_el0: 0,
                                },
                            });
                        }
                    }

                    if fs_mode {
                        // Whatever way the block ended, its instructions retired:
                        // commit them and charge the clocks, the timer check and
                        // the event queue before anything else runs. (The
                        // faulting access of an `EXIT_EXCEPTION` block is not
                        // among them; the interpreter retires it below.)
                        // A plain exit defers the write-back (#10), unless
                        // verification will replay the block from the
                        // architectural state.
                        if exit_code == EXIT_EL_CHANGE {
                            self.commit_aarch64_jit_gprs_after_el_change(&mut flat_regs, retired);
                        } else if exit_code == EXIT_END_OF_BLOCK && !self.jit_debug.verify {
                            self.defer_aarch64_jit_commit(retired);
                        } else {
                            self.commit_aarch64_jit_state(&mut flat_regs, retired);
                        }
                        let block_retired = retired;
                        retired = 0;
                        let events_ran = self.jit_fs_bookkeeping(block_retired, &mut flat_regs);
                        if matches!(exit_code, EXIT_END_OF_BLOCK | EXIT_EL_CHANGE) {
                            if self.jit_fs_flat_dirty
                                && self.plugins.has_exception_callbacks()
                                && self.has_pending_aarch64_exception_event()
                            {
                                // Its plugin callbacks read the registers.
                                self.commit_deferred_aarch64_jit_state(&mut flat_regs);
                            }
                            self.drain_pending_aarch64_exception_event();
                            if exit_code == EXIT_END_OF_BLOCK && !events_ran {
                                fs_resume = Some(self.active_fs_vcpu);
                            }
                            debug_assert!(
                                !self.jit_fs_flat_dirty || fs_resume == Some(self.active_fs_vcpu)
                            );
                            continue;
                        }
                    }

                    match exit_code {
                        EXIT_END_OF_BLOCK => continue,
                        EXIT_EL_CHANGE => {
                            // EL transition: commit GPRs without overwriting
                            // the PC/EL/DAIF that the helper set.
                            self.commit_aarch64_jit_gprs_after_el_change(&mut flat_regs, retired);
                            retired = 0;
                            self.drain_pending_aarch64_exception_event();
                            // Rebuild flat state from the now-updated arch state.
                            flat_regs = match self.rebuild_aarch64_jit_flat_state() {
                                Some(r) => r,
                                None => return StopReason::Unsupported,
                            };
                            continue;
                        }
                        EXIT_SYSCALL => {
                            self.commit_aarch64_jit_state(&mut flat_regs, retired);
                            let nr = flat_regs[regs::REG_X0 + 8]; // X8 = syscall nr
                            return StopReason::Exception(HartException::EnvironmentCall {
                                pc: 0,
                                nr,
                            });
                        }
                        EXIT_PSCI => {
                            self.commit_aarch64_jit_state(&mut flat_regs, retired);
                            return StopReason::Exception(HartException::PsciCall {
                                conduit: "hvc",
                                function: flat_regs[regs::REG_X0] as u32,
                                arg1: flat_regs[regs::REG_X0 + 1],
                                arg2: flat_regs[regs::REG_X0 + 2],
                                arg3: flat_regs[regs::REG_X0 + 3],
                            });
                        }
                        EXIT_WFI => {
                            self.commit_aarch64_jit_state(&mut flat_regs, retired);
                            if fs_mode {
                                // Mark vCPU as WFI-idle for the scheduler.
                                if let Some(board) = self
                                    .session
                                    .aarch64_mut()
                                    .and_then(Aarch64Core::machine_mut)
                                {
                                    let vi = self
                                        .active_fs_vcpu
                                        .min(board.vcpus.len().saturating_sub(1));
                                    board.vcpus[vi].fs.wfi_idle = true;
                                }
                            }
                            return StopReason::Quantum;
                        }
                        EXIT_EXIT => {
                            self.commit_aarch64_jit_state(&mut flat_regs, retired);
                            return StopReason::Exit { code: 0 };
                        }
                        EXIT_EXCEPTION => {
                            match self.deliver_aarch64_jit_mem_fault(
                                &mut flat_regs,
                                &mut retired,
                                &mut budget_remaining,
                            ) {
                                Ok(()) => continue,
                                Err(stop) => return stop,
                            }
                        }
                        EXIT_BUDGET => {
                            // The block holds more instructions than are left:
                            // take the rest one at a time, so `run_jit(n)`
                            // stops exactly where `run(n)` does (#119).
                            match self.interpret_one_aarch64_jit_insn(
                                &mut flat_regs,
                                &mut retired,
                                &mut budget_remaining,
                                "budget-tail",
                            ) {
                                Ok(()) => continue,
                                Err(stop) => return stop,
                            }
                        }
                        _ => break,
                    }
                }
                BlockCacheProbe::Rejected(rejected) => rejected,
                BlockCacheProbe::Miss => {
                    helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                    self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Miss, 0);

                    // Cache miss - decode instructions and try to compile a block.
                    log::trace!("jit: cache miss pc={pc:#x}, decoding...");
                    let insns = self.decode_aarch64_jit_block(pc);
                    log::trace!("jit: decoded {} insns starting at pc={pc:#x}", insns.len());
                    self.jit_decode_buf = insns; // restore reusable buffer
                    if self.jit_decode_buf.is_empty() {
                        if fs_mode {
                            // Nothing to compile or remember: take this one
                            // instruction in the interpreter (which raises
                            // the fault) rather than handing it the budget.
                            match self.interpret_one_aarch64_jit_insn(
                                &mut flat_regs,
                                &mut retired,
                                &mut budget_remaining,
                                "empty-decode",
                            ) {
                                Ok(()) => continue,
                                Err(stop) => return stop,
                            }
                        }
                        return handoff_to_interpreter(
                            self,
                            &mut flat_regs,
                            &mut retired,
                            budget_remaining,
                        );
                    }

                    // FS runs dynasm where it is built (the hot tier of a
                    // tiered build), stencil otherwise; SE keeps the stencil
                    // baseline with dynasm as its fallback.
                    let (backend, fallback_backend) = if fs_mode {
                        let ptr = match self.jit_hot_backend.as_mut() {
                            Some(b) => Some(b.as_mut() as *mut dyn helm_jit::backend::JitBackend),
                            None => self
                                .jit_backend
                                .as_mut()
                                .map(|b| b.as_mut() as *mut dyn helm_jit::backend::JitBackend),
                        };
                        (ptr, None)
                    } else {
                        (
                            self.jit_backend
                                .as_mut()
                                .map(|b| b.as_mut() as *mut dyn helm_jit::backend::JitBackend),
                            self.jit_hot_backend
                                .as_mut()
                                .map(|b| b.as_mut() as *mut dyn helm_jit::backend::JitBackend),
                        )
                    };
                    if backend.is_none() {
                        return handoff_to_interpreter(
                            self,
                            &mut flat_regs,
                            &mut retired,
                            budget_remaining,
                        );
                    }
                    let decoded_insns_ptr = self.jit_decode_buf.as_ptr();
                    let decoded_insns_len = self.jit_decode_buf.len();
                    let decoded =
                        unsafe { std::slice::from_raw_parts(decoded_insns_ptr, decoded_insns_len) };
                    let Some(cache) = self.jit_cache.as_mut().map(|c| c as *mut _) else {
                        return StopReason::Unsupported;
                    };
                    match resolve_aarch64_compile_miss(
                        self,
                        unsafe { &mut *cache },
                        backend.map(|ptr| unsafe { &mut *ptr }),
                        fallback_backend.map(|ptr| unsafe { &mut *ptr }),
                        key,
                        decoded,
                        &mut flat_regs,
                        &mut retired,
                        budget_remaining,
                        // Named only when the start is really refused.
                        || decoded.first().map(|insn| format!("{:?}", insn.opcode)),
                    ) {
                        CompileMissResolution::Cached { insn_count } => {
                            log::trace!("jit: compiled block pc={pc:#x} insns={insn_count}");
                            helm_probe::update_probe_insn_count(
                                self.insns_retired.saturating_add(retired),
                            );
                            probe!(
                                self.jit_probes.block_compile,
                                helm_probe::JitBlockCompileEvent {
                                    pc,
                                    insn_count,
                                    backend: helm_probe::JitBackendId::Other,
                                }
                            );
                            // Loop back to execute the newly cached block.
                            continue;
                        }
                        CompileMissResolution::Resume {
                            budget_remaining: remaining,
                        } => {
                            budget_remaining = remaining;
                            continue;
                        }
                        CompileMissResolution::Stop { stop } => return stop,
                        CompileMissResolution::Refused(rejected) => rejected,
                    }
                }
            };

            // The first instruction was refused, now or before: do not decode
            // and compile it again, interpret past it. No borrow of the block
            // cache is alive here, and the interpreter may invalidate it.
            let lone_sysreg = (fs_mode && is_lone_fs_sysreg(rejected.opcode))
                .then(|| self.lone_fs_sysreg_snapshot(pc));
            match resolve_rejected_start(
                self,
                &mut flat_regs,
                &mut retired,
                budget_remaining,
                rejected.opcode,
                rejected.reason,
                runtime_config,
            ) {
                CompileMissResolution::Resume {
                    budget_remaining: remaining,
                } => {
                    budget_remaining = remaining;
                    if let Some(before) = lone_sysreg {
                        if self.lone_fs_sysreg_left_context_intact(&before, fs_mem.as_ref()) {
                            fs_resume = Some(self.active_fs_vcpu);
                        }
                    }
                    continue;
                }
                CompileMissResolution::Stop { stop } => return stop,
                CompileMissResolution::Cached { .. } | CompileMissResolution::Refused(_) => {
                    unreachable!("interpreting a rejected start neither caches nor refuses")
                }
            }
        }

        // Sync flat regs -> arch state. FS committed after every block but
        // the plain ones (#10), and otherwise the flat registers may no longer
        // be the active vCPU's.
        if !fs_mode {
            self.commit_aarch64_jit_state(&mut flat_regs, retired);
        } else {
            self.commit_deferred_aarch64_jit_state(&mut flat_regs);
        }

        StopReason::Quantum
    }

    /// Run up to `max_insns` RISC-V64 instructions using the stencil JIT backend.
    ///
    /// Supports both SE and FS modes. In FS mode, memory accesses go through
    /// the Sv39/Sv48 page table walker via `JitFsContextRv64`.
    #[cfg(feature = "jit-stencil")]
    #[allow(unsafe_code)]
    fn run_jit_rv64(&mut self, max_insns: u64) -> StopReason {
        let cache = match self.jit_cache.as_mut() {
            Some(c) => c as *mut helm_jit::cache::JitCache,
            None => return self.run(max_insns),
        };

        let rv = match self.session.riscv() {
            Some(r) => r,
            None => return StopReason::Unsupported,
        };

        // Sync arch state -> flat register array.
        let mut flat_regs = regs::arch_to_flat_rv64(&rv.iregs, rv.pc);

        let is_fs = self.active_mode() == ExecMode::System;

        // Set up memory pointer and helper function pointers based on mode.
        let mut _rv64_fs_ctx: Option<helm_jit::helpers::JitFsContextRv64> = None;
        let mem_ptr: *mut u8;

        let (jit_mr, jit_mw) = if is_fs {
            // FS mode: create JitFsContextRv64 with SATP-derived MMU config.
            // Note: RV64 FS mode requires the board to provide sys_mem + TLB.
            // For now, fall back to interpreter if FS infrastructure isn't ready.
            return self.run(max_insns);
        } else {
            // SE mode: direct FlatMem access.
            mem_ptr = &mut self.memory as *mut FlatMem as *mut u8;
            (
                helm_jit::helpers::jit_mem_read as *const () as u64,
                helm_jit::helpers::jit_mem_write as *const () as u64,
            )
        };

        // Store helper function pointers in the reserved slots.
        const RV64_MEM_READ_SLOT: usize = 38;
        const RV64_MEM_WRITE_SLOT: usize = 39;
        flat_regs[RV64_MEM_READ_SLOT] = jit_mr;
        flat_regs[RV64_MEM_WRITE_SLOT] = jit_mw;

        let mut retired: u64 = 0;

        while retired < max_insns {
            let pc = flat_regs[regs::REG_PC_RV64];

            let cache_ref = unsafe { &mut *cache };
            if let BlockCacheProbe::Hit(hit) = probe_block_cache(cache_ref, &self.jit_stats, pc) {
                helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Hit, hit.exec_count);
                let mut budget_remaining = max_insns.saturating_sub(retired);
                let exit_code = unsafe {
                    execute_cache_hit::<dyn helm_jit::backend::JitBackend>(
                        cache_ref,
                        &self.jit_stats,
                        hit,
                        None,
                        pc,
                        None,
                        &mut flat_regs,
                        mem_ptr,
                        &mut retired,
                        &mut budget_remaining,
                    )
                };
                match exit_code {
                    EXIT_END_OF_BLOCK => continue,
                    EXIT_BUDGET => {
                        // Fewer instructions left than the block holds (#119).
                        let remaining = max_insns.saturating_sub(retired);
                        return self.handoff_rv64_jit_to_interpreter(
                            &mut flat_regs,
                            &mut retired,
                            remaining,
                            Some("budget-tail"),
                        );
                    }
                    EXIT_EXCEPTION => {
                        // Re-run the faulting load/store through the
                        // interpreter so the trap is raised by the same path
                        // interpreted execution uses (issue #698).
                        let remaining = max_insns.saturating_sub(retired);
                        return self.handoff_rv64_jit_to_interpreter(
                            &mut flat_regs,
                            &mut retired,
                            remaining,
                            Some("mem-fault"),
                        );
                    }
                    _ => break,
                }
            } else {
                helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Miss, 0);
            }

            // Cache miss — decode a block of RISC-V instructions.
            log::trace!("jit-rv64: cache miss pc={pc:#x}, decoding...");
            let mut insns = Vec::new();
            let mut decode_pc = pc;
            for _ in 0..64 {
                let raw32 = match self.memory.fetch32(decode_pc) {
                    Ok(r) => r,
                    Err(_) => break,
                };

                // Handle compressed (RVC) instructions.
                let (insn, insn_size) = if (raw32 & 0b11) != 0b11 {
                    let c = raw32 as u16;
                    match riscv_expand_c(c, decode_pc) {
                        Ok(i) => (i, 2u64),
                        Err(_) => break,
                    }
                } else {
                    match riscv_decode(raw32, decode_pc) {
                        Ok(i) => (i, 4u64),
                        Err(_) => break,
                    }
                };

                let is_branch = insn.is_control_flow();
                insns.push(insn);
                decode_pc += insn_size;
                if is_branch {
                    break;
                }
            }

            if insns.is_empty() {
                // Can't decode — fall back to interpreter.
                let remaining = max_insns.saturating_sub(retired);
                return self.handoff_rv64_jit_to_interpreter(
                    &mut flat_regs,
                    &mut retired,
                    remaining,
                    Some("decode-empty"),
                );
            }

            // Try to compile the block with the RV64 stencil backend.
            log::trace!(
                "jit-rv64: decoded {} insns starting at pc={pc:#x}",
                insns.len()
            );
            let cache_ref = unsafe { &mut *cache };
            let backend = match self.jit_rv64_backend.as_mut() {
                Some(b) => b,
                None => {
                    let remaining = max_insns.saturating_sub(retired);
                    return self.handoff_rv64_jit_to_interpreter(
                        &mut flat_regs,
                        &mut retired,
                        remaining,
                        Some("backend-unavailable"),
                    );
                }
            };
            match backend.compile_block_rv64(pc, &insns) {
                Some(block) => {
                    log::trace!(
                        "jit-rv64: compiled block pc={pc:#x} insns={}",
                        block.insn_count
                    );
                    self.jit_stats.blocks_compiled.inc();
                    self.jit_stats
                        .compiled_guest_insns
                        .add(u64::from(block.insn_count));
                    cache_ref.insert(block);
                    // Loop back to execute the newly cached block.
                }
                None => {
                    // Unsupported instruction — interpreter fallback.
                    let remaining = max_insns.saturating_sub(retired);
                    return self.handoff_rv64_jit_to_interpreter(
                        &mut flat_regs,
                        &mut retired,
                        remaining,
                        Some("unsupported-start"),
                    );
                }
            }
        }

        // Sync flat regs -> arch state.
        self.commit_rv64_jit_state(&mut flat_regs, retired);

        StopReason::Quantum
    }
}

impl HelmSim {
    /// Enable or disable the JIT backend.
    ///
    /// # Errors
    /// The JIT code arena could not be mapped; the JIT stays disabled.
    pub fn set_jit(&mut self, enabled: bool) -> Result<(), String> {
        match self {
            Self::VirtualTiming(e) => e.set_jit(enabled),
            Self::IntervalTiming(e) => e.set_jit(enabled),
            Self::AccurateTiming(e) => e.set_jit(enabled),
        }
    }

    /// Map the JIT code arena split-wx (RW and RX views of one memfd) instead
    /// of one RWX mapping. Takes effect for the next [`Self::set_jit`].
    pub fn set_jit_split_wx(&mut self, on: bool) {
        match self {
            Self::VirtualTiming(e) => e.set_jit_split_wx(on),
            Self::IntervalTiming(e) => e.set_jit_split_wx(on),
            Self::AccurateTiming(e) => e.set_jit_split_wx(on),
        }
    }

    /// Override shared JIT runtime policy knobs for this simulator instance.
    pub fn set_jit_runtime_config(&mut self, config: helm_jit::runtime::JitRuntimeConfig) {
        match self {
            Self::VirtualTiming(e) => e.set_jit_runtime_config(config),
            Self::IntervalTiming(e) => e.set_jit_runtime_config(config),
            Self::AccurateTiming(e) => e.set_jit_runtime_config(config),
        }
    }

    /// Run with JIT if enabled, otherwise fall back to interpreter.
    pub fn run_jit(&mut self, max_insns: u64) -> StopReason {
        match self {
            Self::VirtualTiming(e) => e.run_jit(max_insns),
            Self::IntervalTiming(e) => e.run_jit(max_insns),
            Self::AccurateTiming(e) => e.run_jit(max_insns),
        }
    }
}

// ── JIT debug forwarding on HelmSim ─────────────────────────────────────────

impl HelmSim {
    /// Add a JIT breakpoint at `pc`. Returns `true` if newly inserted.
    pub fn add_jit_breakpoint(&mut self, pc: u64) -> bool {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.add_breakpoint(pc),
            Self::IntervalTiming(e) => e.jit_debug.add_breakpoint(pc),
            Self::AccurateTiming(e) => e.jit_debug.add_breakpoint(pc),
        }
    }

    /// Remove a JIT breakpoint at `pc`. Returns `true` if it existed.
    pub fn remove_jit_breakpoint(&mut self, pc: u64) -> bool {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.remove_breakpoint(pc),
            Self::IntervalTiming(e) => e.jit_debug.remove_breakpoint(pc),
            Self::AccurateTiming(e) => e.jit_debug.remove_breakpoint(pc),
        }
    }

    /// Remove all JIT breakpoints.
    pub fn clear_jit_breakpoints(&mut self) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.clear_breakpoints(),
            Self::IntervalTiming(e) => e.jit_debug.clear_breakpoints(),
            Self::AccurateTiming(e) => e.jit_debug.clear_breakpoints(),
        }
    }

    /// Configure the JIT trace window (PC range and/or instruction count bounds).
    pub fn set_jit_trace_window(&mut self, window: helm_jit::debug::JitTraceWindow) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.set_trace_window(window),
            Self::IntervalTiming(e) => e.jit_debug.set_trace_window(window),
            Self::AccurateTiming(e) => e.jit_debug.set_trace_window(window),
        }
    }

    /// Remove the JIT trace window.
    pub fn clear_jit_trace_window(&mut self) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.clear_trace_window(),
            Self::IntervalTiming(e) => e.jit_debug.clear_trace_window(),
            Self::AccurateTiming(e) => e.jit_debug.clear_trace_window(),
        }
    }

    /// Set a PC range where JIT falls back to interpreter (for debugging).
    pub fn set_jit_interp_range(&mut self, start: u64, end: u64) {
        match self {
            Self::VirtualTiming(e) => e.jit_interp_range = Some((start, end)),
            Self::IntervalTiming(e) => e.jit_interp_range = Some((start, end)),
            Self::AccurateTiming(e) => e.jit_interp_range = Some((start, end)),
        }
    }

    /// Set a PC range where ONLY JIT is used; everything else uses interpreter.
    pub fn set_jit_only_range(&mut self, start: u64, end: u64) {
        match self {
            Self::VirtualTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
            Self::IntervalTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
            Self::AccurateTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
        }
    }

    /// Force the JIT to use interpreter fallback for every block
    /// (enables per-instruction plugin/probe delivery).
    pub fn set_jit_force_interpreter(&mut self, force: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.force_interpreter = force,
            Self::IntervalTiming(e) => e.jit_debug.force_interpreter = force,
            Self::AccurateTiming(e) => e.jit_debug.force_interpreter = force,
        }
    }

    pub fn set_jit_verify(&mut self, enable: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.verify = enable,
            Self::IntervalTiming(e) => e.jit_debug.verify = enable,
            Self::AccurateTiming(e) => e.jit_debug.verify = enable,
        }
    }

    /// Stop the run on the first verification mismatch instead of restoring
    /// the JIT's state and continuing. Implies nothing on its own — pair it
    /// with [`Self::set_jit_verify`].
    pub fn set_jit_verify_stop(&mut self, enable: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.verify_stop = enable,
            Self::IntervalTiming(e) => e.jit_debug.verify_stop = enable,
            Self::AccurateTiming(e) => e.jit_debug.verify_stop = enable,
        }
    }

    /// Total instructions retired through the JIT debug controller.
    pub fn jit_debug_insns_retired(&self) -> u64 {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.insns_retired(),
            Self::IntervalTiming(e) => e.jit_debug.insns_retired(),
            Self::AccurateTiming(e) => e.jit_debug.insns_retired(),
        }
    }
}
