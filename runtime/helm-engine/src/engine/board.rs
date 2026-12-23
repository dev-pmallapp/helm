//! Board accessors and installers for `HelmEngine`.

use super::{build_single_vcpu_aarch64_system_board, HelmEngine};
use crate::address_space::HelmAddressSpace;
use crate::platform::arm_virt;
use crate::session::{Aarch64Core, BuiltAarch64System, BuiltSystem, HelmCore, HelmGic};
use crate::{session, ExecMode, Isa};
use helm_arch::Aarch64ArchState;
use helm_devices::CharBackend;
use helm_hw_intc::GicSharedState;
use helm_platform::{QuirkKey, QuirkSet};
use helm_timing::TimingModel;
use std::sync::{Arc, Mutex};

impl<T: TimingModel> HelmEngine<T> {
    pub fn jit_enabled(&self) -> bool {
        #[cfg(feature = "jit")]
        {
            return self.jit_enabled;
        }
        #[cfg(not(feature = "jit"))]
        {
            false
        }
    }

    pub fn system_board_has_quirk(&self, key: QuirkKey) -> Option<bool> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        Some(machine.has_quirk(key))
    }

    pub fn user_stage2_insn_abort_stats(&self) -> Option<(u64, u64)> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let mut events = 0u64;
        let mut repeats = 0u64;
        for vcpu in &machine.vcpus {
            events = events.saturating_add(vcpu.fs.user_stage2_insn_abort_events);
            repeats = repeats.saturating_add(vcpu.fs.user_stage2_insn_abort_repeats);
        }
        Some((events, repeats))
    }

    pub fn with_system_memory_mut<R>(
        &mut self,
        f: impl FnOnce(&mut HelmAddressSpace) -> R,
    ) -> Option<R> {
        let machine = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)?;
        Some(f(machine.sys_mem.as_mut()))
    }

    pub fn with_system_memory<R>(&self, f: impl FnOnce(&HelmAddressSpace) -> R) -> Option<R> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        Some(f(machine.sys_mem.as_ref()))
    }

    pub fn with_a64_state_mut<R>(
        &mut self,
        f: impl FnOnce(&mut Aarch64ArchState) -> R,
    ) -> Option<R> {
        let state = self.aarch64_state_mut_for_current_context()?;
        Some(f(state))
    }

    pub fn with_rv64_state_mut<R>(
        &mut self,
        f: impl FnOnce(&mut session::RiscvCore) -> R,
    ) -> Option<R> {
        let state = self.session.riscv_mut()?;
        Some(f(state))
    }

    pub fn install_test_aarch64_system_board(
        &mut self,
        sys_mem: HelmAddressSpace,
    ) -> Result<(), &'static str> {
        let board = build_single_vcpu_aarch64_system_board(
            sys_mem,
            crate::platform::arm_virt::ArmVirtDevices {
                gicd_idx: 0,
                gicc_idx: 0,
                uart_idx: 0,
                fw_cfg_idx: 0,
                rtc_idx: None,
                secure_uart_idx: None,
                smmu_idx: None,
            },
            Vec::new(),
            QuirkSet::default(),
            None,
            None,
        );
        self.install_built_system(BuiltSystem::Aarch64(BuiltAarch64System { board }))
    }

    pub fn install_aarch64_system_board_v2(
        &mut self,
        sys_mem: HelmAddressSpace,
        devs: crate::platform::arm_virt::ArmVirtDevices,
        irq_lines: Vec<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        gic_state: Arc<Mutex<GicSharedState>>,
    ) -> Result<(), &'static str> {
        let board = build_single_vcpu_aarch64_system_board(
            sys_mem,
            devs,
            irq_lines,
            QuirkSet::default(),
            Some(HelmGic::V2(gic_state.clone())),
            Some(arm_virt::build_arm_virt_gicv2_pci_msi_emitter(gic_state)),
        );
        self.install_built_system(BuiltSystem::Aarch64(BuiltAarch64System { board }))
    }

    pub fn install_arm_virt_board(
        &mut self,
        mem_mib: usize,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
        uart_backend: Box<dyn CharBackend>,
    ) -> Result<(), &'static str> {
        let built = arm_virt::build_arm_virt_system(mem_mib, num_cpus, gic_version, uart_backend);
        self.install_built_system(built)
    }

    pub(crate) fn install_built_system(&mut self, built: BuiltSystem) -> Result<(), &'static str> {
        match built {
            BuiltSystem::Aarch64(BuiltAarch64System { board }) => {
                if self.isa != Isa::AArch64 {
                    return Err("AArch64 system board helper requires AArch64 engine");
                }

                self.session
                    .replace_primary(HelmCore::Aarch64(Aarch64Core::System(board)));
                self.mode = ExecMode::System;
                self.active_fs_vcpu = 0;
                self.symbols.clear();

                if let Some(machine) = self.session.aarch64().and_then(Aarch64Core::machine) {
                    for idx in 0..machine.vcpus.len() {
                        self.plugins.fire_vcpu_init(idx);
                    }
                }

                // Every board-install path funnels through here, so this is
                // the one place that reliably starts the console receive poll
                // whichever loader built the board.
                self.register_arm_virt_uart_rx_poll();
            }
        }
        Ok(())
    }
}
