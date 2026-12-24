use super::is_lone_fs_sysreg;
#[cfg(test)]
use super::FS_JIT_CONTEXT_REBUILDS;
use crate::session::Aarch64Core;
use crate::ExecMode;
use crate::HelmEngine;
use crate::Isa;
use crate::StopReason;
use helm_core::HartException;
use helm_jit::block::EXIT_BUDGET;
use helm_jit::block::EXIT_EL_CHANGE;
use helm_jit::block::EXIT_END_OF_BLOCK;
use helm_jit::block::EXIT_EXCEPTION;
use helm_jit::block::EXIT_EXIT;
use helm_jit::block::EXIT_PSCI;
use helm_jit::block::EXIT_SYSCALL;
use helm_jit::block::EXIT_WFI;
use helm_jit::regs;
use helm_jit::runtime::dispatch_trace;
use helm_jit::runtime::ensure_aarch64_jit_runtime_state;
use helm_jit::runtime::execute_cache_hit;
use helm_jit::runtime::handoff_to_interpreter;
use helm_jit::runtime::probe_block_cache;
use helm_jit::runtime::resolve_aarch64_compile_miss;
use helm_jit::runtime::resolve_rejected_start;
use helm_jit::runtime::Aarch64JitBackendMode;
use helm_jit::runtime::Aarch64JitBackendPolicy;
use helm_jit::runtime::BlockCacheProbe;
use helm_jit::runtime::CompileMissResolution;
use helm_jit::runtime::TraceDispatch;
use helm_probe::probe;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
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
            self.prefetch_next_dispatch(last_key, flat_regs[regs::REG_PC]);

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
            // Start loading the lines of the dispatch after this one before
            // the work in between runs (#126): a block most often leaves at
            // its fall-through end -- the end of a block cut short in front
            // of an instruction only the interpreter runs -- and an
            // interpreted start goes on to the next instruction.
            match &probe {
                BlockCacheProbe::Hit(hit) => self.prefetch_next_dispatch(
                    Some(key),
                    pc.wrapping_add(4 * u64::from(hit.insn_count())),
                ),
                BlockCacheProbe::Rejected(_) => {
                    self.prefetch_next_dispatch(Some(key), pc.wrapping_add(4));
                }
                BlockCacheProbe::Miss => {}
            }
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

                    // The next PC is known now: start loading its probe's
                    // cache lines before the bookkeeping below runs, so that
                    // they arrive before the next dispatch reads them (#126).
                    self.prefetch_next_dispatch(last_key, flat_regs[regs::REG_PC]);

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
}
