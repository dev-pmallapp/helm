use super::*;

#[pymethods]
impl HelmSystem {
    /// Set a PC breakpoint that stops execution.
    #[pyo3(signature = (pc, action="break"))]
    pub(super) fn breakpoint(&mut self, pc: u64, action: &str) -> PyResult<()> {
        #[cfg(feature = "instrumentation")]
        {
            let action = Self::parse_break_action(action)?;
            let engine = self.ensure_breakpoint_engine()?;
            engine.lock().unwrap().add(pc, action);
            return Ok(());
        }

        #[cfg(not(feature = "instrumentation"))]
        {
            let sim = self.require_sim()?;
            let reg = sim.plugins_mut();
            let act_str = action.to_string();
            reg.on_insn_exec(Box::new(move |_vcpu, insn| {
                if insn.pc == pc {
                    match act_str.as_str() {
                        "log" => eprintln!("[breakpoint] hit at {:#x}", insn.pc),
                        _ => eprintln!("[breakpoint] break at {:#x}", insn.pc),
                    }
                }
            }));
            Ok(())
        }
    }

    /// List native probe-backed breakpoints as `(id, addr, action, enabled, hit_count)`.
    pub(super) fn breakpoints(&self) -> Vec<(u32, u64, String, bool, u64)> {
        #[cfg(feature = "instrumentation")]
        {
            self.debug_state_snapshot()
                .breakpoints
                .into_iter()
                .map(|bp| (bp.id, bp.addr, bp.action, bp.enabled, bp.hit_count))
                .collect()
        }
        #[cfg(not(feature = "instrumentation"))]
        {
            Vec::new()
        }
    }

    /// Remove a native probe-backed breakpoint by id.
    #[cfg_attr(not(feature = "instrumentation"), allow(unused_variables))]
    pub(super) fn remove_breakpoint(&mut self, id: u32) -> PyResult<bool> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.breakpoints {
            return Ok(engine.lock().unwrap().remove(id));
        }
        Ok(false)
    }

    /// Enable or disable a native probe-backed breakpoint by id.
    #[pyo3(signature = (id, enabled=true))]
    #[cfg_attr(not(feature = "instrumentation"), allow(unused_variables))]
    pub(super) fn enable_breakpoint(&mut self, id: u32, enabled: bool) -> PyResult<bool> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.breakpoints {
            return Ok(engine.lock().unwrap().set_enabled(id, enabled));
        }
        Ok(false)
    }

    /// Clear all native probe-backed breakpoints.
    pub(super) fn clear_breakpoints(&mut self) -> PyResult<()> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.breakpoints {
            engine.lock().unwrap().clear();
        }
        Ok(())
    }

    /// Set a memory watchpoint.
    #[pyo3(signature = (addr, size=8, kind="write"))]
    pub(super) fn watchpoint(&mut self, addr: u64, size: u64, kind: &str) -> PyResult<()> {
        #[cfg(feature = "instrumentation")]
        {
            let kind = Self::parse_watch_kind(kind)?;
            let engine = self.ensure_watchpoint_engine()?;
            engine
                .lock()
                .unwrap()
                .add(addr, size, kind, helm_debug::WatchAction::Break);
            return Ok(());
        }

        #[cfg(not(feature = "instrumentation"))]
        {
            let writes_only = kind == "write";
            self.install_watchpoint_plugin(addr, size, writes_only)
        }
    }

    /// List native probe-backed watchpoints as `(id, start, size, kind, action, enabled)`.
    pub(super) fn watchpoints(&self) -> Vec<(u32, u64, u64, String, String, bool)> {
        #[cfg(feature = "instrumentation")]
        {
            self.debug_state_snapshot()
                .watchpoints
                .into_iter()
                .map(|wp| (wp.id, wp.start, wp.size, wp.kind, wp.action, wp.enabled))
                .collect()
        }
        #[cfg(not(feature = "instrumentation"))]
        {
            Vec::new()
        }
    }

    /// Return current native debug trigger state as a structured dictionary.
    pub(super) fn debug_state<'py>(&self, py: Python<'py>) -> Bound<'py, PyDict> {
        let snapshot = self.debug_state_snapshot();
        let out = PyDict::new_bound(py);
        let breakpoints = snapshot
            .breakpoints
            .into_iter()
            .map(|bp| (bp.id, bp.addr, bp.action, bp.enabled, bp.hit_count))
            .collect::<Vec<_>>();
        let watchpoints = snapshot
            .watchpoints
            .into_iter()
            .map(|wp| (wp.id, wp.start, wp.size, wp.kind, wp.action, wp.enabled))
            .collect::<Vec<_>>();
        let active_connection = self
            .sim
            .as_ref()
            .and_then(helm_engine::HelmSim::active_debug_connection)
            .map(|conn| {
                (
                    conn.runtime_id,
                    conn.label,
                    conn.arch,
                    conn.mode,
                    conn.role,
                    conn.domain,
                    conn.active,
                )
            });
        let _ = out.set_item("breakpoints", breakpoints);
        let _ = out.set_item("watchpoints", watchpoints);
        let _ = out.set_item("active_connection", active_connection);
        out
    }

    /// Return structured information about the most recent run stop and any
    /// native debug trigger hit observed for a selected debug connection.
    #[pyo3(signature = (runtime_id=None))]
    pub(super) fn stop_state<'py>(
        &self,
        py: Python<'py>,
        runtime_id: Option<usize>,
    ) -> Bound<'py, PyDict> {
        let out = PyDict::new_bound(py);
        let stop = self.stop_state_for_runtime(runtime_id);
        let _ = out.set_item("kind", stop.stop.kind_label());
        let _ = out.set_item("rendered", stop.render());
        let _ = out.set_item(
            "runtime_id",
            runtime_id.or_else(|| self.current_debug_runtime_id()),
        );
        let _ = out.set_item(
            "active_connection",
            self.sim
                .as_ref()
                .and_then(helm_engine::HelmSim::active_debug_connection)
                .map(|conn| {
                    (
                        conn.runtime_id,
                        conn.label,
                        conn.arch,
                        conn.mode,
                        conn.role,
                        conn.domain,
                        conn.active,
                    )
                }),
        );
        match &stop.stop {
            helm_debug::RuntimeStopView::Exit { code } => {
                let _ = out.set_item("code", *code);
            }
            helm_debug::RuntimeStopView::Exception(err) => {
                let _ = out.set_item("message", err);
            }
            helm_debug::RuntimeStopView::JitBreakpoint { pc }
            | helm_debug::RuntimeStopView::JitVerifyMismatch { pc } => {
                if let Some(pc) = pc {
                    let _ = out.set_item("pc", *pc);
                }
            }
            helm_debug::RuntimeStopView::Quantum
            | helm_debug::RuntimeStopView::Unsupported
            | helm_debug::RuntimeStopView::ErrorNotInstantiated => {}
        }

        if let Some(hit) = &stop.last_native_hit {
            let native = PyDict::new_bound(py);
            let _ = native.set_item("kind", hit.kind_label());
            match hit {
                helm_debug::NativeTriggerHitView::Breakpoint(bp) => {
                    let _ = native.set_item("breakpoint_id", bp.breakpoint_id);
                    let _ = native.set_item("addr", bp.addr);
                    let _ = native.set_item("action", &bp.action);
                }
                helm_debug::NativeTriggerHitView::Watchpoint(wp) => {
                    let _ = native.set_item("watchpoint_id", wp.watchpoint_id);
                    let _ = native.set_item("addr", wp.addr);
                    let _ = native.set_item("size", wp.size);
                    let _ = native.set_item("access", &wp.access);
                    let _ = native.set_item("action", &wp.action);
                }
            }
            let _ = out.set_item("last_native_hit", native);
        }
        out
    }

    /// Return a structured inspection snapshot for the active debug target.
    pub(super) fn inspect<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let inspection = {
            let sim = self.require_sim()?;
            sim.inspect()
        };

        let out = PyDict::new_bound(py);
        if let Some(arch) = inspection.arch {
            let _ = out.set_item("arch", arch);
        }
        let _ = out.set_item("pc", inspection.pc);

        let registers = PyDict::new_bound(py);
        for (name, value) in inspection.int_regs {
            let _ = registers.set_item(name, value);
        }
        let _ = out.set_item("registers", registers);

        let symbols = inspection
            .symbols
            .into_iter()
            .map(|symbol| (symbol.name, symbol.addr, symbol.size))
            .collect::<Vec<_>>();
        let _ = out.set_item("symbols", symbols);

        let devices = PyDict::new_bound(py);
        for device in inspection.devices {
            let fields = PyDict::new_bound(py);
            for (key, value) in device.fields {
                let _ = fields.set_item(key, value);
            }
            let _ = devices.set_item(device.name, fields);
        }
        let _ = out.set_item("devices", devices);

        let extras = PyDict::new_bound(py);
        for (key, value) in inspection.extras {
            let _ = extras.set_item(key, value);
        }
        let _ = out.set_item("extras", extras);
        let _ = out.set_item("debug_state", self.debug_state(py));
        let _ = out.set_item("active_connection", self.active_debug_connection(py));
        Ok(out)
    }

    /// Read an arbitrary byte range from guest memory for the active debug target.
    ///
    /// Reads the address space that is live for the current mode: the board's
    /// system memory in FS mode, the flat SE memory otherwise. `translate`
    /// runs `addr` through the active vCPU's MMU (a no-op when the MMU is
    /// off); pass `translate=False` when you already hold a physical address.
    ///
    /// Returns `b""` if the range cannot be read — including when translation
    /// fails, which is the honest answer for an unmapped VA.
    #[pyo3(signature = (addr, len, translate=true))]
    pub(super) fn read_memory<'py>(
        &mut self,
        py: Python<'py>,
        addr: u64,
        len: usize,
        translate: bool,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = {
            let sim = self.require_sim()?;
            sim.inspect_memory_ex(addr, len, translate)
                .unwrap_or_default()
        };
        Ok(PyBytes::new_bound(py, &bytes))
    }

    /// Write a byte range into guest memory for the active debug target.
    ///
    /// Same address-space and translation rules as `read_memory`. Returns
    /// `False` if the write could not be completed.
    #[pyo3(signature = (addr, data, translate=true))]
    pub(super) fn write_memory(
        &mut self,
        addr: u64,
        data: Vec<u8>,
        translate: bool,
    ) -> PyResult<bool> {
        let sim = self.require_sim()?;
        Ok(sim.write_memory_ex(addr, &data, translate))
    }

    /// Remove a native probe-backed watchpoint by id.
    #[cfg_attr(not(feature = "instrumentation"), allow(unused_variables))]
    pub(super) fn remove_watchpoint(&mut self, id: u32) -> PyResult<bool> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.watchpoints {
            return Ok(engine.lock().unwrap().remove(id));
        }
        Ok(false)
    }

    /// Enable or disable a native probe-backed watchpoint by id.
    #[pyo3(signature = (id, enabled=true))]
    #[cfg_attr(not(feature = "instrumentation"), allow(unused_variables))]
    pub(super) fn enable_watchpoint(&mut self, id: u32, enabled: bool) -> PyResult<bool> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.watchpoints {
            return Ok(engine.lock().unwrap().set_enabled(id, enabled));
        }
        Ok(false)
    }

    /// Clear all native probe-backed watchpoints.
    pub(super) fn clear_watchpoints(&mut self) -> PyResult<()> {
        #[cfg(feature = "instrumentation")]
        if let Some(engine) = &self.watchpoints {
            engine.lock().unwrap().clear();
        }
        Ok(())
    }

    // ── Misc ─────────────────────────────────────────────────────────────────

    pub(super) fn set_pc(&mut self, pc: u64) {
        if let Some(sim) = self.sim.as_mut() {
            sim.set_pc(pc);
        }
    }

    pub(super) fn finish(&mut self) {
        for p in &mut self.plugins {
            p.atexit();
        }
        self.plugins.clear();
    }

    pub(super) fn load_bytes(&mut self, addr: u64, data: Vec<u8>) {
        if let Some(sim) = self.sim.as_mut() {
            sim.load_bytes(addr, &data);
        }
    }

    /// Read 8 bytes of guest memory as a little-endian u64.
    ///
    /// See `read_memory` for the address-space and `translate` semantics.
    /// Returns `0xDEAD` when the read cannot be satisfied.
    #[pyo3(signature = (addr, translate=true))]
    pub(super) fn read_mem(&mut self, addr: u64, translate: bool) -> u64 {
        self.sim
            .as_mut()
            .map_or(0xDEAD, |s| s.read_mem_ex(addr, 8, translate))
    }

    pub(super) fn resolve_symbol(&self, name: &str) -> Option<u64> {
        self.sim.as_ref().and_then(|s| s.resolve_symbol(name))
    }

    pub(super) fn symbols(&self) -> Vec<(String, u64, u64)> {
        self.sim.as_ref().map_or_else(Vec::new, |s| {
            s.symbols()
                .iter()
                .map(|sym| (sym.name.clone(), sym.addr, sym.size))
                .collect()
        })
    }
}

impl HelmSystem {
    #[cfg(feature = "instrumentation")]
    pub(super) fn ensure_native_trigger_state(
        &mut self,
    ) -> Arc<Mutex<helm_debug::NativeTriggerState>> {
        if let Some(state) = &self.native_trigger_state {
            return Arc::clone(state);
        }
        let state = helm_debug::NativeTriggerState::shared();
        self.native_trigger_state = Some(Arc::clone(&state));
        state
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn clear_native_trigger_hits(&mut self) {
        if let Some(state) = &self.native_trigger_state {
            if let Ok(mut guard) = state.lock() {
                guard.clear();
            }
        }
    }

    #[cfg(not(feature = "instrumentation"))]
    pub(super) fn clear_native_trigger_hits(&mut self) {}

    #[cfg(feature = "instrumentation")]
    pub(super) fn native_trigger_hit_snapshot(
        &self,
        runtime_id: Option<usize>,
    ) -> Option<helm_debug::NativeTriggerHitView> {
        let runtime_id = runtime_id.or_else(|| self.current_debug_runtime_id())?;
        self.native_trigger_state.as_ref().and_then(|state| {
            state
                .lock()
                .ok()
                .and_then(|guard| guard.snapshot_for_runtime(runtime_id))
        })
    }

    #[cfg(not(feature = "instrumentation"))]
    pub(super) fn native_trigger_hit_snapshot(
        &self,
        _runtime_id: Option<usize>,
    ) -> Option<helm_debug::NativeTriggerHitView> {
        None
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn debug_state_snapshot(&self) -> helm_debug::DebugStateSnapshot {
        let bp_guard = self
            .breakpoints
            .as_ref()
            .map(|engine| engine.lock().unwrap());
        let wp_guard = self
            .watchpoints
            .as_ref()
            .map(|engine| engine.lock().unwrap());
        helm_debug::DebugStateSnapshot::capture(bp_guard.as_deref(), wp_guard.as_deref())
    }

    #[cfg(not(feature = "instrumentation"))]
    pub(super) fn debug_state_snapshot(&self) -> helm_debug::DebugStateSnapshot {
        helm_debug::DebugStateSnapshot::default()
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn ensure_breakpoint_engine(
        &mut self,
    ) -> PyResult<Arc<Mutex<helm_debug::BreakpointEngine>>> {
        if let Some(engine) = &self.breakpoints {
            return Ok(Arc::clone(engine));
        }

        let trigger_state = self.ensure_native_trigger_state();
        let sim = self.require_sim()?;
        let engine =
            helm_debug::attach_breakpoint_engine(sim.probes_mut(), trigger_state, move |result| {
                match result {
                    helm_debug::BreakResult::Hit { addr, action, .. } => match action {
                        helm_debug::BreakAction::Log => eprintln!("[breakpoint] hit at {addr:#x}"),
                        helm_debug::BreakAction::Break => {
                            eprintln!("[breakpoint] break at {addr:#x}")
                        }
                        helm_debug::BreakAction::Callback(id) => {
                            eprintln!("[breakpoint] callback id={id} at {addr:#x}")
                        }
                    },
                    helm_debug::BreakResult::None => {}
                }
            });
        self.breakpoints = Some(Arc::clone(&engine));
        Ok(engine)
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn ensure_watchpoint_engine(
        &mut self,
    ) -> PyResult<Arc<Mutex<helm_debug::WatchpointEngine>>> {
        if let Some(engine) = &self.watchpoints {
            return Ok(Arc::clone(engine));
        }

        let trigger_state = self.ensure_native_trigger_state();
        let sim = self.require_sim()?;
        let engine =
            helm_debug::attach_watchpoint_engine(sim.probes_mut(), trigger_state, move |result| {
                match result {
                    helm_debug::WatchResult::Hit {
                        addr,
                        size,
                        is_store,
                        action,
                        ..
                    } => match action {
                        helm_debug::WatchAction::Log => eprintln!(
                            "[watchpoint] {} at {addr:#x} size={size}",
                            if is_store { "write" } else { "read" }
                        ),
                        helm_debug::WatchAction::Break => eprintln!(
                            "[watchpoint] break on {} at {addr:#x} size={size}",
                            if is_store { "write" } else { "read" }
                        ),
                        helm_debug::WatchAction::Callback(id) => eprintln!(
                            "[watchpoint] callback id={id} on {} at {addr:#x} size={size}",
                            if is_store { "write" } else { "read" }
                        ),
                    },
                    helm_debug::WatchResult::None => {}
                }
            });
        self.watchpoints = Some(Arc::clone(&engine));
        Ok(engine)
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn parse_break_action(action: &str) -> PyResult<helm_debug::BreakAction> {
        match action {
            "log" => Ok(helm_debug::BreakAction::Log),
            "break" => Ok(helm_debug::BreakAction::Break),
            other => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown breakpoint action '{other}' (expected 'break' or 'log')"
            ))),
        }
    }

    #[cfg(feature = "instrumentation")]
    pub(super) fn parse_watch_kind(kind: &str) -> PyResult<helm_debug::WatchKind> {
        match kind {
            "read" => Ok(helm_debug::WatchKind::Read),
            "write" => Ok(helm_debug::WatchKind::Write),
            "rw" | "readwrite" | "read-write" => Ok(helm_debug::WatchKind::ReadWrite),
            other => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown watchpoint kind '{other}' (expected 'read', 'write', or 'rw')"
            ))),
        }
    }

    pub(super) fn install_watchpoint_plugin(
        &mut self,
        addr: u64,
        size: u64,
        writes_only: bool,
    ) -> PyResult<()> {
        use helm_engine::helm_plugin::api::{HelmPlugin, HelmPluginArgs};

        let sim = self.require_sim()?;
        let mut plugin = Box::new(
            helm_engine::helm_plugin::builtins::debug::Watchpoint::with_addr(
                addr,
                size,
                writes_only,
                None,
            ),
        );
        let pargs = HelmPluginArgs::parse("");
        let reg = sim.plugins_mut();
        plugin.install(reg, &pargs);
        self.plugins.push(plugin);
        Ok(())
    }
}
