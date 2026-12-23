use super::LoneSysregSnapshot;
#[cfg(test)]
use super::FS_JIT_COMMITS;
use crate::session::Aarch64Core;
use crate::ExecMode;
use crate::FlatMem;
use crate::HelmEngine;
use crate::StopReason;
use helm_arch::aarch64::mmu::MmuConfig;
use helm_jit::regs;
use helm_jit::runtime::prepare_aarch64_jit_dispatch_context;
use helm_jit::runtime::Aarch64JitMemoryMode;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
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

    pub(super) fn jit_block_context_from_flat(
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

    pub(super) fn is_aarch64_jit_block_terminator(insn: &helm_arch::Aarch64Insn) -> bool {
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
    pub(super) fn is_aarch64_jit_fs_block_terminator(insn: &helm_arch::Aarch64Insn) -> bool {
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
    pub(super) fn build_aarch64_jit_dispatch_context(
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

    pub(super) fn commit_aarch64_jit_state(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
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
    pub(super) fn defer_aarch64_jit_commit(&mut self, retired_insns: u64) {
        self.insns_retired += retired_insns;
        self.jit_fs_flat_dirty = true;
    }

    /// Write the flat image back if [`Self::defer_aarch64_jit_commit`] left
    /// it the only up-to-date copy of the active vCPU's registers.
    pub(super) fn commit_deferred_aarch64_jit_state(&mut self, flat_regs: &mut [u64]) {
        if self.jit_fs_flat_dirty {
            self.commit_aarch64_jit_state(flat_regs, 0);
        }
    }

    /// Commit only GPRs and NZCV from the flat array to arch state after an
    /// EL-transition exit. The exception helper already updated PC, CurrentEL,
    /// DAIF, SPSel, SPSR, and ELR directly in arch state, so we must not
    /// overwrite those fields.
    pub(super) fn commit_aarch64_jit_gprs_after_el_change(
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
    pub(super) fn jit_fs_bookkeeping(&mut self, block_retired: u64, flat_regs: &mut [u64]) -> bool {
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
    pub(super) fn pick_and_activate_fs_vcpu(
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
    pub(super) fn pin_active_fs_vcpu(&mut self) {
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
    pub(super) fn active_fs_vcpu_takes_irq(&self) -> bool {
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
    pub(super) fn lone_fs_sysreg_snapshot(&self, pc: u64) -> LoneSysregSnapshot {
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
    pub(super) fn lone_fs_sysreg_left_context_intact(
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
}
