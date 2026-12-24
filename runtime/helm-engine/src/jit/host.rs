use crate::ExecMode;
use crate::HelmEngine;
use crate::StopReason;
use helm_jit::regs;
use helm_jit::runtime::JitRuntimeHost;
use helm_timing::TimingModel;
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
