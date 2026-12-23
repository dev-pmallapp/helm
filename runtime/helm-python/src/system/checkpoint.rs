use super::*;

#[pymethods]
impl HelmSystem {
    /// Save a minimal architectural checkpoint of the active CPU state and
    /// native debug intent.
    ///
    /// This currently captures visible CPU architectural state only, not full
    /// device or machine state.
    pub(super) fn save_checkpoint<'py>(
        &mut self,
        py: Python<'py>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let mgr = helm_debug::CheckpointManager::new();

        #[cfg(feature = "instrumentation")]
        let debug_intent = {
            let bp_guard = self
                .breakpoints
                .as_ref()
                .map(|engine| engine.lock().unwrap());
            let wp_guard = self
                .watchpoints
                .as_ref()
                .map(|engine| engine.lock().unwrap());
            helm_debug::DebugIntentCheckpoint::capture(bp_guard.as_deref(), wp_guard.as_deref())
        };

        #[allow(unused_mut)]
        let (mut values, runtime_id, active_connection, insn_count, cycle_count): (
            Vec<(String, u64)>,
            Option<usize>,
            Option<helm_debug::DebugConnectionView>,
            u64,
            u64,
        ) = {
            let sim = self.require_sim()?;
            let values = if let Some(values) = sim.save_debug_checkpoint_values() {
                values
            } else {
                return Err(pyo3::exceptions::PyRuntimeError::new_err(
                    "checkpoint save requires an active debug connection/runtime",
                ));
            };
            let active_connection = sim.active_debug_connection();
            let runtime_id = active_connection.as_ref().map(|conn| conn.runtime_id);
            let insn_count = sim.insns_retired();
            let cycle_count = sim.current_cycles();
            (
                values,
                runtime_id,
                active_connection,
                insn_count,
                cycle_count,
            )
        };

        #[cfg(feature = "instrumentation")]
        debug_intent.append_values(&mut values);

        let refs: Vec<(&str, u64)> = values.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        let bytes = mgr.save_values(&refs);
        let record = helm_debug::ReplayCheckpointRecord::capture(
            runtime_id,
            active_connection,
            insn_count,
            cycle_count,
            bytes.clone(),
        )
        .map_err(crate::errors::debug_error)?;
        self.record_checkpoint(record);
        Ok(PyBytes::new_bound(py, &bytes))
    }

    /// Restore a checkpoint previously produced by `save_checkpoint()`.
    ///
    /// Returns the number of restored fields.
    pub(super) fn restore_checkpoint(&mut self, data: &[u8]) -> PyResult<usize> {
        let sim = self.require_sim()?;
        let mgr = helm_debug::CheckpointManager::new();
        let restored = mgr
            .restore_values(data)
            .map_err(crate::errors::debug_error)?;

        if !sim.restore_debug_checkpoint_values(&restored) {
            return Err(pyo3::exceptions::PyRuntimeError::new_err(
                "checkpoint restore requires an active debug connection/runtime",
            ));
        }

        #[cfg(feature = "instrumentation")]
        {
            let debug_intent = helm_debug::DebugIntentCheckpoint::from_restored_values(&restored);

            if let Some(intents) = debug_intent.breakpoints {
                let engine = self.ensure_breakpoint_engine()?;
                engine.lock().unwrap().restore_intent(&intents);
            }

            if let Some(intents) = debug_intent.watchpoints {
                let engine = self.ensure_watchpoint_engine()?;
                engine.lock().unwrap().restore_intent(&intents);
            }
        }

        Ok(restored.len())
    }

    /// Build a replay/rewind planning artifact from a saved checkpoint and the
    /// current debug stop/inspection state.
    #[pyo3(signature = (data, runtime_id=None, segment_index=None))]
    pub(super) fn replay_plan<'py>(
        &mut self,
        py: Python<'py>,
        data: &[u8],
        runtime_id: Option<usize>,
        segment_index: Option<usize>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let sim = self.sim.as_ref().ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(
                "operation requires an instantiated system (call instantiate() or build_simulation())",
            )
        })?;
        let inspection = sim.inspect();
        let selected_segment = match (
            segment_index,
            self.selected_segment_for_runtime(runtime_id, segment_index),
        ) {
            (Some(index), None) => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "segment_index {index} is out of range for the selected replay history"
                )))
            }
            (_, segment) => segment.cloned(),
        };
        let active_connection = if segment_index.is_some() {
            selected_segment
                .as_ref()
                .and_then(|segment| segment.active_connection.clone())
                .or_else(|| sim.active_debug_connection())
        } else {
            sim.active_debug_connection()
        };
        let runtime_id = runtime_id
            .or_else(|| {
                selected_segment
                    .as_ref()
                    .and_then(|segment| segment.runtime_id)
            })
            .or_else(|| active_connection.as_ref().map(|conn| conn.runtime_id));
        let stop = if segment_index.is_some() {
            selected_segment
                .as_ref()
                .map(|segment| segment.stop.clone())
                .unwrap_or_else(|| self.stop_state_for_runtime(runtime_id).clone())
        } else {
            self.stop_state_for_runtime(runtime_id).clone()
        };
        let cut_point = if segment_index.is_some() {
            selected_segment
                .as_ref()
                .and_then(|segment| self.matching_cut_point_for_segment(runtime_id, segment))
                .or_else(|| self.latest_cut_point_for_runtime(runtime_id))
                .cloned()
        } else {
            self.latest_cut_point_for_runtime(runtime_id).cloned()
        };
        let segment =
            selected_segment.or_else(|| self.latest_segment_for_runtime(runtime_id).cloned());
        let plan = helm_debug::ReplayPlan::from_checkpoint_bytes(
            data,
            runtime_id,
            active_connection,
            &stop,
            cut_point.as_ref(),
            segment.as_ref(),
            &inspection,
        )
        .map_err(crate::errors::debug_error)?;

        let out = PyDict::new_bound(py);
        let _ = out.set_item("runtime_id", plan.runtime_id);
        let _ = out.set_item("target", plan.target);
        let _ = out.set_item("steps", plan.steps);

        let checkpoint = PyDict::new_bound(py);
        let _ = checkpoint.set_item("version", plan.checkpoint.version);
        let _ = checkpoint.set_item("entry_count", plan.checkpoint.entry_count);
        let _ = checkpoint.set_item("pc", plan.checkpoint.pc);
        let _ = checkpoint.set_item("insn_count", plan.checkpoint.insn_count);
        let _ = checkpoint.set_item("cycle_count", plan.checkpoint.cycle_count);
        let _ = checkpoint.set_item("breakpoint_count", plan.checkpoint.breakpoint_count);
        let _ = checkpoint.set_item("watchpoint_count", plan.checkpoint.watchpoint_count);
        let _ = out.set_item("checkpoint", checkpoint);

        if let Some(cut_point) = plan.cut_point {
            let cut = PyDict::new_bound(py);
            let _ = cut.set_item("runtime_id", cut_point.runtime_id);
            let _ = cut.set_item("pc", cut_point.pc);
            let _ = cut.set_item("insn_count", cut_point.insn_count);
            let _ = cut.set_item("cycle_count", cut_point.cycle_count);
            let _ = cut.set_item("target", cut_point.target);
            let _ = cut.set_item("rendered_stop", cut_point.rendered_stop);
            let _ = out.set_item("cut_point", cut);
        }

        if let Some(segment) = plan.segment {
            let seg = PyDict::new_bound(py);
            let _ = seg.set_item("runtime_id", segment.runtime_id);
            let _ = seg.set_item("kind", segment.kind);
            let _ = seg.set_item("requested_insns", segment.requested_insns);
            let _ = seg.set_item("start_pc", segment.start_pc);
            let _ = seg.set_item("end_pc", segment.end_pc);
            let _ = seg.set_item("insn_delta", segment.insn_delta);
            let _ = seg.set_item("cycle_delta", segment.cycle_delta);
            let _ = seg.set_item("target", segment.target);
            let _ = seg.set_item("rendered_stop", segment.rendered_stop);
            let _ = out.set_item("segment", seg);
        }

        let inspection_out = PyDict::new_bound(py);
        let _ = inspection_out.set_item("arch", plan.inspection.arch);
        let _ = inspection_out.set_item("pc", plan.inspection.pc);
        let _ = inspection_out.set_item("register_count", plan.inspection.register_count);
        let _ = inspection_out.set_item("symbol_count", plan.inspection.symbol_count);
        let _ = inspection_out.set_item("device_names", plan.inspection.device_names);
        let _ = out.set_item("inspection", inspection_out);

        let _ = out.set_item("stop_state", self.stop_state(py, runtime_id));
        let _ = out.set_item("active_connection", self.active_debug_connection(py));
        Ok(out)
    }

    /// Build a replay plan from a stored checkpoint-history entry.
    #[pyo3(signature = (checkpoint_index, runtime_id=None, segment_index=None))]
    pub(super) fn replay_plan_from_history<'py>(
        &mut self,
        py: Python<'py>,
        checkpoint_index: usize,
        runtime_id: Option<usize>,
        segment_index: Option<usize>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let Some(record) = self
            .selected_checkpoint_for_runtime(runtime_id, Some(checkpoint_index))
            .cloned()
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "checkpoint_index {checkpoint_index} is out of range for the selected checkpoint history"
            )));
        };
        let out = self.replay_plan(
            py,
            &record.bytes,
            runtime_id.or(record.runtime_id),
            segment_index,
        )?;
        Self::update_replay_plan_checkpoint_summary(&out, &record.checkpoint);
        Ok(out)
    }

    /// Build a replay plan for a selected execution segment using either an
    /// explicitly chosen checkpoint or the best stored checkpoint anchor.
    #[pyo3(signature = (segment_index, runtime_id=None, checkpoint_index=None))]
    pub(super) fn replay_plan_for_segment<'py>(
        &mut self,
        py: Python<'py>,
        segment_index: usize,
        runtime_id: Option<usize>,
        checkpoint_index: Option<usize>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let Some(segment) = self
            .selected_segment_for_runtime(runtime_id, Some(segment_index))
            .cloned()
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "segment_index {segment_index} is out of range for the selected replay history"
            )));
        };

        let checkpoint_record = if let Some(index) = checkpoint_index {
            let Some(record) = self
                .selected_checkpoint_for_runtime(runtime_id.or(segment.runtime_id), Some(index))
                .cloned()
            else {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "checkpoint_index {index} is out of range for the selected checkpoint history"
                )));
            };
            record
        } else {
            let Some(record) = self
                .recommended_anchor_for_segment(
                    runtime_id.or(segment.runtime_id),
                    segment_index,
                    &segment,
                )
                .map(|candidate| candidate.1.clone())
            else {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "no stored checkpoint precedes the selected replay segment",
                ));
            };
            record
        };

        let out = self.replay_plan(
            py,
            &checkpoint_record.bytes,
            runtime_id.or(segment.runtime_id),
            Some(segment_index),
        )?;
        Self::update_replay_plan_checkpoint_summary(&out, &checkpoint_record.checkpoint);
        Ok(out)
    }

    /// Save a durable replay-anchor decision for a selected execution segment.
    #[pyo3(signature = (segment_index, runtime_id=None, checkpoint_index=None))]
    pub(super) fn save_replay_anchor<'py>(
        &mut self,
        py: Python<'py>,
        segment_index: usize,
        runtime_id: Option<usize>,
        checkpoint_index: Option<usize>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let Some(segment) = self
            .selected_segment_for_runtime(runtime_id, Some(segment_index))
            .cloned()
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "segment_index {segment_index} is out of range for the selected replay history"
            )));
        };

        let checkpoint_record = if let Some(index) = checkpoint_index {
            let Some(record) = self
                .selected_checkpoint_for_runtime(runtime_id.or(segment.runtime_id), Some(index))
                .cloned()
            else {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "checkpoint_index {index} is out of range for the selected checkpoint history"
                )));
            };
            record
        } else {
            let Some(record) = self
                .recommended_anchor_for_segment(
                    runtime_id.or(segment.runtime_id),
                    segment_index,
                    &segment,
                )
                .map(|candidate| candidate.1.clone())
            else {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "no stored checkpoint precedes the selected replay segment",
                ));
            };
            record
        };

        let anchor = helm_debug::ReplayAnchorSelection::capture(
            runtime_id.or(segment.runtime_id),
            &checkpoint_record,
            &segment,
        );
        Ok(PyBytes::new_bound(py, &anchor.to_bytes()))
    }

    /// Build a replay plan from a previously saved replay-anchor decision.
    pub(super) fn replay_plan_from_anchor<'py>(
        &mut self,
        py: Python<'py>,
        data: &[u8],
    ) -> PyResult<Bound<'py, PyDict>> {
        let anchor = helm_debug::ReplayAnchorSelection::from_bytes(data)
            .map_err(crate::errors::debug_error)?;
        let Some((checkpoint_index, _checkpoint)) =
            self.find_checkpoint_for_anchor(anchor.runtime_id, &anchor)
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "saved replay anchor references a checkpoint that is not present in current history",
            ));
        };
        let Some((segment_index, _segment)) =
            self.find_segment_for_anchor(anchor.runtime_id, &anchor)
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "saved replay anchor references a segment that is not present in current history",
            ));
        };
        self.replay_plan_from_history(py, checkpoint_index, anchor.runtime_id, Some(segment_index))
    }

    /// Return scored replay-anchor candidates for a selected execution segment.
    #[pyo3(signature = (segment_index, runtime_id=None))]
    pub(super) fn replay_anchor_candidates<'py>(
        &self,
        py: Python<'py>,
        segment_index: usize,
        runtime_id: Option<usize>,
    ) -> PyResult<Bound<'py, PyList>> {
        let Some(segment) = self
            .selected_segment_for_runtime(runtime_id, Some(segment_index))
            .cloned()
        else {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "segment_index {segment_index} is out of range for the selected replay history"
            )));
        };

        let candidates = self.anchor_candidates_for_segment(
            runtime_id.or(segment.runtime_id),
            segment_index,
            &segment,
        );
        let out = PyList::empty_bound(py);
        for (candidate, _record) in candidates {
            let item = PyDict::new_bound(py);
            let _ = item.set_item("checkpoint_index", candidate.checkpoint_index);
            let _ = item.set_item("segment_index", candidate.segment_index);
            let _ = item.set_item("insn_gap", candidate.insn_gap);
            let _ = item.set_item("cycle_gap", candidate.cycle_gap);
            let _ = item.set_item("exact_pc_match", candidate.exact_pc_match);
            let _ = item.set_item("rationale", candidate.rationale);

            let checkpoint = PyDict::new_bound(py);
            let _ = checkpoint.set_item("pc", candidate.checkpoint.pc);
            let _ = checkpoint.set_item("insn_count", candidate.checkpoint.insn_count);
            let _ = checkpoint.set_item("cycle_count", candidate.checkpoint.cycle_count);
            let _ = checkpoint.set_item("version", candidate.checkpoint.version);
            let _ = item.set_item("checkpoint", checkpoint);

            let segment_out = PyDict::new_bound(py);
            let _ = segment_out.set_item("start_pc", candidate.segment.start_pc);
            let _ = segment_out.set_item("end_pc", candidate.segment.end_pc);
            let _ = segment_out.set_item("insn_delta", candidate.segment.insn_delta);
            let _ = segment_out.set_item("cycle_delta", candidate.segment.cycle_delta);
            let _ = segment_out.set_item("kind", candidate.segment.kind);
            let _ = item.set_item("segment", segment_out);

            let _ = out.append(item);
        }
        Ok(out)
    }

    /// Return the bounded checkpoint history for a selected runtime.
    #[pyo3(signature = (runtime_id=None))]
    pub(super) fn checkpoints<'py>(
        &self,
        py: Python<'py>,
        runtime_id: Option<usize>,
    ) -> Bound<'py, PyList> {
        let out = PyList::empty_bound(py);
        for (history_index, record) in self
            .checkpoints_for_runtime(runtime_id)
            .into_iter()
            .enumerate()
        {
            let checkpoint = PyDict::new_bound(py);
            let _ = checkpoint.set_item("history_index", history_index);
            let _ = checkpoint.set_item("runtime_id", record.runtime_id);
            let _ = checkpoint.set_item("version", record.checkpoint.version);
            let _ = checkpoint.set_item("entry_count", record.checkpoint.entry_count);
            let _ = checkpoint.set_item("pc", record.checkpoint.pc);
            let _ = checkpoint.set_item("insn_count", record.checkpoint.insn_count);
            let _ = checkpoint.set_item("cycle_count", record.checkpoint.cycle_count);
            let _ = checkpoint.set_item("breakpoint_count", record.checkpoint.breakpoint_count);
            let _ = checkpoint.set_item("watchpoint_count", record.checkpoint.watchpoint_count);
            let _ = checkpoint.set_item("byte_len", record.bytes.len());
            if let Some(connection) = &record.active_connection {
                let _ = checkpoint.set_item(
                    "active_connection",
                    (
                        connection.runtime_id,
                        connection.label.clone(),
                        connection.arch.clone(),
                        connection.mode.clone(),
                        connection.role.clone(),
                        connection.domain,
                        connection.active,
                    ),
                );
            }
            let _ = out.append(checkpoint);
        }
        out
    }

    /// Return the bounded replay cut-point history for a selected runtime.
    #[pyo3(signature = (runtime_id=None))]
    pub(super) fn cut_points<'py>(
        &self,
        py: Python<'py>,
        runtime_id: Option<usize>,
    ) -> Bound<'py, PyList> {
        let out = PyList::empty_bound(py);
        for (history_index, cut_point) in self
            .cut_points_for_runtime(runtime_id)
            .into_iter()
            .enumerate()
        {
            let cut = PyDict::new_bound(py);
            let _ = cut.set_item("history_index", history_index);
            let _ = cut.set_item("runtime_id", cut_point.runtime_id);
            let _ = cut.set_item("pc", cut_point.pc);
            let _ = cut.set_item("insn_count", cut_point.insn_count);
            let _ = cut.set_item("cycle_count", cut_point.cycle_count);
            let _ = cut.set_item("target", cut_point.target());
            let _ = cut.set_item("rendered_stop", cut_point.stop.render());
            if let Some(connection) = &cut_point.active_connection {
                let _ = cut.set_item(
                    "active_connection",
                    (
                        connection.runtime_id,
                        connection.label.clone(),
                        connection.arch.clone(),
                        connection.mode.clone(),
                        connection.role.clone(),
                        connection.domain,
                        connection.active,
                    ),
                );
            }
            let _ = out.append(cut);
        }
        out
    }

    /// Return the bounded execution-segment history for a selected runtime.
    #[pyo3(signature = (runtime_id=None))]
    pub(super) fn execution_segments<'py>(
        &self,
        py: Python<'py>,
        runtime_id: Option<usize>,
    ) -> Bound<'py, PyList> {
        let out = PyList::empty_bound(py);
        for (history_index, segment) in self
            .segments_for_runtime(runtime_id)
            .into_iter()
            .enumerate()
        {
            let seg = PyDict::new_bound(py);
            let _ = seg.set_item("history_index", history_index);
            let _ = seg.set_item("runtime_id", segment.runtime_id);
            let _ = seg.set_item("kind", segment.kind.clone());
            let _ = seg.set_item("requested_insns", segment.requested_insns);
            let _ = seg.set_item("start_pc", segment.start_pc);
            let _ = seg.set_item("end_pc", segment.end_pc);
            let _ = seg.set_item(
                "insn_delta",
                segment
                    .end_insn_count
                    .saturating_sub(segment.start_insn_count),
            );
            let _ = seg.set_item(
                "cycle_delta",
                segment
                    .end_cycle_count
                    .saturating_sub(segment.start_cycle_count),
            );
            let _ = seg.set_item("target", segment.target());
            let _ = seg.set_item("rendered_stop", segment.stop.render());
            let _ = out.append(seg);
        }
        out
    }
}

impl HelmSystem {
    pub(super) fn update_replay_plan_checkpoint_summary(
        out: &Bound<'_, PyDict>,
        checkpoint: &helm_debug::ReplayCheckpointSummary,
    ) {
        if let Some(checkpoint_any) = out.get_item("checkpoint").ok().flatten() {
            if let Ok(checkpoint_dict) = checkpoint_any.downcast::<PyDict>() {
                let _ = checkpoint_dict.set_item("insn_count", checkpoint.insn_count);
                let _ = checkpoint_dict.set_item("cycle_count", checkpoint.cycle_count);
            }
        }
    }

    pub(super) fn stop_reason_view(stop: &StopReason) -> helm_debug::RuntimeStopView {
        match stop {
            StopReason::Exit { code } => helm_debug::RuntimeStopView::Exit { code: *code },
            StopReason::Quantum => helm_debug::RuntimeStopView::Quantum,
            StopReason::Exception(e) => helm_debug::RuntimeStopView::Exception(e.to_string()),
            StopReason::Unsupported => helm_debug::RuntimeStopView::Unsupported,
            StopReason::Breakpoint => helm_debug::RuntimeStopView::JitBreakpoint { pc: None },
            StopReason::JitVerifyMismatch { pc } => {
                helm_debug::RuntimeStopView::JitVerifyMismatch { pc: Some(*pc) }
            }
        }
    }

    pub(super) fn current_debug_runtime_id(&self) -> Option<usize> {
        self.sim
            .as_ref()
            .and_then(helm_engine::HelmSim::active_debug_connection)
            .map(|conn| conn.runtime_id)
    }

    pub(super) fn push_cut_point(
        history: &mut Vec<helm_debug::ReplayCutPoint>,
        cut_point: helm_debug::ReplayCutPoint,
    ) {
        if history.len() >= CUT_POINT_HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(cut_point);
    }

    pub(super) fn push_segment(
        history: &mut Vec<helm_debug::ReplaySegment>,
        segment: helm_debug::ReplaySegment,
    ) {
        if history.len() >= SEGMENT_HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(segment);
    }

    pub(super) fn push_checkpoint_record(
        history: &mut Vec<helm_debug::ReplayCheckpointRecord>,
        checkpoint: helm_debug::ReplayCheckpointRecord,
    ) {
        if history.len() >= CHECKPOINT_HISTORY_LIMIT {
            history.remove(0);
        }
        history.push(checkpoint);
    }

    pub(super) fn capture_run_start(&self) -> Option<RunStartSnapshot> {
        self.sim.as_ref().map(|sim| RunStartSnapshot {
            pc: sim.debug_pc(),
            insn_count: sim.insns_retired(),
            cycle_count: sim.current_cycles(),
        })
    }

    pub(super) fn record_execution_segment(
        &mut self,
        kind: &str,
        requested_insns: u64,
        start: Option<RunStartSnapshot>,
        stop: &helm_debug::RuntimeStopState,
    ) {
        let Some(start) = start else {
            return;
        };
        let Some(sim) = self.sim.as_ref() else {
            return;
        };
        let runtime_id = self.current_debug_runtime_id();
        let segment = helm_debug::ReplaySegment::capture(
            runtime_id,
            sim.active_debug_connection(),
            kind,
            requested_insns,
            start.pc,
            sim.debug_pc(),
            start.insn_count,
            sim.insns_retired(),
            start.cycle_count,
            sim.current_cycles(),
            stop.clone(),
        );
        if let Some(runtime_id) = runtime_id {
            Self::push_segment(
                self.segment_history_by_runtime
                    .entry(runtime_id)
                    .or_default(),
                segment,
            );
        } else {
            Self::push_segment(&mut self.segment_history_default, segment);
        }
    }

    pub(super) fn record_checkpoint(&mut self, checkpoint: helm_debug::ReplayCheckpointRecord) {
        if let Some(runtime_id) = checkpoint.runtime_id {
            Self::push_checkpoint_record(
                self.checkpoint_history_by_runtime
                    .entry(runtime_id)
                    .or_default(),
                checkpoint,
            );
        } else {
            Self::push_checkpoint_record(&mut self.checkpoint_history_default, checkpoint);
        }
    }

    pub(super) fn record_stop_state(&mut self, stop: helm_debug::RuntimeStopState) {
        let runtime_id = self.current_debug_runtime_id();
        if let Some(sim) = self.sim.as_ref() {
            let cut_point = helm_debug::ReplayCutPoint::capture(
                runtime_id,
                sim.active_debug_connection(),
                sim.debug_pc(),
                sim.insns_retired(),
                sim.current_cycles(),
                stop.clone(),
            );
            if let Some(runtime_id) = runtime_id {
                Self::push_cut_point(
                    self.cut_points_by_runtime.entry(runtime_id).or_default(),
                    cut_point,
                );
            } else {
                Self::push_cut_point(&mut self.cut_points_default, cut_point);
            }
        }

        if let Some(runtime_id) = runtime_id {
            self.last_stop_by_runtime.insert(runtime_id, stop);
        } else {
            self.last_stop_default = stop;
        }
    }

    pub(super) fn stop_state_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> &helm_debug::RuntimeStopState {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .last_stop_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.last_stop_default),
            None => &self.last_stop_default,
        }
    }

    pub(super) fn cut_points_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> Vec<helm_debug::ReplayCutPoint> {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .cut_points_by_runtime
                .get(&runtime_id)
                .cloned()
                .unwrap_or_else(|| self.cut_points_default.clone()),
            None => self.cut_points_default.clone(),
        }
    }

    pub(super) fn latest_cut_point_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> Option<&helm_debug::ReplayCutPoint> {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .cut_points_by_runtime
                .get(&runtime_id)
                .and_then(|history| history.last())
                .or_else(|| self.cut_points_default.last()),
            None => self.cut_points_default.last(),
        }
    }

    pub(super) fn segments_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> Vec<helm_debug::ReplaySegment> {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .segment_history_by_runtime
                .get(&runtime_id)
                .cloned()
                .unwrap_or_else(|| self.segment_history_default.clone()),
            None => self.segment_history_default.clone(),
        }
    }

    pub(super) fn latest_segment_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> Option<&helm_debug::ReplaySegment> {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .segment_history_by_runtime
                .get(&runtime_id)
                .and_then(|history| history.last())
                .or_else(|| self.segment_history_default.last()),
            None => self.segment_history_default.last(),
        }
    }

    pub(super) fn checkpoints_for_runtime(
        &self,
        runtime_id: Option<usize>,
    ) -> Vec<helm_debug::ReplayCheckpointRecord> {
        match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .checkpoint_history_by_runtime
                .get(&runtime_id)
                .cloned()
                .unwrap_or_else(|| self.checkpoint_history_default.clone()),
            None => self.checkpoint_history_default.clone(),
        }
    }

    pub(super) fn selected_checkpoint_for_runtime(
        &self,
        runtime_id: Option<usize>,
        checkpoint_index: Option<usize>,
    ) -> Option<&helm_debug::ReplayCheckpointRecord> {
        let history = match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .checkpoint_history_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.checkpoint_history_default),
            None => &self.checkpoint_history_default,
        };
        match checkpoint_index {
            Some(index) => history.get(index),
            None => history.last(),
        }
    }

    pub(super) fn anchor_candidates_for_segment(
        &self,
        runtime_id: Option<usize>,
        segment_index: usize,
        segment: &helm_debug::ReplaySegment,
    ) -> Vec<(
        helm_debug::ReplayAnchorCandidate,
        &helm_debug::ReplayCheckpointRecord,
    )> {
        let history = match runtime_id
            .or(segment.runtime_id)
            .or_else(|| self.current_debug_runtime_id())
        {
            Some(runtime_id) => self
                .checkpoint_history_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.checkpoint_history_default),
            None => &self.checkpoint_history_default,
        };
        let candidates = helm_debug::ReplayAnchorCandidate::candidates_for_segment(
            segment_index,
            segment,
            history,
        );
        candidates
            .into_iter()
            .filter_map(|candidate| {
                history
                    .get(candidate.checkpoint_index)
                    .map(|record| (candidate, record))
            })
            .collect()
    }

    pub(super) fn recommended_anchor_for_segment(
        &self,
        runtime_id: Option<usize>,
        segment_index: usize,
        segment: &helm_debug::ReplaySegment,
    ) -> Option<(
        helm_debug::ReplayAnchorCandidate,
        &helm_debug::ReplayCheckpointRecord,
    )> {
        self.anchor_candidates_for_segment(runtime_id, segment_index, segment)
            .into_iter()
            .next()
    }

    pub(super) fn find_checkpoint_for_anchor(
        &self,
        runtime_id: Option<usize>,
        anchor: &helm_debug::ReplayAnchorSelection,
    ) -> Option<(usize, &helm_debug::ReplayCheckpointRecord)> {
        let history = match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .checkpoint_history_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.checkpoint_history_default),
            None => &self.checkpoint_history_default,
        };
        history.iter().enumerate().find(|(_, record)| {
            record.checkpoint.pc == anchor.checkpoint.pc
                && record.checkpoint.insn_count == anchor.checkpoint.insn_count
                && record.checkpoint.cycle_count == anchor.checkpoint.cycle_count
                && record.checkpoint.entry_count == anchor.checkpoint.entry_count
        })
    }

    pub(super) fn selected_segment_for_runtime(
        &self,
        runtime_id: Option<usize>,
        segment_index: Option<usize>,
    ) -> Option<&helm_debug::ReplaySegment> {
        let history = match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .segment_history_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.segment_history_default),
            None => &self.segment_history_default,
        };
        match segment_index {
            Some(index) => history.get(index),
            None => history.last(),
        }
    }

    pub(super) fn find_segment_for_anchor(
        &self,
        runtime_id: Option<usize>,
        anchor: &helm_debug::ReplayAnchorSelection,
    ) -> Option<(usize, &helm_debug::ReplaySegment)> {
        let history = match runtime_id.or_else(|| self.current_debug_runtime_id()) {
            Some(runtime_id) => self
                .segment_history_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.segment_history_default),
            None => &self.segment_history_default,
        };
        history.iter().enumerate().find(|(_, segment)| {
            segment.kind == anchor.segment_kind
                && segment.requested_insns == anchor.segment_requested_insns
                && segment.start_pc == anchor.segment_start_pc
                && segment.end_pc == anchor.segment_end_pc
                && segment.start_insn_count == anchor.segment_start_insn_count
                && segment.end_insn_count == anchor.segment_end_insn_count
                && segment.start_cycle_count == anchor.segment_start_cycle_count
                && segment.end_cycle_count == anchor.segment_end_cycle_count
        })
    }

    pub(super) fn matching_cut_point_for_segment(
        &self,
        runtime_id: Option<usize>,
        segment: &helm_debug::ReplaySegment,
    ) -> Option<&helm_debug::ReplayCutPoint> {
        let history = match runtime_id
            .or(segment.runtime_id)
            .or_else(|| self.current_debug_runtime_id())
        {
            Some(runtime_id) => self
                .cut_points_by_runtime
                .get(&runtime_id)
                .unwrap_or(&self.cut_points_default),
            None => &self.cut_points_default,
        };
        history.iter().rev().find(|cut_point| {
            cut_point.pc == segment.end_pc
                && cut_point.insn_count == segment.end_insn_count
                && cut_point.cycle_count == segment.end_cycle_count
        })
    }
}
