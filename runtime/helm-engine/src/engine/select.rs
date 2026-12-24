//! Mode and runtime-state selectors, plus fault architecture context.

use super::HelmEngine;
use crate::session::RiscvCore;
use crate::{session, ExecMode};
use helm_arch::Aarch64ArchState;
use helm_diag::sim_warn;
use helm_timing::TimingModel;

impl<T: TimingModel> HelmEngine<T> {
    pub(crate) fn riscv(&self) -> &RiscvCore {
        self.session.riscv().expect("riscv runtime missing")
    }

    pub(crate) fn riscv_mut(&mut self) -> &mut RiscvCore {
        self.session.riscv_mut().expect("riscv runtime missing")
    }

    pub(crate) fn active_mode(&self) -> ExecMode {
        self.session.active_mode().unwrap_or(self.mode)
    }

    pub(crate) fn current_probe_runtime_id(&self) -> u64 {
        self.session.active_id().0 as u64
    }

    pub(crate) fn selected_debug_runtime_id(&self) -> session::HelmCoreId {
        let fallback = self.session.active_id();
        match self.debug_runtime {
            Some(id) if self.session.runtimes.runtime(id).is_some() => id,
            _ => fallback,
        }
    }

    pub(crate) fn debug_aarch64_state_for_selected_runtime(&self) -> Option<&Aarch64ArchState> {
        let core = self
            .session
            .runtimes
            .runtime(self.selected_debug_runtime_id())?;
        match core {
            session::HelmCore::Aarch64(runtime) => match runtime.mode() {
                Some(ExecMode::System) => runtime.state_for_vcpu(self.active_fs_vcpu),
                _ => runtime.state(),
            },
            session::HelmCore::Riscv(_) => None,
        }
    }

    pub(crate) fn debug_aarch64_state_mut_for_selected_runtime(
        &mut self,
    ) -> Option<&mut Aarch64ArchState> {
        let runtime_id = self.selected_debug_runtime_id();
        let active_fs_vcpu = self.active_fs_vcpu;
        let core = self.session.runtimes.runtime_mut(runtime_id)?;
        match core {
            session::HelmCore::Aarch64(runtime) => match runtime.mode() {
                Some(ExecMode::System) => runtime.state_mut_for_vcpu(active_fs_vcpu),
                _ => runtime.state_mut(),
            },
            session::HelmCore::Riscv(_) => None,
        }
    }

    pub(crate) fn debug_riscv_state_for_selected_runtime(&self) -> Option<&RiscvCore> {
        match self
            .session
            .runtimes
            .runtime(self.selected_debug_runtime_id())?
        {
            session::HelmCore::Riscv(runtime) => Some(runtime),
            session::HelmCore::Aarch64(_) => None,
        }
    }

    pub(crate) fn debug_riscv_state_mut_for_selected_runtime(&mut self) -> Option<&mut RiscvCore> {
        match self
            .session
            .runtimes
            .runtime_mut(self.selected_debug_runtime_id())?
        {
            session::HelmCore::Riscv(runtime) => Some(runtime),
            session::HelmCore::Aarch64(_) => None,
        }
    }

    pub(crate) fn aarch64_state_for_current_context(&self) -> Option<&Aarch64ArchState> {
        let core = self.session.aarch64()?;
        match core.mode() {
            Some(ExecMode::System) => core.state_for_vcpu(self.active_fs_vcpu),
            _ => core.state(),
        }
    }

    pub(crate) fn aarch64_state_mut_for_current_context(
        &mut self,
    ) -> Option<&mut Aarch64ArchState> {
        let active_fs_vcpu = self.active_fs_vcpu;
        let core = self.session.aarch64_mut()?;
        match core.mode() {
            Some(ExecMode::System) => core.state_mut_for_vcpu(active_fs_vcpu),
            _ => core.state_mut(),
        }
    }

    pub(crate) fn fault_arch_context(&self) -> helm_plugin::runtime::ArchContext {
        if let Some(a64) = self.aarch64_state_for_current_context() {
            helm_plugin::runtime::ArchContext::Aarch64 {
                x: a64.x,
                sp: a64.sp,
                pc: a64.pc,
                nzcv: a64.nzcv,
                current_el: a64.current_el,
                tpidrro_el0: a64.tpidrro_el0,
            }
        } else if let Some(rv) = self.session.riscv() {
            helm_plugin::runtime::ArchContext::RiscV {
                x: rv.iregs,
                pc: rv.pc,
            }
        } else {
            sim_warn!(
                component = "helm-engine",
                "fault callback missing ISA state; using ArchContext::None"
            );
            helm_plugin::runtime::ArchContext::None
        }
    }

    /// Whether [`Self::drain_pending_aarch64_exception_event`] has an event
    /// to hand to plugins.
    #[cfg(feature = "jit")]
    pub(crate) fn has_pending_aarch64_exception_event(&self) -> bool {
        let active_fs_vcpu = self.active_fs_vcpu;
        self.session
            .aarch64()
            .and_then(|core| match core.mode() {
                Some(ExecMode::System) => core.state_for_vcpu(active_fs_vcpu),
                _ => core.state(),
            })
            .is_some_and(|a64| a64.pending_exception_event.is_some())
    }

    /// Drain any [`helm_arch::aarch64::exception::ExceptionEvent`] that the
    /// JIT helpers (or `jit_fs_bookkeeping`'s IRQ entry) recorded on the
    /// active aarch64 vCPU, and dispatch a plugin `on_exception` event.
    ///
    /// The take is unconditional so a stale event from a prior step never
    /// replays even when no plugin is subscribed.
    #[cfg(feature = "jit")]
    pub(crate) fn drain_pending_aarch64_exception_event(&mut self) {
        let active_fs_vcpu = self.active_fs_vcpu;
        let Some(a64) = self
            .session
            .aarch64_mut()
            .and_then(|core| match core.mode() {
                Some(ExecMode::System) => core.state_mut_for_vcpu(active_fs_vcpu),
                _ => core.state_mut(),
            })
        else {
            return;
        };
        let Some(event) = a64.pending_exception_event.take() else {
            return;
        };
        if !self.plugins.has_exception_callbacks() {
            return;
        }
        let context = self.fault_arch_context();
        self.plugins
            .fire_exception(&helm_plugin::runtime::ExceptionInfo {
                vcpu_idx: active_fs_vcpu,
                cause: match event.cause {
                    helm_arch::aarch64::exception::ExceptionCause::Sync => {
                        helm_plugin::runtime::ExceptionCause::Sync
                    }
                    helm_arch::aarch64::exception::ExceptionCause::Irq => {
                        helm_plugin::runtime::ExceptionCause::Irq
                    }
                },
                from_el: event.from_el,
                target_el: event.target_el,
                vector_pc: event.vector_pc,
                elr: event.elr,
                spsr: event.spsr,
                esr: event.esr,
                far: event.far,
                insn_count: self.insns_retired,
                context,
            });
    }
}
