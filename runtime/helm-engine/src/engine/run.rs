//! The `run` entry points and the AArch64 step loops.

use super::{next_timer_countdown, HelmEngine};
use crate::aarch64_decode_cache::DecodedAarch64Insn;
use crate::instrumented_mem::InstrumentedMem;
use crate::platform::arm_virt;
use crate::session::{Aarch64Core, HelmGic, RunStep};
use crate::timing_mem::{aarch64_timing_info_for, estimate_timing_mem_access};
use crate::{dispatch, fs, ExecMode, Isa, StopReason, IRQ_POLL_INTERVAL};
use helm_arch::{aarch64_execute, DecodeError};
use helm_core::{HartException, MemInterface};
use helm_probe::{probe, BranchEvent, CpuStepEvent, MemAccessEvent};
use helm_timing::TimingModel;

#[cfg(feature = "jit")]
use helm_arch::aarch64::mmu;

impl<T: TimingModel> HelmEngine<T> {
    #[inline(always)]
    pub(crate) fn idealized_fast_run_eligible(&self) -> bool {
        let caps = T::model_caps();
        caps.idealized_fast_run
            && !helm_diag::is_monitor_active()
            && self.events.is_empty()
            && !self.probes.any_active()
            && !self.plugins.has_any_callbacks()
    }

    pub(crate) fn run_idealized_fast(&mut self, max_insns: u64) -> StopReason {
        for _ in 0..max_insns {
            helm_probe::update_probe_runtime_id(self.current_probe_runtime_id());
            let result = match self.session.active_isa().unwrap_or(self.isa) {
                Isa::RiscV => self.step_riscv(),
                Isa::AArch64 => {
                    if self.active_mode() == ExecMode::System {
                        self.step_aarch64_system()
                    } else {
                        self.step_aarch64()
                    }
                }
                Isa::AArch32 => {
                    self.sync_events_to_timing();
                    return StopReason::Unsupported;
                }
            };

            match result {
                Ok(()) => {
                    self.insns_retired += 1;
                    self.cpu_stats_active().committed_insns.inc();
                    self.session.on_progress(RunStep::RetiredInstruction);
                }
                Err(exc) => {
                    let stop = self.handle_exception(exc);
                    let exit_code = self
                        .session
                        .aarch64()
                        .and_then(Aarch64Core::handler)
                        .and_then(|h| h.should_exit.then_some(h.exit_code));
                    if let Some(code) = exit_code {
                        self.sync_events_to_timing();
                        return StopReason::Exit { code };
                    }
                    match stop {
                        StopReason::Quantum => {
                            self.insns_retired += 1;
                            self.cpu_stats_active().committed_insns.inc();
                            self.session.on_progress(RunStep::YieldedQuantum);
                        }
                        ref s @ StopReason::Exit { .. } | ref s @ StopReason::Exception(_) => {
                            self.sync_events_to_timing();
                            self.plugins.fire_vcpu_exit(0);
                            return s.clone();
                        }
                        other => {
                            self.sync_events_to_timing();
                            return other;
                        }
                    }
                }
            }
        }

        self.sync_events_to_timing();
        StopReason::Quantum
    }

    /// Run up to `max_insns` instructions. Returns the reason for stopping.
    pub fn run(&mut self, max_insns: u64) -> StopReason {
        #[cfg(feature = "jit")]
        debug_assert!(
            !self.jit_fs_flat_dirty,
            "interpreter entered while the FS JIT's flat image is not written back"
        );
        if self.idealized_fast_run_eligible() {
            return self.run_idealized_fast(max_insns);
        }

        for _ in 0..max_insns {
            if helm_diag::is_monitor_active() {
                helm_diag::update_sim_ctx(self.insns_retired, 1_000_000_000);
            }
            helm_probe::update_probe_runtime_id(self.current_probe_runtime_id());
            let result = match self.session.active_isa().unwrap_or(self.isa) {
                Isa::RiscV => self.step_riscv(),
                Isa::AArch64 => {
                    if self.active_mode() == ExecMode::System {
                        self.step_aarch64_system()
                    } else {
                        self.step_aarch64()
                    }
                }
                Isa::AArch32 => return StopReason::Unsupported,
            };
            match result {
                Ok(()) => {
                    self.insns_retired += 1;
                    self.cpu_stats_active().committed_insns.inc();
                    self.session.on_progress(RunStep::RetiredInstruction);
                    self.maybe_log_fs_smp_progress();
                    // Only update probe insn count when probe subscribers exist.
                    // In release builds probe!() is zero-sized; this guard also
                    // eliminates the thread-local write on the common no-probe path.
                    if self.probes.any_active() {
                        helm_probe::update_probe_insn_count(self.insns_retired);
                    }
                    // Update sim-trace context only when a MonitorSink is active.
                    if helm_diag::is_monitor_active() {
                        helm_diag::update_sim_ctx(self.insns_retired, 1_000_000_000);
                    }
                    if self.plugins.has_any_callbacks() && self.plugins.has_timer_callbacks() {
                        self.plugins.fire_timer(0, self.insns_retired);
                    }
                    self.advance_timing_boundary();
                }
                Err(exc) => {
                    let stop = self.handle_exception(exc);
                    // Check if AArch64 handler requested exit
                    if let Some(h) = self.session.aarch64().and_then(Aarch64Core::handler) {
                        if h.should_exit {
                            return StopReason::Exit { code: h.exit_code };
                        }
                    }
                    match stop {
                        // Syscall handled OK — count it and keep running.
                        StopReason::Quantum => {
                            self.insns_retired += 1;
                            self.cpu_stats_active().committed_insns.inc();
                            self.session.on_progress(RunStep::YieldedQuantum);
                            self.maybe_log_fs_smp_progress();
                            if helm_diag::is_monitor_active() {
                                helm_diag::update_sim_ctx(self.insns_retired, 1_000_000_000);
                            }
                            self.advance_timing_boundary();
                        }
                        ref s @ StopReason::Exit { .. } | ref s @ StopReason::Exception(_) => {
                            self.plugins.fire_vcpu_exit(0);
                            return s.clone();
                        }
                        other => return other,
                    }
                }
            }
        }
        StopReason::Quantum
    }

    /// Single-step one AArch64 instruction via decode() → execute().
    pub(crate) fn step_aarch64(&mut self) -> Result<(), HartException> {
        let pc = self
            .session
            .aarch64()
            .and_then(Aarch64Core::state)
            .ok_or(HartException::Unsupported)?
            .pc;

        probe!(
            self.probes.pre_step,
            CpuStepEvent {
                pc,
                raw: 0,
                insn_class: helm_probe::InsnClass::Unknown,
                is_stub: false,
            }
        );

        // 1. Fetch
        let raw = self
            .memory
            .fetch32(pc)
            .map_err(|_| HartException::InstructionAccessFault { addr: pc })?;

        // 2. Decode (cache lookup avoids redundant decode; copy is ~80 bytes but
        // returning a reference conflicts with later &mut self borrows).
        let decoded = if let Some(decoded) = self.aarch64_decode_cache.lookup(pc, raw) {
            decoded
        } else {
            let decoded = match DecodedAarch64Insn::decode(raw, pc) {
                Ok(decoded) => decoded,
                Err(DecodeError::Unknown { raw, pc }) => {
                    return Err(HartException::IllegalInstruction { pc, raw });
                }
                Err(DecodeError::Unimplemented) => {
                    self.note_unimplemented_instruction(pc, raw, "DecodeUnimplemented");
                    return Err(HartException::Unsupported);
                }
            };
            self.aarch64_decode_cache.insert(pc, decoded);
            decoded
        };

        // 3. Execute — instrument memory when timing or observers need access records.
        let use_mem_instrumentation = self.plugins.has_mem_callbacks()
            || self.probes.mem.has_listeners()
            || (T::model_caps().needs_mem_access_timing && decoded.records_mem_access);
        let pc_written;

        if use_mem_instrumentation {
            // Destructure to satisfy borrow checker: borrow AArch64 runtime and memory separately.
            let HelmEngine {
                ref mut session,
                ref mut memory,
                ref mut timing,
                ref mut timing_mem_model,
                ref plugins,
                ref probes,
                ..
            } = *self;
            let a64 = session
                .aarch64_mut()
                .and_then(Aarch64Core::state_mut)
                .ok_or(HartException::Unsupported)?;
            let mut imem = InstrumentedMem::new(memory);
            let exec_result = aarch64_execute(&decoded.insn, a64, &mut imem, Some(probes));
            for rec in imem.recorded() {
                timing.on_mem_access(&estimate_timing_mem_access(
                    timing_mem_model,
                    rec.vaddr,
                    rec.size as usize,
                    rec.is_store,
                    rec.is_atomic,
                ));
                plugins.fire_mem_access(
                    0,
                    &helm_plugin::runtime::MemInfo {
                        pc,
                        raw,
                        opcode_name: decoded.opcode_name,
                        class: decoded.class,
                        vaddr: rec.vaddr,
                        paddr: rec.vaddr,
                        size: rec.size,
                        is_store: rec.is_store,
                        is_atomic: rec.is_atomic,
                        value_before: rec.value_before,
                        value_after: rec.value_after,
                    },
                );
            }
            for rec in imem.recorded() {
                probe!(
                    probes.mem,
                    MemAccessEvent {
                        addr: rec.vaddr,
                        size: rec.size,
                        is_store: rec.is_store,
                        pc,
                    }
                );
            }
            pc_written = exec_result?;
            if !pc_written {
                a64.pc = a64.pc.wrapping_add(4);
            }
        } else {
            let a64 = self
                .session
                .aarch64_mut()
                .and_then(Aarch64Core::state_mut)
                .ok_or(HartException::Unsupported)?;
            pc_written = dispatch::dispatch(&decoded.insn, a64, &mut self.memory)?;
            if !pc_written {
                a64.pc = a64.pc.wrapping_add(4);
            }
        }

        // Probe: post-step
        probe!(
            self.probes.post_step,
            CpuStepEvent {
                pc,
                raw,
                insn_class: decoded.probe_class,
                is_stub: decoded.is_stub,
            }
        );

        // Probe: branch
        if decoded.is_branch {
            let target = self
                .session
                .aarch64()
                .and_then(Aarch64Core::state)
                .map(|s| s.pc)
                .unwrap_or(pc.wrapping_add(4));
            probe!(
                self.probes.branch,
                BranchEvent {
                    pc,
                    target,
                    taken: pc_written,
                    kind: decoded.probe_branch_kind,
                }
            );
            // Stats: branch resolution counters. Interior-mutable
            // PerfCounter so this is a single relaxed fetch_add on
            // the hot path (and a no-op when `helm-stats/stats` is
            // off).
            if pc_written {
                self.cpu_stats_active().branch_taken.inc();
            } else {
                self.cpu_stats_active().branch_not_taken.inc();
            }
            let predicted = decoded.predict_branch(pc, target);
            if predicted != pc_written {
                self.cpu_stats_active().branch_mispredict.inc();
            }
            self.timing
                .on_branch(pc_written, decoded.predict_branch(pc, target));
        }

        // 4. Timing
        let tinfo = aarch64_timing_info_for::<T>(&decoded, pc);
        self.timing.on_insn(&tinfo);

        // 5. Plugin callbacks
        if decoded.is_stub {
            self.note_unimplemented_instruction(pc, raw, decoded.opcode_name);
        }
        if self.plugins.has_insn_callbacks() {
            self.plugins.fire_insn_exec(
                0,
                &helm_plugin::runtime::PluginInsnInfo {
                    pc,
                    raw,
                    size: 4,
                    class: decoded.class,
                    opcode_name: decoded.opcode_name,
                    is_stub: decoded.is_stub,
                    context: if let Some(a) = self.session.aarch64().and_then(Aarch64Core::state) {
                        helm_plugin::runtime::ArchContext::Aarch64 {
                            x: a.x,
                            sp: a.sp,
                            pc: a.pc,
                            nzcv: a.nzcv,
                            current_el: a.current_el,
                            tpidrro_el0: a.tpidrro_el0,
                        }
                    } else {
                        helm_plugin::runtime::ArchContext::None
                    },
                },
            );
        }

        // 6. Branch callback
        if self.plugins.has_branch_callbacks() && decoded.is_branch {
            let target = self
                .session
                .aarch64()
                .and_then(Aarch64Core::state)
                .ok_or(HartException::Unsupported)?
                .pc;
            self.plugins.fire_branch(
                0,
                &helm_plugin::runtime::BranchInfo {
                    pc,
                    target,
                    taken: pc_written,
                    kind: decoded.plugin_branch_kind,
                },
            );
        }

        Ok(())
    }

    pub(crate) fn step_aarch64_system(&mut self) -> Result<(), HartException> {
        let HelmEngine {
            ref mut session,
            ref mut timing,
            ref probes,
            ref plugins,
            ref mut active_fs_vcpu,
            ..
        } = *self;
        let machine = session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .ok_or(HartException::Unsupported)?;
        let mut idle_fast_forward_to = None;
        let vcpu_idx = match Self::pick_next_fs_vcpu(machine) {
            Some(idx) => idx,
            None => {
                // Every vCPU is WFI-idle with no IRQ pending: the only thing
                // that can happen next is a timer. Move time to the earliest
                // deadline of any vCPU, then re-check if any became runnable.
                let target = Self::jump_to_next_deadline(machine);
                match Self::pick_next_fs_vcpu(machine) {
                    Some(idx) => {
                        idle_fast_forward_to = target;
                        idx
                    }
                    None => {
                        if let Some(target) = target {
                            timing.advance_to(target);
                        }
                        return Err(HartException::WaitForInterrupt);
                    }
                }
            }
        };
        Self::activate_fs_vcpu(machine, active_fs_vcpu, vcpu_idx);

        // Physical timer (PPI 30, INTID 30) — level-triggered signal.
        // Dynamic countdown: recomputed from the nearest deadline of any vCPU
        // after each check. The idle vCPUs are checked too: they no longer
        // move the counter themselves, so only this check wakes them (#84).
        self.timer_countdown -= 1;
        if self.timer_countdown == 0 {
            self.timer_countdown = Self::inject_all_timers(machine);
        }
        let (a64, fs_state) = {
            let vcpu = &mut machine.vcpus[vcpu_idx];
            (&mut vcpu.arch, &mut vcpu.fs)
        };
        let tick_before = fs_state.tick;

        // Sync irq_pending from the GIC IRQ line (level-triggered, not edge).
        // Polled every IRQ_POLL_INTERVAL instructions instead of every instruction to avoid
        // the AtomicBool load overhead on the critical path. IRQ latency is at
        // most IRQ_POLL_INTERVAL instructions, which is acceptable for the
        // current functional FS boot model.
        //
        // Critical: ASSIGN (not OR) so irq_pending tracks the line exactly.
        // When the kernel reads GICC_IAR the line drops; on the next poll
        // irq_pending becomes false, preventing spurious re-interrupts after ERET.
        self.irq_poll_countdown -= 1;
        if self.irq_poll_countdown == 0 {
            self.irq_poll_countdown = IRQ_POLL_INTERVAL;
            fs_state.irq_pending = machine
                .irq_lines
                .get(vcpu_idx)
                .map_or(false, |l| l.load(std::sync::atomic::Ordering::Relaxed));
        }

        let result = fs::step_aarch64_fs(
            a64,
            &mut machine.sys_mem,
            fs_state,
            timing,
            probes,
            plugins,
            vcpu_idx,
            match machine.gic.as_ref() {
                Some(HelmGic::V3(shared)) => Some(shared),
                _ => None,
            },
            machine.pci_msi.as_ref(),
        );

        // The step advanced this vCPU's own view; fold that into the board's
        // counter and take the shared value back (#84).
        let own_ticks = fs_state.tick.saturating_sub(tick_before);
        Self::advance_shared_clock(machine, vcpu_idx, 1, own_ticks);
        let (a64, fs_state) = {
            let vcpu = &mut machine.vcpus[vcpu_idx];
            (&mut vcpu.arch, &mut vcpu.fs)
        };

        // Timer interrupts are level-sensitive: a write that disables an
        // expired timer drops its interrupt at once. Left to the periodic check
        // above, the stale interrupt would still be taken (#79). The vGIC
        // maintenance interrupt is level-sensitive too: a guest's EOI must reach
        // the hypervisor before the guest can leave for another reason (#87).
        let timer_written = std::mem::take(&mut a64.timer_written);
        if timer_written {
            self.timer_countdown = self
                .timer_countdown
                .min(next_timer_countdown(a64, fs_state));
        }
        if std::mem::take(&mut a64.vgic_written) || timer_written {
            arm_virt::inject_timers_for_vcpu(
                a64,
                fs_state,
                machine.gic.as_ref(),
                &mut machine.sys_mem,
                vcpu_idx,
            );
        }

        // TLBI broadcast: if this vCPU issued a TLB invalidate, flush all
        // other vCPUs' TLBs. ARM TLBI instructions are broadcast (IS=Inner
        // Shareable) in SMP kernels. Without this, other CPUs use stale
        // translations after page table modifications, causing memory corruption.
        let needs_tlbi_broadcast = a64.tlb_flush_broadcast;
        a64.tlb_flush_broadcast = false;

        // `IC`: translate the address now, while the address space is still the
        // one that issued the instruction. Taken even when there is no JIT
        // cache, so the request cannot pile up behind a later enable.
        let icache_flush = a64.icache_flush.take();
        #[cfg(feature = "jit")]
        if let Some(flush) = icache_flush {
            use helm_arch::aarch64::IcacheFlush;
            if let Some(cache) = &mut self.jit_cache {
                let dropped = match flush {
                    IcacheFlush::Va(va) => {
                        let mmu_cfg = mmu::MmuConfig::from_arch(a64);
                        let pa = if mmu_cfg.mmu_enabled() {
                            mmu::translate_cfg(
                                &mmu_cfg,
                                va,
                                mmu::MmuAccess::Read,
                                machine.sys_mem.as_mut(),
                                Some(&mut fs_state.tlb),
                            )
                            .ok()
                        } else {
                            Some(va)
                        };
                        match pa {
                            Some(pa) => cache.invalidate_page(pa >> 12),
                            None => {
                                cache.flush();
                                1
                            }
                        }
                    }
                    IcacheFlush::All => {
                        cache.flush();
                        1
                    }
                };
                if dropped > 0 {
                    if let Some(traces) = &mut self.jit_trace_cache {
                        let _ = traces.invalidate_for_event_with_stats(
                            helm_jit::trace::exit::TraceInvalidationEvent::CodePatch,
                            &self.jit_stats,
                        );
                    }
                }
            }
        }
        #[cfg(not(feature = "jit"))]
        let _ = icache_flush;

        // WFI: mark this vCPU idle so pick_next_fs_vcpu skips it until an
        // interrupt is pending. If it was the last one that could run, nothing
        // can happen before the next timer deadline: move time there now so the
        // wake-up does not wait for instructions that will never come. With
        // other vCPUs running, time stays with them (#84).
        if matches!(result, Err(helm_core::HartException::WaitForInterrupt)) {
            machine.vcpus[vcpu_idx].fs.wfi_idle = true;
            if Self::others_all_idle(machine, vcpu_idx) {
                if let Some(target) = Self::jump_to_next_deadline(machine) {
                    idle_fast_forward_to = Some(target);
                }
            } else {
                let vcpu = &mut machine.vcpus[vcpu_idx];
                arm_virt::inject_timers_for_vcpu(
                    &mut vcpu.arch,
                    &mut vcpu.fs,
                    machine.gic.as_ref(),
                    &mut machine.sys_mem,
                    vcpu_idx,
                );
            }
        }
        if let Some(target_tick) = idle_fast_forward_to {
            timing.advance_to(target_tick);
        }
        // Broadcast TLBI after a64/fs_state borrows are no longer needed.
        // Also flush other vCPUs' decode caches: code patching (alternatives,
        // modules) writes new instructions then issues TLBI+ISB. Without
        // flushing, other vCPUs execute stale cached decodes for patched PAs.
        if needs_tlbi_broadcast {
            for i in 0..machine.vcpus.len() {
                if i != vcpu_idx {
                    machine.vcpus[i].fs.tlb.flush();
                    machine.vcpus[i].fs.decode_cache.flush();
                }
            }
            #[cfg(feature = "jit")]
            if let Some(cache) = &mut self.jit_trace_cache {
                let _ = cache.invalidate_for_event_with_stats(
                    helm_jit::trace::exit::TraceInvalidationEvent::CodePatch,
                    &self.jit_stats,
                );
            }
        }
        match result {
            Err(HartException::PsciCall {
                conduit,
                function,
                arg1,
                arg2,
                arg3,
            }) => Self::handle_fs_psci_call(machine, vcpu_idx, conduit, function, arg1, arg2, arg3),
            other => other,
        }
    }
}
