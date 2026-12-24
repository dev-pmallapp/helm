use crate::HelmEngine;
use helm_arch::aarch64::mmu::MmuAccess;
use helm_arch::aarch64::mmu::TlbStats;
use helm_probe::probe;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
    pub(super) fn current_jit_pc(&self) -> u64 {
        self.aarch64_state_for_current_context()
            .map_or_else(|| self.session.riscv().map_or(0, |r| r.pc), |s| s.pc)
    }

    pub(super) fn emit_jit_fallback_event(&mut self, consumed: u64, reason: Option<&'static str>) {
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

    pub(super) fn emit_jit_cache_event(
        &mut self,
        pc: u64,
        op: helm_probe::JitCacheOp,
        exec_count: u32,
    ) {
        #[cfg(feature = "jit")]
        if self.jit_probes.any_active() && self.jit_debug.is_window_active() {
            probe!(
                self.jit_probes.cache,
                helm_probe::JitCacheEvent { pc, op, exec_count }
            );
        }
    }

    pub(super) fn emit_jit_guard_exit_event(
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

    pub(super) fn emit_mmu_translate_event(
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
                    MmuAccess::Read | MmuAccess::ReadUnpriv => helm_probe::MmuAccessKind::Read,
                    MmuAccess::Write | MmuAccess::WriteUnpriv => {
                        helm_probe::MmuAccessKind::Write
                    }
                    MmuAccess::Execute => helm_probe::MmuAccessKind::Execute,
                },
                tlb_hit,
                tlb_miss,
                stage1_walk,
                stage2_walk,
            }
        );
    }
}
