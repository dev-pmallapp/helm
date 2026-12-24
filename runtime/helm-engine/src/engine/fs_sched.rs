//! Full-system vCPU scheduling: PSCI, WFI wake, deadlines and shared clock.

use super::{next_timer_countdown, HelmEngine};
use crate::platform::arm_virt;
use crate::session::{Aarch64Core, HelmBoard, HelmGic};
use crate::{session, ExecMode, TIMER_CHECK_MAX};
use helm_core::HartException;
use helm_diag::sim_info;
use helm_platform::{BoardQuirk, QuirkKey};
use helm_timing::TimingModel;

impl<T: TimingModel> HelmEngine<T> {
    #[cfg(feature = "jit")]
    pub(crate) fn invalidate_jit_traces(
        &mut self,
        event: helm_jit::trace::exit::TraceInvalidationEvent,
    ) {
        if let Some(cache) = &mut self.jit_trace_cache {
            let _ = cache.invalidate_for_event_with_stats(event, &self.jit_stats);
        }
    }

    pub(crate) fn online_fs_cpus(machine: &HelmBoard) -> Vec<usize> {
        machine
            .vcpus
            .iter()
            .enumerate()
            .filter_map(|(idx, vcpu)| vcpu.powered_on.then_some(idx))
            .collect()
    }

    /// Whether an interrupt is pending for a vCPU idle in WFI: physical or
    /// virtual, masked or not.
    pub(crate) fn wfi_wake_pending(vcpu: &session::HelmVcpu) -> bool {
        vcpu.fs.irq_pending || helm_arch::aarch64::vgic::virtual_irq_pending(&vcpu.arch)
    }

    /// The vCPU to run next, round robin over those that can run, after
    /// syncing every vCPU's IRQ line and waking the WFI-idle ones it wakes.
    ///
    /// This runs before every FS JIT dispatch and every interpreter FS step
    /// -- 1.34 times per dispatch on an idle L4Re guest -- so a board with one
    /// vCPU, which has nothing to choose, takes a straight-line path inlined
    /// into the caller with exactly the round robin's result and side
    /// effects (#127).
    #[inline]
    pub(crate) fn pick_next_fs_vcpu(machine: &mut HelmBoard) -> Option<usize> {
        if let [vcpu] = machine.vcpus.as_mut_slice() {
            vcpu.fs.irq_pending = machine
                .irq_lines
                .first()
                .is_some_and(|l| l.load(std::sync::atomic::Ordering::Relaxed));
            vcpu.fs.sample_gic_virq(&mut vcpu.arch);
            if vcpu.fs.wfi_idle && Self::wfi_wake_pending(vcpu) {
                vcpu.fs.wfi_idle = false;
            }
            machine.running = 1;
            let picked = vcpu.powered_on && !vcpu.fs.wfi_idle;
            if picked {
                machine.next_vcpu = 0;
            }
            return picked.then_some(0);
        }
        Self::pick_next_fs_vcpu_round_robin(machine)
    }

    #[inline(never)]
    pub(crate) fn pick_next_fs_vcpu_round_robin(machine: &mut HelmBoard) -> Option<usize> {
        if machine.vcpus.is_empty() {
            return None;
        }
        // Sync IRQ lines for ALL vCPUs at each context switch. This ensures
        // SGIs/IPIs are visible within one scheduling round (1 instruction
        // per vCPU) rather than waiting up to IRQ_POLL_INTERVAL instructions.
        // AtomicBool::load is cheap and SMP correctness requires prompt delivery.
        let mut runnable = 0;
        for i in 0..machine.vcpus.len() {
            machine.vcpus[i].fs.irq_pending = machine
                .irq_lines
                .get(i)
                .map_or(false, |l| l.load(std::sync::atomic::Ordering::Relaxed));
            let vcpu = &mut machine.vcpus[i];
            vcpu.fs.sample_gic_virq(&mut vcpu.arch);
            // Auto-wake WFI-idle vCPUs when an IRQ arrives. A pending
            // interrupt ends WFI even when PSTATE.I masks it.
            if machine.vcpus[i].fs.wfi_idle && Self::wfi_wake_pending(&machine.vcpus[i]) {
                machine.vcpus[i].fs.wfi_idle = false;
            }
            runnable += u64::from(machine.vcpus[i].powered_on && !machine.vcpus[i].fs.wfi_idle);
        }
        // The shared counter moves at the pace of the vCPUs that can run (#84).
        machine.running = runnable.max(1);
        let start = machine.next_vcpu % machine.vcpus.len();
        // First pass: skip CPUs that are powered off or idle in WFI
        // (no interrupt pending). This prevents idle secondaries from
        // starving the boot CPU of instruction quanta.
        for off in 0..machine.vcpus.len() {
            let idx = (start + off) % machine.vcpus.len();
            let vcpu = &machine.vcpus[idx];
            if vcpu.powered_on && !(vcpu.fs.wfi_idle && !Self::wfi_wake_pending(vcpu)) {
                machine.next_vcpu = (idx + 1) % machine.vcpus.len();
                return Some(idx);
            }
        }
        // All powered-on CPUs are WFI-idle. Return None so the engine
        // yields the quantum; the outer loop will re-poll IRQ lines.
        None
    }

    pub(crate) fn handle_fs_psci_call(
        machine: &mut HelmBoard,
        vcpu_idx: usize,
        conduit: &str,
        function: u32,
        arg1: u64,
        arg2: u64,
        arg3: u64,
    ) -> Result<(), HartException> {
        let caller = &machine.vcpus[vcpu_idx].arch;
        let current_sp = caller.current_sp();
        let current_el = caller.current_el.max(1);
        let current_mpidr = caller.mpidr_el1;
        let current_pc = caller.pc;
        let target_idx = machine
            .vcpus
            .iter()
            .position(|cpu| cpu.arch.mpidr_el1 == arg1)
            .or_else(|| {
                machine
                    .vcpus
                    .iter()
                    .position(|cpu| (cpu.arch.mpidr_el1 & 0xFF_FFFF) == (arg1 & 0xFF_FFFF))
            });
        let result: i64 = match function {
            0x8400_0000 => 0x0001_0001,
            0x8400_0001 => 0,
            0x8400_0002 => {
                machine.vcpus[vcpu_idx].powered_on = false;
                sim_info!(
                    component = "aarch64-fs-smp",
                    pc = current_pc,
                    "PSCI CPU_OFF: cpu{} mpidr={:#x}",
                    vcpu_idx,
                    current_mpidr
                );
                0
            }
            0x8400_0006 => 2,
            0x8400_000a => match arg1 as u32 {
                0x8400_0000 | 0x8400_0001 | 0x8400_0002 | 0x8400_0003 | 0x8400_0006
                | 0x8400_0008 | 0x8400_0009 | 0x8400_000a => 0,
                _ => -1,
            },
            0x8400_0003 | 0xc400_0003 => match target_idx {
                Some(target_idx) => {
                    if machine.vcpus[target_idx].powered_on {
                        sim_info!(
                            component = "aarch64-fs-smp",
                            pc = current_pc,
                            "PSCI CPU_ON rejected: src_cpu{} mpidr={:#x} target_cpu{} target_mpidr={:#x} already_on",
                            vcpu_idx,
                            current_mpidr,
                            target_idx,
                            machine.vcpus[target_idx].arch.mpidr_el1
                        );
                        -4
                    } else {
                        let target_mpidr;
                        let psci_via_engine =
                            machine.has_quirk(QuirkKey::Board(BoardQuirk::PsciViaEngine));
                        {
                            let target = &mut machine.vcpus[target_idx];
                            target.arch.pc = arg2;
                            target.arch.x = [0; 31];
                            target.arch.x[0] = arg3;
                            target.arch.sp = 0;
                            let target_sp =
                                current_sp.wrapping_sub(((target_idx + 1) as u64) * 0x10000);
                            target.arch.sp_el1 = 0;
                            target.arch.sp_el2 = 0;
                            match current_el {
                                2 => {
                                    target.arch.sp_el2 = target_sp;
                                    target.arch.sctlr_el2 = 0x0000_0800;
                                    target.arch.id_aa64pfr0_el1 =
                                        (target.arch.id_aa64pfr0_el1 & !0xF00) | 0x100;
                                }
                                _ => {
                                    target.arch.sp_el1 = target_sp;
                                    target.arch.sctlr_el1 = 0x0000_0800;
                                }
                            }
                            target.arch.current_el = current_el;
                            target.arch.spsel = true;
                            target.arch.daif = 0xF;
                            target.arch.psci_via_engine = psci_via_engine;
                            target.powered_on = true;
                            target_mpidr = target.arch.mpidr_el1;
                            // Its counter view is refreshed when it is scheduled;
                            // all vCPUs share the board's counter (#84).
                        }
                        let online = Self::online_fs_cpus(machine);
                        sim_info!(
                            component = "aarch64-fs-smp",
                            pc = current_pc,
                            "PSCI CPU_ON: src_cpu{} mpidr={:#x} -> target_cpu{} target_mpidr={:#x} entry={:#x} ctx={:#x} online={:?}",
                            vcpu_idx,
                            current_mpidr,
                            target_idx,
                            target_mpidr,
                            arg2,
                            arg3,
                            online
                        );
                        0
                    }
                }
                None => {
                    sim_info!(
                        component = "aarch64-fs-smp",
                        pc = current_pc,
                        "PSCI CPU_ON failed: src_cpu{} mpidr={:#x} target_mpidr={:#x} not_found",
                        vcpu_idx,
                        current_mpidr,
                        arg1
                    );
                    -2
                }
            },
            0xc400_0004 => match target_idx {
                Some(target_idx) if !machine.vcpus[target_idx].powered_on => 1,
                Some(_) => 0,
                None => -2,
            },
            0x8400_0008 | 0x8400_0009 => return Err(HartException::Exit { code: 0 }),
            _ => -1,
        };
        let current = &mut machine.vcpus[vcpu_idx];
        current.arch.x[0] = result as u64;
        current.arch.pc = current.arch.pc.wrapping_add(4);
        let _ = conduit;
        Ok(())
    }

    pub(crate) fn maybe_log_fs_smp_progress(&mut self) {
        if self.active_mode() != ExecMode::System || !helm_diag::is_monitor_active() {
            return;
        }
        if self.fs_status_countdown > 1 {
            self.fs_status_countdown -= 1;
            return;
        }
        self.fs_status_countdown = 50_000_000;
        if let Some(machine) = self.session.aarch64().and_then(Aarch64Core::machine) {
            if machine.vcpus.len() <= 1 {
                return;
            }
            let online = Self::online_fs_cpus(machine);
            sim_info!(
                component = "aarch64-fs-smp",
                "progress insns={} online_cpus={:?} next_vcpu={}",
                self.insns_retired,
                online,
                machine.next_vcpu
            );
        }
    }

    /// Make `vcpu_idx` the vCPU that runs next: record it as active, point the
    /// GIC at it and keep the GIC's view of its security state in sync, so
    /// NS/S access control evaluates against the real current world instead of
    /// always treating the CPU as Secure. Clears its WFI idle state, since it
    /// was selected to run. The interpreter and the JIT dispatcher share this.
    pub(crate) fn activate_fs_vcpu(
        machine: &mut HelmBoard,
        active_fs_vcpu: &mut usize,
        vcpu_idx: usize,
    ) {
        if let Some(HelmGic::V2(shared)) = &machine.gic {
            shared.lock().unwrap().set_active_cpu(vcpu_idx);
        }
        *active_fs_vcpu = vcpu_idx;
        let vcpu = &mut machine.vcpus[vcpu_idx];
        let current_is_secure = vcpu.arch.current_el == 3 || (vcpu.arch.scr_el3 & 1 == 0);
        match machine.gic.as_ref() {
            Some(HelmGic::V2(shared)) => shared
                .lock()
                .unwrap()
                .set_current_is_secure(current_is_secure),
            Some(HelmGic::V3(shared)) => shared
                .lock()
                .unwrap()
                .set_current_is_secure(current_is_secure),
            None => {}
        }
        // This CPU was selected to run -- clear WFI idle state.
        machine.vcpus[vcpu_idx].fs.wfi_idle = false;
        machine.refresh_view(vcpu_idx);
    }

    /// Whether every powered-on vCPU except `idx` is asleep in WFI with no
    /// interrupt pending, so that nothing but a timer can make progress.
    pub(crate) fn others_all_idle(machine: &HelmBoard, idx: usize) -> bool {
        machine.vcpus.iter().enumerate().all(|(i, v)| {
            i == idx
                || !v.powered_on
                || (v.fs.wfi_idle
                    && !machine
                        .irq_lines
                        .get(i)
                        .is_some_and(|l| l.load(std::sync::atomic::Ordering::Relaxed))
                    && !helm_arch::aarch64::vgic::virtual_irq_pending(&v.arch))
        })
    }

    /// Inject the timers of every powered-on vCPU, idle ones included, against
    /// the shared counter. Returns the instructions until the nearest deadline.
    pub(crate) fn inject_all_timers(machine: &mut HelmBoard) -> u32 {
        let mut countdown = TIMER_CHECK_MAX;
        for i in 0..machine.vcpus.len() {
            if !machine.vcpus[i].powered_on {
                continue;
            }
            machine.refresh_view(i);
            let vcpu = &mut machine.vcpus[i];
            arm_virt::inject_timers_for_vcpu(
                &mut vcpu.arch,
                &mut vcpu.fs,
                machine.gic.as_ref(),
                &mut machine.sys_mem,
                i,
            );
            countdown = countdown.min(next_timer_countdown(&vcpu.arch, &vcpu.fs));
        }
        countdown
    }

    /// Nobody can run: move the counter to the earliest enabled deadline of any
    /// vCPU and fire what is due. Returns the new counter for the timing model,
    /// or `None` when time did not move.
    ///
    /// A timer that expired since the last periodic check goes first: jumping
    /// ahead before raising its interrupt would deliver it late (#84). One that
    /// the GIC does not signal wakes nobody, so it does not hold time back.
    ///
    /// The schedule of the periodic check stays as it is, so that a board with
    /// one vCPU keeps the timing it had before the counter was shared.
    pub(crate) fn jump_to_next_deadline(machine: &mut HelmBoard) -> Option<u64> {
        let _ = Self::inject_all_timers(machine);
        if machine.overdue_timer_signalled() {
            return None;
        }
        let target = machine.next_deadline()?;
        machine.clock = target;
        machine.clock_rem = 0;
        let _ = Self::inject_all_timers(machine);
        Some(target)
    }

    /// Account a step or block of one vCPU: `insns` instructions, which moved
    /// its own view by `own_ticks`. Scaled time (`tick_scale` > 1) only holds
    /// while no vCPU has a live timer; otherwise each instruction is one tick.
    /// The others are scanned only when the scale is in use.
    pub(crate) fn advance_shared_clock(
        machine: &mut HelmBoard,
        idx: usize,
        insns: u64,
        own_ticks: u64,
    ) {
        let scaled = own_ticks > insns;
        let ticks = if scaled && machine.live_timer_elsewhere(idx) {
            insns
        } else {
            own_ticks
        };
        machine.advance_clock(ticks);
        machine.refresh_view(idx);
    }
}
