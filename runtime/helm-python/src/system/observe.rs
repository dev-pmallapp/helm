use super::*;

#[pymethods]
impl HelmSystem {
    // ── Plugins ──────────────────────────────────────────────────────────────

    /// Install a built-in plugin by name.
    #[pyo3(signature = (name, args=""))]
    fn add_plugin(&mut self, py: Python<'_>, name: &str, args: &str) -> PyResult<()> {
        use helm_engine::helm_plugin::api::{HelmPlugin, HelmPluginArgs};

        warn_deprecated_api(
            py,
            "add_plugin() is deprecated, use system.observe() API instead",
        )?;

        let pargs = HelmPluginArgs::parse(args);
        let sim = self.require_sim()?;
        let reg = sim.plugins_mut();

        let mut plugin: Box<dyn HelmPlugin> = match name {
            "stub-tracer" => Box::new(helm_engine::helm_plugin::builtins::debug::StubTracer::new()),
            "insn-count" => Box::new(helm_engine::helm_plugin::builtins::trace::InsnCount::new()),
            "syscall-trace" => {
                Box::new(helm_engine::helm_plugin::builtins::trace::SyscallTrace::new())
            }
            "hotblocks" => Box::new(helm_engine::helm_plugin::builtins::trace::HotBlocks::new()),
            "howvec" => Box::new(helm_engine::helm_plugin::builtins::trace::HowVec::new()),
            "execlog" => Box::new(helm_engine::helm_plugin::builtins::trace::ExecLog::new()),
            "fault-detect" => {
                Box::new(helm_engine::helm_plugin::builtins::debug::FaultDetect::new())
            }
            "pc-trace" => Box::new(helm_engine::helm_plugin::builtins::debug::PcTrace::new()),
            "hvc-trace" => Box::new(helm_engine::helm_plugin::builtins::debug::HvcTrace::new()),
            "register-dump" => {
                Box::new(helm_engine::helm_plugin::builtins::debug::RegisterDump::new())
            }
            "trace-window-fault" => {
                Box::new(helm_engine::helm_plugin::builtins::debug::TraceWindowFault::new())
            }
            "cache" => Box::new(helm_engine::helm_plugin::builtins::memory::CacheSim::new()),
            "mem-trace" => Box::new(helm_engine::helm_plugin::builtins::memory::MemTrace::new()),
            "branch-trace" => {
                Box::new(helm_engine::helm_plugin::builtins::trace::BranchTrace::new())
            }
            "watchpoint" => Box::new(helm_engine::helm_plugin::builtins::debug::Watchpoint::new()),
            "jit-execlog" | "jit_execlog" => {
                Box::new(helm_engine::helm_plugin::builtins::trace::JitExecLog::new())
            }
            "jit-rejects" | "jit_rejects" => {
                Box::new(helm_engine::helm_plugin::builtins::trace::JitRejects::new())
            }
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown plugin '{other}'"
                )))
            }
        };
        plugin.install(reg, &pargs);
        self.plugins.push(plugin);
        Ok(())
    }

    /// Create an observation session (backward-compat — prefer HelmSpy standalone).
    #[pyo3(signature = (
        cache_l1d_size=None,
        cache_l1d_ways=8,
        cache_l1d_line=64,
        predictor=None,
        predictor_bits=10,
        predictor_table_bits=None,
        start_insn=None,
        end_insn=None,
        filter_pc_start=None,
        filter_pc_end=None,
        filter_addr_start=None,
        filter_addr_end=None,
    ))]
    fn spy(
        slf: Py<Self>,
        py: Python<'_>,
        cache_l1d_size: Option<usize>,
        cache_l1d_ways: usize,
        cache_l1d_line: usize,
        predictor: Option<&str>,
        predictor_bits: u8,
        predictor_table_bits: Option<u8>,
        start_insn: Option<u64>,
        end_insn: Option<u64>,
        filter_pc_start: Option<u64>,
        filter_pc_end: Option<u64>,
        filter_addr_start: Option<u64>,
        filter_addr_end: Option<u64>,
    ) -> PyResult<HelmSpy> {
        warn_deprecated_api(
            py,
            "spy() is deprecated, use helm.HelmSpy(system, ...) or system.observe() instead",
        )?;
        let mut system = slf.borrow_mut(py);
        let sim = system.require_sim()?;
        crate::spy::build_spy_session(
            sim,
            cache_l1d_size,
            cache_l1d_ways,
            cache_l1d_line,
            predictor,
            predictor_bits,
            predictor_table_bits,
            start_insn,
            end_insn,
            filter_pc_start,
            filter_pc_end,
            filter_addr_start,
            filter_addr_end,
            Some(slf.clone_ref(py)),
        )
    }

    // ── Ergonomic tracing API ────────────────────────────────────────────────

    /// Legacy plugin-backed tracing helper. Prefer `HelmSpy` / `observe()`.
    #[pyo3(signature = (*, insn_count=None, pc=None, symbol=None, events=None, max=None, writes_only=false))]
    fn trace_after(
        &mut self,
        py: Python<'_>,
        insn_count: Option<u64>,
        pc: Option<u64>,
        symbol: Option<&str>,
        events: Option<Vec<String>>,
        max: Option<usize>,
        writes_only: bool,
    ) -> PyResult<()> {
        warn_deprecated_api(
            py,
            "trace_after() is deprecated legacy plugin instrumentation; prefer helm.HelmSpy(system, ...) or system.observe() for observation",
        )?;
        let sim = self.require_sim()?;

        let trigger_pc = match (insn_count, pc, symbol) {
            (Some(_), None, None) => None,
            (None, Some(addr), None) => Some(addr),
            (None, None, Some(sym)) => {
                let addr = sim.resolve_symbol(sym).ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(format!("symbol '{sym}' not found"))
                })?;
                Some(addr)
            }
            _ => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "exactly one of insn_count, pc, or symbol must be specified",
                ))
            }
        };

        let events = events.unwrap_or_else(|| vec!["all".into()]);
        let want_mem = events.iter().any(|e| e == "mem" || e == "all");
        let want_branch = events.iter().any(|e| e == "branch" || e == "all");
        let want_insn = events.iter().any(|e| e == "insn" || e == "all");

        let active = Arc::new(AtomicBool::new(false));
        let max_events = max.unwrap_or(usize::MAX);

        let reg = sim.plugins_mut();

        if let Some(threshold) = insn_count {
            let flag = Arc::clone(&active);
            reg.on_timer(
                1,
                Box::new(move |_vcpu, count| {
                    if count >= threshold && !flag.load(Ordering::Relaxed) {
                        flag.store(true, Ordering::Relaxed);
                        eprintln!("[trace_after] activated at insn_count={count}");
                    }
                }),
            );
        } else if let Some(addr) = trigger_pc {
            let flag = Arc::clone(&active);
            reg.on_insn_exec(Box::new(move |_vcpu, insn| {
                if insn.pc == addr && !flag.load(Ordering::Relaxed) {
                    flag.store(true, Ordering::Relaxed);
                    eprintln!("[trace_after] activated at pc={:#x}", insn.pc);
                }
            }));
        }

        if want_mem {
            let flag = Arc::clone(&active);
            let counter = Arc::new(AtomicU64::new(0));
            let max_e = max_events as u64;
            let filter = if writes_only {
                helm_engine::helm_plugin::runtime::MemFilter::WritesOnly
            } else {
                helm_engine::helm_plugin::runtime::MemFilter::All
            };
            reg.on_mem_access(
                filter,
                Box::new(move |_vcpu, info| {
                    if !flag.load(Ordering::Relaxed) {
                        return;
                    }
                    let n = counter.fetch_add(1, Ordering::Relaxed);
                    if n >= max_e {
                        return;
                    }
                    let tag = if info.is_store { "W" } else { "R" };
                    let atomic = if info.is_atomic { " atomic" } else { "" };
                    eprintln!(
                        "[trace_after:mem] [{tag}] {:#018x} {}{}",
                        info.vaddr, info.size, atomic
                    );
                }),
            );
        }

        if want_branch {
            let flag = Arc::clone(&active);
            let counter = Arc::new(AtomicU64::new(0));
            let max_e = max_events as u64;
            reg.on_branch(Box::new(move |_vcpu, info| {
                if !flag.load(Ordering::Relaxed) {
                    return;
                }
                let n = counter.fetch_add(1, Ordering::Relaxed);
                if n >= max_e {
                    return;
                }
                let dir = if info.taken { "T" } else { "N" };
                eprintln!(
                    "[trace_after:branch] {:#018x} -> {:#018x} [{dir}] {:?}",
                    info.pc, info.target, info.kind
                );
            }));
        }

        if want_insn {
            let flag = Arc::clone(&active);
            let counter = Arc::new(AtomicU64::new(0));
            let max_e = max_events as u64;
            reg.on_insn_exec(Box::new(move |vcpu, insn| {
                if !flag.load(Ordering::Relaxed) {
                    return;
                }
                let n = counter.fetch_add(1, Ordering::Relaxed);
                if n >= max_e {
                    return;
                }
                eprintln!(
                    "[trace_after:insn] vcpu={vcpu} pc={:#018x} raw={:#010x}",
                    insn.pc, insn.raw
                );
            }));
        }

        Ok(())
    }

    /// Legacy watchpoint alias. Prefer `watchpoint()` for explicit debug intent.
    #[pyo3(signature = (addr, size=8, writes_only=true))]
    fn watch(&mut self, py: Python<'_>, addr: u64, size: u64, writes_only: bool) -> PyResult<()> {
        warn_deprecated_api(
            py,
            "watch() is deprecated; use watchpoint() for explicit debug intent",
        )?;
        self.install_watchpoint_plugin(addr, size, writes_only)
    }

    // ── Observation API (v2) ────────────────────────────────────────────────

    /// Create a HelmSpy observation session (preferred API).
    ///
    /// Returns a new HelmSpy attached to this system's probes.
    /// Equivalent to `HelmSpy(system)` but available as a method.
    #[pyo3(signature = (
        *,
        cache_l1d_size=None,
        cache_l1d_ways=8,
        cache_l1d_line=64,
        predictor=None,
        predictor_bits=10,
        predictor_table_bits=None,
        start_insn=None,
        end_insn=None,
        filter_pc_start=None,
        filter_pc_end=None,
        filter_addr_start=None,
        filter_addr_end=None,
    ))]
    fn observe(
        slf: Py<Self>,
        py: Python<'_>,
        cache_l1d_size: Option<usize>,
        cache_l1d_ways: usize,
        cache_l1d_line: usize,
        predictor: Option<&str>,
        predictor_bits: u8,
        predictor_table_bits: Option<u8>,
        start_insn: Option<u64>,
        end_insn: Option<u64>,
        filter_pc_start: Option<u64>,
        filter_pc_end: Option<u64>,
        filter_addr_start: Option<u64>,
        filter_addr_end: Option<u64>,
    ) -> PyResult<HelmSpy> {
        let mut system = slf.borrow_mut(py);
        let sim = system.require_sim()?;
        crate::spy::build_spy_session(
            sim,
            cache_l1d_size,
            cache_l1d_ways,
            cache_l1d_line,
            predictor,
            predictor_bits,
            predictor_table_bits,
            start_insn,
            end_insn,
            filter_pc_start,
            filter_pc_end,
            filter_addr_start,
            filter_addr_end,
            Some(slf.clone_ref(py)),
        )
    }
}
