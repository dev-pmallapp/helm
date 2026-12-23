use super::*;

#[pymethods]
impl HelmSystem {
    // ── Counters and status ──────────────────────────────────────────────────

    #[getter]
    fn insn_count(&self) -> u64 {
        self.sim.as_ref().map_or(0, |s| s.insns_retired())
    }

    /// Guest time in seconds: the generic counter the guest reads
    /// (`CNTVCT_EL0`) over the frequency it is told (`CNTFRQ_EL0`). `None`
    /// outside AArch64 FS. Cheap enough for progress lines (#113).
    #[getter]
    fn guest_seconds(&self) -> Option<f64> {
        self.sim
            .as_ref()
            .and_then(|s| s.guest_counter())
            .and_then(|c| c.seconds())
    }

    /// Return a small statistics dictionary for end-of-run reporting.
    fn stats(&self, py: Python<'_>) -> pyo3::PyObject {
        #[allow(deprecated)]
        let d = PyDict::new_bound(py);
        let insn_count = self.sim.as_ref().map_or(0, |s| s.insns_retired());
        let tick_count = self.sim.as_ref().map_or(0, |s| s.current_cycles());
        let jit_enabled = self.sim.as_ref().is_some_and(|s| s.jit_enabled());
        let jit_stats = self
            .sim
            .as_ref()
            .map_or_else(helm_engine::JitPerfStats::default, |s| s.jit_perf_stats());
        let ipc = if tick_count == 0 {
            0.0
        } else {
            insn_count as f64 / tick_count as f64
        };
        let _ = d.set_item("insn_count", insn_count);
        let _ = d.set_item("tick_count", tick_count);
        let _ = d.set_item("virtual_cycles", tick_count);
        let _ = d.set_item("sim_freq", 1_000_000_000u64);
        // The guest's own time base, which `sim_freq` is not (#113).
        if let Some(counter) = self.sim.as_ref().and_then(|s| s.guest_counter()) {
            let _ = d.set_item("guest_counter_ticks", counter.ticks);
            let _ = d.set_item("guest_counter_freq", counter.frequency_hz);
            if let Some(seconds) = counter.seconds() {
                let _ = d.set_item("guest_seconds", seconds);
            }
        }
        let _ = d.set_item("ipc", ipc);
        let _ = d.set_item("jit_enabled", jit_enabled);
        // Counter-backed entries below are only real when `helm-stats/stats`
        // is compiled in; without it every `PerfCounter` is a ZST whose
        // `get()` returns 0. Report which one this build is so a caller can
        // tell "the JIT compiled nothing" from "this binary cannot count".
        let _ = d.set_item("stats_available", cfg!(feature = "stats"));
        // Counter-backed entries below are only real when `helm-stats/stats`
        // is compiled in; without it every `PerfCounter` is a ZST whose
        // `get()` returns 0. Report which one this build is so a caller can
        // tell "the JIT compiled nothing" from "this binary cannot count".
        let _ = d.set_item("stats_available", cfg!(feature = "stats"));
        let _ = d.set_item("jit_block_cache_hits", jit_stats.block_cache_hits.get());
        let _ = d.set_item("jit_block_cache_misses", jit_stats.block_cache_misses.get());
        let _ = d.set_item("jit_blocks_compiled", jit_stats.blocks_compiled.get());
        let _ = d.set_item(
            "jit_compiled_guest_insns",
            jit_stats.compiled_guest_insns.get(),
        );
        let _ = d.set_item("jit_blocks_executed", jit_stats.blocks_executed.get());
        let _ = d.set_item("jit_traces_compiled", jit_stats.traces_compiled.get());
        let _ = d.set_item("jit_trace_guest_insns", jit_stats.trace_guest_insns.get());
        let _ = d.set_item("jit_traces_executed", jit_stats.traces_executed.get());
        let _ = d.set_item("jit_trace_cache_hits", jit_stats.trace_cache_hits.get());
        let _ = d.set_item("jit_trace_cache_misses", jit_stats.trace_cache_misses.get());
        let _ = d.set_item("jit_trace_guard_exits", jit_stats.trace_guard_exits.get());
        let _ = d.set_item("jit_trace_retired", jit_stats.trace_retired.get());
        let _ = d.set_item("jit_arena_flushes", jit_stats.arena_flushes.get());
        let _ = d.set_item("jit_fallback_count", jit_stats.fallback_count.get());
        let _ = d.set_item("jit_fallback_insns", jit_stats.fallback_insns.get());
        let _ = d.set_item(
            "jit_unsupported_block_starts",
            jit_stats.unsupported_block_starts.get(),
        );
        let _ = d.set_item("jit_cache_entries", jit_stats.cache_entries);
        let _ = d.set_item("jit_trace_cache_entries", jit_stats.trace_cache_entries);
        let _ = d.set_item("jit_cache_promotions", jit_stats.cache_promotions);
        let _ = d.set_item("jit_cache_evictions", jit_stats.cache_evictions);
        let (user_stage2_events, user_stage2_repeats) = self
            .sim
            .as_ref()
            .and_then(|s| s.user_stage2_insn_abort_stats())
            .unwrap_or((0, 0));
        let mmu_stats = self.sim.as_ref().and_then(|s| s.aarch64_mmu_stats());
        let _ = d.set_item("user_stage2_insn_abort_events", user_stage2_events);
        let _ = d.set_item("user_stage2_insn_abort_repeats", user_stage2_repeats);
        let _ = d.set_item("mmu_tlb_hits", mmu_stats.map_or(0, |s| s.hits));
        let _ = d.set_item("mmu_tlb_misses", mmu_stats.map_or(0, |s| s.misses));
        let _ = d.set_item("mmu_stage1_walks", mmu_stats.map_or(0, |s| s.stage1_walks));
        let _ = d.set_item("mmu_stage2_walks", mmu_stats.map_or(0, |s| s.stage2_walks));
        #[allow(deprecated)]
        let unsupported = PyDict::new_bound(py);
        for (opcode, count) in jit_stats.unsupported_opcodes.snapshot() {
            let _ = unsupported.set_item(opcode, count);
        }
        let _ = d.set_item("jit_unsupported_opcodes", unsupported);
        #[allow(deprecated)]
        let reject_reasons = PyDict::new_bound(py);
        for (reason, count) in jit_stats.reject_reasons.snapshot() {
            let _ = reject_reasons.set_item(reason, count);
        }
        let _ = d.set_item("jit_reject_reasons", reject_reasons);
        #[allow(deprecated)]
        let reject_breakdown = PyDict::new_bound(py);
        for (key, count) in jit_stats.reject_breakdown.snapshot() {
            let _ = reject_breakdown.set_item(key, count);
        }
        let _ = d.set_item("jit_reject_breakdown", reject_breakdown);
        d.into()
    }

    #[getter]
    pub(super) fn current_cycles(&self) -> u64 {
        self.sim.as_ref().map_or(0, |s| s.current_cycles())
    }

    /// Dump the engine's hierarchical stats registry to gem5-style
    /// artifacts in `path`. Writes `path/{config.ini, config.json,
    /// stats.txt}`. Creates `path` if needed. Returns the directory
    /// it wrote into (so the caller can capture the resolved path).
    ///
    /// Only available when the helm-python `report` feature is on
    /// (default-off, see `docs/research/gem5-stats-helm-adaptation.md`
    /// § 3.2). Without it, the call raises
    /// `RuntimeError("dump_stats requires the 'report' feature")`.
    #[pyo3(signature = (path = "m5out"))]
    fn dump_stats(slf: Py<Self>, py: Python<'_>, path: &str) -> PyResult<String> {
        #[cfg(feature = "report")]
        {
            use helm_engine::StatsRegistryRead;
            use helm_report::format::{
                emit_config_ini_with_params, emit_config_json, emit_stats_txt,
            };
            use std::path::PathBuf;

            // Snapshot the per-SimObject parameter sections under
            // an immutable borrow so the SimObject base + child
            // pyclasses can be inspected without holding the mut
            // borrow we need later for the registry / sim access.
            let params = {
                let me = slf.borrow(py);
                if me.sim.is_none() {
                    return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                        "dump_stats called before instantiate()",
                    ));
                }
                let base: &crate::simobject::SimObject = me.as_ref();
                crate::config_ini::collect_params(
                    py,
                    base,
                    &me.timing,
                    &me.mode,
                    me.ipc,
                    me.num_cpus,
                    &me.gic_version,
                )
            };

            let mut me = slf.borrow_mut(py);
            let Some(sim) = me.sim.as_mut() else {
                return Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                    "dump_stats called before instantiate()",
                ));
            };
            let dir = PathBuf::from(path);
            std::fs::create_dir_all(&dir).map_err(|e| {
                PyErr::new::<pyo3::exceptions::PyOSError, _>(format!(
                    "create_dir_all({}): {e}",
                    dir.display()
                ))
            })?;
            let reg = sim.stats_registry();
            let read: &dyn StatsRegistryRead = reg;
            let to_pyerr =
                |e: std::io::Error| PyErr::new::<pyo3::exceptions::PyOSError, _>(e.to_string());
            emit_config_ini_with_params(read, &params, &dir.join("config.ini"))
                .map_err(to_pyerr)?;
            emit_config_json(read, &dir.join("config.json")).map_err(to_pyerr)?;
            emit_stats_txt(read, &dir.join("stats.txt")).map_err(to_pyerr)?;
            Ok(dir.display().to_string())
        }
        #[cfg(not(feature = "report"))]
        {
            let _ = (slf, py);
            let _ = path;
            Err(PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(
                "dump_stats requires the 'report' feature",
            ))
        }
    }

    /// Look up a registered counter by canonical dot-path (e.g.
    /// `"system.cpu.jit.blocks_compiled"`). Returns `None` if no
    /// counter is registered at that path. Useful for asserting on
    /// stats from Python tests without scraping the dict from
    /// `stats()`.
    fn counter(&mut self, path: &str) -> Option<u64> {
        use helm_engine::StatsRegistryRead;
        let sim = self.sim.as_mut()?;
        sim.stats_registry().counter_value(path)
    }

    /// Look up a registered histogram by canonical dot-path. Returns
    /// the bucket counts (underflow + N inner + overflow) or
    /// `None` if no histogram is registered at that path.
    fn histogram(&mut self, path: &str) -> Option<Vec<u64>> {
        use helm_engine::StatsRegistryRead;
        let sim = self.sim.as_mut()?;
        sim.stats_registry().histogram_buckets(path)
    }

    /// Look up a registered label counter by canonical dot-path.
    /// Returns `(label, count)` pairs sorted by descending count, or
    /// `None` if no label counter is registered at that path.
    fn label(&mut self, path: &str) -> Option<Vec<(String, u64)>> {
        use helm_engine::StatsRegistryRead;
        let sim = self.sim.as_mut()?;
        sim.stats_registry().label_snapshot(path)
    }

    /// Evaluate a registered `PerfFormula` by canonical dot-path.
    /// Returns the floating-point result, or `None` if no formula
    /// is registered at that path. (Without the `formulas`
    /// helm-stats feature, every formula evaluates to `0.0`.)
    fn formula(&mut self, path: &str) -> Option<f64> {
        use helm_engine::StatsRegistryRead;
        let sim = self.sim.as_mut()?;
        let mut found: Option<f64> = None;
        sim.stats_registry()
            .for_each_formula(&mut |name, value, _desc| {
                if name == path {
                    found = Some(value);
                }
            });
        found
    }

    #[getter]
    fn has_unimplemented_instructions(&self) -> bool {
        self.sim
            .as_ref()
            .map_or(false, |s| s.has_unimplemented_instructions())
    }

    #[getter]
    fn unimplemented_instruction_count(&self) -> usize {
        self.sim
            .as_ref()
            .map_or(0, |s| s.unimplemented_instruction_count())
    }

    #[getter]
    fn has_exited(&self) -> bool {
        self.exited
    }

    #[getter]
    fn exit_code(&self) -> i32 {
        self.exit_code_val
    }
}
