use crate::ExecMode;
use crate::HelmEngine;
use crate::StopReason;
use helm_jit::regs;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
    /// Run exactly one FS instruction in the interpreter. The architectural
    /// state is already committed, so nothing is written back and the flat
    /// registers need no rebuilding: the next dispatch picks a vCPU and does
    /// that. `pin`: run the active vCPU instead of the scheduler's choice.
    /// The instruction is charged at least one against the budget.
    pub(super) fn interpret_one_fs_step(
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
    pub(super) fn commit_rv64_jit_state(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
        let flat_regs = <&mut [u64; regs::REG_COUNT_RV64]>::try_from(flat_regs)
            .expect("rv64 flat register image");
        let rv_mut = self.session.riscv_mut().expect("riscv state");
        regs::flat_to_arch_rv64(flat_regs, &mut rv_mut.iregs, &mut rv_mut.pc);
        self.insns_retired += retired_insns;
    }

    #[cfg(feature = "jit-stencil")]
    pub(super) fn handoff_rv64_jit_to_interpreter(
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
    pub(super) fn apply_se_icache_flush(&mut self) {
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

    pub(super) fn rebuild_aarch64_jit_flat_state(&mut self) -> Option<[u64; regs::REG_COUNT]> {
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
    pub(super) fn deliver_aarch64_jit_mem_fault(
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
    pub(super) fn interpret_one_aarch64_jit_insn(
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
}
