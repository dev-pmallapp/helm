#![allow(missing_docs)]

mod checkpoint;
mod debug;
mod observe;
mod parse;
mod regs;
mod stats;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use helm_debug::Inspectable;
use helm_engine::{HelmSim, StopReason};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};

use crate::simobject::SimObject;
use crate::spy::HelmSpy;

pub(crate) use parse::{parse_gic_version, parse_mode, parse_timing};

const CUT_POINT_HISTORY_LIMIT: usize = 8;
const SEGMENT_HISTORY_LIMIT: usize = 8;
const CHECKPOINT_HISTORY_LIMIT: usize = 8;

#[cfg(feature = "instrumentation")]
pub(crate) type NativeTriggerStateHandle = helm_debug::NativeTriggerState;

#[cfg(not(feature = "instrumentation"))]
pub(crate) struct NativeTriggerStateHandle;

#[derive(Clone, Copy)]
struct RunStartSnapshot {
    pc: u64,
    insn_count: u64,
    cycle_count: u64,
}

fn warn_deprecated_api(py: Python<'_>, message: &str) -> PyResult<()> {
    let warnings = py.import_bound("warnings")?;
    warnings.call_method1(
        "warn",
        (
            message,
            py.get_type_bound::<pyo3::exceptions::PyDeprecationWarning>(),
        ),
    )?;
    Ok(())
}

/// Top-level simulation container.
///
/// Before `instantiate()`: holds config fields (timing, mode, ipc).
/// After `instantiate()`: wraps a live `HelmSim` with register access and run().
#[pyclass(name = "System", extends = SimObject)]
pub struct HelmSystem {
    #[pyo3(get, set)]
    pub timing: String,
    #[pyo3(get, set)]
    pub mode: String,
    #[pyo3(get, set)]
    pub ipc: f64,
    #[pyo3(get, set)]
    pub num_cpus: usize,
    #[pyo3(get, set)]
    pub gic_version: String,

    pub(crate) sim: Option<HelmSim>,
    pub(crate) exited: bool,
    pub(crate) exit_code_val: i32,
    pub(crate) plugins: Vec<Box<dyn helm_engine::helm_plugin::api::HelmPlugin>>,
    #[cfg_attr(not(feature = "instrumentation"), allow(dead_code))]
    pub(crate) breakpoints: Option<Arc<Mutex<helm_debug::BreakpointEngine>>>,
    #[cfg_attr(not(feature = "instrumentation"), allow(dead_code))]
    pub(crate) watchpoints: Option<Arc<Mutex<helm_debug::WatchpointEngine>>>,
    #[cfg_attr(not(feature = "instrumentation"), allow(dead_code))]
    pub(crate) native_trigger_state: Option<Arc<Mutex<NativeTriggerStateHandle>>>,
    pub(crate) last_stop_default: helm_debug::RuntimeStopState,
    pub(crate) last_stop_by_runtime: HashMap<usize, helm_debug::RuntimeStopState>,
    pub(crate) cut_points_default: Vec<helm_debug::ReplayCutPoint>,
    pub(crate) cut_points_by_runtime: HashMap<usize, Vec<helm_debug::ReplayCutPoint>>,
    pub(crate) segment_history_default: Vec<helm_debug::ReplaySegment>,
    pub(crate) segment_history_by_runtime: HashMap<usize, Vec<helm_debug::ReplaySegment>>,
    pub(crate) checkpoint_history_default: Vec<helm_debug::ReplayCheckpointRecord>,
    pub(crate) checkpoint_history_by_runtime:
        HashMap<usize, Vec<helm_debug::ReplayCheckpointRecord>>,
}

#[pymethods]
impl HelmSystem {
    #[new]
    #[pyo3(signature = (name, *, timing = "virtual", mode = "se", ipc = 4.0, num_cpus = 1, gic_version = "v3"))]
    fn new(
        name: &str,
        timing: &str,
        mode: &str,
        ipc: f64,
        num_cpus: usize,
        gic_version: &str,
    ) -> (Self, SimObject) {
        (
            HelmSystem {
                timing: timing.into(),
                mode: mode.into(),
                ipc,
                num_cpus: num_cpus.max(1),
                gic_version: gic_version.into(),
                sim: None,
                exited: false,
                exit_code_val: 0,
                plugins: Vec::new(),
                breakpoints: None,
                watchpoints: None,
                native_trigger_state: None,
                last_stop_default: helm_debug::RuntimeStopState::default(),
                last_stop_by_runtime: HashMap::new(),
                cut_points_default: Vec::new(),
                cut_points_by_runtime: HashMap::new(),
                segment_history_default: Vec::new(),
                segment_history_by_runtime: HashMap::new(),
                checkpoint_history_default: Vec::new(),
                checkpoint_history_by_runtime: HashMap::new(),
            },
            SimObject::new(name),
        )
    }

    /// Freeze config and create all Rust simulation objects.
    ///
    /// After building the simulator, wires back-references from child
    /// device pyclasses (Cpu, GicV2, Pl011) so that live state inspection
    /// methods like `system.cpu.xn(n)` work.
    fn instantiate(slf: Py<Self>, py: Python<'_>) -> PyResult<()> {
        // Phase 1: build the simulator (needs mutable borrow).
        {
            let system_ref = slf.borrow_mut(py);
            crate::instantiate::instantiate_system(system_ref, py)?;
        }
        // Phase 2: wire back-references (needs Py<HelmSystem> handle,
        // mutable borrow released by the block above).
        crate::instantiate::wire_device_back_refs(&slf, py)?;
        // Phase 3: walk the SimObject tree and register every
        // child's stats producers under its canonical dot-path. The
        // walker derives the path from the SimObject child name, so
        // any future producer migration is opt-in by adding a match
        // arm in `register_stats_for_child`.
        crate::instantiate::register_stats_producers(&slf, py)
    }

    // ── Simulation control ───────────────────────────────────────────────────

    /// Run up to `max_insns` guest instructions.
    fn run(&mut self, max_insns: u64) -> String {
        if self.exited {
            return format!("exit:{}", self.exit_code_val);
        }
        self.clear_native_trigger_hits();
        let start = self.capture_run_start();
        let Some(sim) = self.sim.as_mut() else {
            let stop = helm_debug::RuntimeStopState {
                stop: helm_debug::RuntimeStopView::ErrorNotInstantiated,
                last_native_hit: None,
            };
            let rendered = stop.render();
            self.record_stop_state(stop);
            return rendered;
        };
        let stop = match sim.run(max_insns) {
            StopReason::Exit { code } => {
                self.exited = true;
                self.exit_code_val = code;
                helm_debug::RuntimeStopView::Exit { code }
            }
            StopReason::Breakpoint => {
                helm_debug::RuntimeStopView::JitBreakpoint { pc: Some(sim.pc()) }
            }
            other => Self::stop_reason_view(&other),
        };
        let stop = helm_debug::RuntimeStopState {
            stop,
            last_native_hit: self.native_trigger_hit_snapshot(None),
        };
        let rendered = stop.render();
        self.record_execution_segment("run", max_insns, start, &stop);
        self.record_stop_state(stop);
        rendered
    }

    /// Enable or disable the JIT backend.
    ///
    /// With `split_wx=True` the JIT code is mapped twice (RW and RX views of
    /// one memfd) so no page is writable and executable at once, like QEMU's
    /// `-accel tcg,split-wx=on`. Raises `RuntimeError` if that cannot be set
    /// up, for example when `vm.memfd_noexec=2`.
    #[cfg(feature = "jit")]
    #[pyo3(signature = (enabled, split_wx = false))]
    fn set_jit(&mut self, enabled: bool, split_wx: bool) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_split_wx(split_wx);
        sim.set_jit(enabled)
            .map_err(pyo3::exceptions::PyRuntimeError::new_err)
    }

    /// Force interpreter fallback for PCs in [start, end).
    #[cfg(feature = "jit")]
    fn set_jit_interp_range(&mut self, start: u64, end: u64) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_interp_range(start, end);
        Ok(())
    }

    /// Use JIT ONLY for PCs in [start, end); everything else uses interpreter.
    #[cfg(feature = "jit")]
    fn set_jit_only_range(&mut self, start: u64, end: u64) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_only_range(start, end);
        Ok(())
    }

    /// Verify every cached JIT block against the interpreter.
    ///
    /// Each block that exits normally is re-run through the interpreter from
    /// the same entry state and the architectural results compared. Mismatches
    /// are logged (with the block disassembled) and delivered on the
    /// `jit.verify` probe.
    ///
    /// By default the run continues afterwards with the JIT's result, so every
    /// later mismatch is downstream noise. Pass `stop=True` to halt on the
    /// first one: `run_jit()` then returns `"jit_verify_mismatch"` with the
    /// simulator parked on the offending block.
    #[cfg(feature = "jit")]
    #[pyo3(signature = (enable, stop=false))]
    fn set_jit_verify(&mut self, enable: bool, stop: bool) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_verify(enable);
        sim.set_jit_verify_stop(enable && stop);
        Ok(())
    }

    /// Run up to `max_insns` using the JIT backend.
    #[cfg(feature = "jit")]
    fn run_jit(&mut self, max_insns: u64) -> String {
        if self.exited {
            return format!("exit:{}", self.exit_code_val);
        }
        self.clear_native_trigger_hits();
        let start = self.capture_run_start();
        let Some(sim) = self.sim.as_mut() else {
            let stop = helm_debug::RuntimeStopState {
                stop: helm_debug::RuntimeStopView::ErrorNotInstantiated,
                last_native_hit: None,
            };
            let rendered = stop.render();
            self.record_stop_state(stop);
            return rendered;
        };
        let stop = match sim.run_jit(max_insns) {
            StopReason::Exit { code } => {
                self.exited = true;
                self.exit_code_val = code;
                helm_debug::RuntimeStopView::Exit { code }
            }
            StopReason::Breakpoint => {
                helm_debug::RuntimeStopView::JitBreakpoint { pc: Some(sim.pc()) }
            }
            other => Self::stop_reason_view(&other),
        };
        let stop = helm_debug::RuntimeStopState {
            stop,
            last_native_hit: self.native_trigger_hit_snapshot(None),
        };
        let rendered = stop.render();
        self.record_execution_segment("run_jit", max_insns, start, &stop);
        self.record_stop_state(stop);
        rendered
    }

    // ── ELF / Kernel loading ─────────────────────────────────────────────────

    // ── JIT debug/trace ──────────────────────────────────────────────────

    /// Add a JIT breakpoint at `pc`. The JIT loop will stop with "breakpoint"
    /// when it reaches this address.
    #[cfg(feature = "jit")]
    fn add_jit_breakpoint(&mut self, pc: u64) -> PyResult<bool> {
        let sim = self.require_sim()?;
        Ok(sim.add_jit_breakpoint(pc))
    }

    /// Remove a JIT breakpoint at `pc`.
    #[cfg(feature = "jit")]
    fn remove_jit_breakpoint(&mut self, pc: u64) -> PyResult<bool> {
        let sim = self.require_sim()?;
        Ok(sim.remove_jit_breakpoint(pc))
    }

    /// Remove all JIT breakpoints.
    #[cfg(feature = "jit")]
    fn clear_jit_breakpoints(&mut self) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.clear_jit_breakpoints();
        Ok(())
    }

    /// Set a JIT trace window. Events are only emitted when the window is
    /// active. All parameters are optional.
    ///
    /// Args:
    ///     start_pc: Start emitting events when PC reaches this address.
    ///     stop_pc: Stop emitting events when PC reaches this address.
    ///     start_insn: Start after this many guest instructions retired.
    ///     stop_insn: Stop after this many guest instructions retired.
    ///     max_events: Maximum number of block-execute events to emit.
    #[cfg(feature = "jit")]
    #[pyo3(signature = (start_pc=None, stop_pc=None, start_insn=None, stop_insn=None, max_events=None))]
    fn set_jit_trace_window(
        &mut self,
        start_pc: Option<u64>,
        stop_pc: Option<u64>,
        start_insn: Option<u64>,
        stop_insn: Option<u64>,
        max_events: Option<u64>,
    ) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_trace_window(helm_engine::JitTraceWindow {
            start_pc,
            start_insn,
            stop_pc,
            stop_insn,
            max_events,
        });
        Ok(())
    }

    /// Remove the JIT trace window (events always pass through).
    #[cfg(feature = "jit")]
    fn clear_jit_trace_window(&mut self) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.clear_jit_trace_window();
        Ok(())
    }

    /// Start a blocking GDB Remote Serial Protocol server on localhost.
    ///
    /// This serves the current simulator state directly. The initial bridge
    /// supports register/memory access, single-step, continue, and software
    /// breakpoint packets backed by the simulator's JIT breakpoint path.
    #[pyo3(signature = (port=9001))]
    fn serve_gdb(&mut self, port: u16) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.serve_gdb(port).map_err(crate::errors::debug_error)
    }

    /// List debug-connection-capable runtimes in the current machine/session.
    fn debug_connections(&self) -> Vec<(usize, String, String, Option<String>, String, u8, bool)> {
        self.sim.as_ref().map_or_else(Vec::new, |sim| {
            sim.debug_connections()
                .into_iter()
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
                })
                .collect()
        })
    }

    /// Return the active debug connection/runtime, if any.
    fn active_debug_connection<'py>(&self, py: Python<'py>) -> Bound<'py, PyDict> {
        let out = PyDict::new_bound(py);
        if let Some(sim) = &self.sim {
            if let Some(conn) = sim.active_debug_connection() {
                let _ = out.set_item("runtime_id", conn.runtime_id);
                let _ = out.set_item("label", conn.label);
                let _ = out.set_item("arch", conn.arch);
                let _ = out.set_item("mode", conn.mode);
                let _ = out.set_item("role", conn.role);
                let _ = out.set_item("domain", conn.domain);
                let _ = out.set_item("active", conn.active);
            }
        }
        out
    }

    /// Select which runtime the generic debug connections should target.
    fn select_debug_connection(&mut self, runtime_id: usize) -> PyResult<bool> {
        let sim = self.require_sim()?;
        Ok(sim.select_debug_connection(runtime_id))
    }

    /// Force the JIT to use interpreter fallback for every block.
    /// This enables per-instruction plugin/probe delivery at the cost of
    /// JIT performance.
    #[cfg(feature = "jit")]
    fn set_jit_force_interpreter(&mut self, force: bool) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_jit_force_interpreter(force);
        Ok(())
    }
    /// Load a static AArch64 ELF binary and configure SE mode.
    #[pyo3(signature = (binary, argv=None, envp=None))]
    fn load_elf(
        &mut self,
        binary: &str,
        argv: Option<Vec<String>>,
        envp: Option<Vec<String>>,
    ) -> PyResult<()> {
        let sim = self.require_sim()?;
        let argv_strings = argv.unwrap_or_else(|| {
            vec![std::path::Path::new(binary)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()]
        });
        let envp_strings = envp.unwrap_or_else(|| {
            vec![
                "HOME=/tmp".into(),
                "TERM=dumb".into(),
                "PATH=/usr/bin:/bin".into(),
                "LANG=C".into(),
                "USER=helm".into(),
            ]
        });
        let argv_refs: Vec<&str> = argv_strings.iter().map(String::as_str).collect();
        let envp_refs: Vec<&str> = envp_strings.iter().map(String::as_str).collect();

        sim.load_aarch64_elf(binary, &argv_refs, &envp_refs)
            .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string()))
    }

    /// Load an ARM64 Linux kernel Image and configure FS mode.
    #[pyo3(signature = (kernel, dtb=None, dtb_bytes=None, initrd=None, append=None, num_cpus=1, gic_version="v3", boot_el=None))]
    fn load_kernel(
        &mut self,
        kernel: &str,
        dtb: Option<&str>,
        dtb_bytes: Option<Vec<u8>>,
        initrd: Option<&str>,
        append: Option<&str>,
        num_cpus: usize,
        gic_version: &str,
        boot_el: Option<u8>,
    ) -> PyResult<()> {
        let sim = self.require_sim()?;
        let gic_version = parse_gic_version(gic_version)?;
        match (dtb, dtb_bytes) {
            (Some(path), None) => sim
                .load_aarch64_kernel(kernel, path, initrd, append, num_cpus, gic_version, boot_el)
                .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string())),
            (None, None) => sim
                .load_aarch64_kernel_auto_dtb(
                    kernel,
                    initrd,
                    append,
                    num_cpus,
                    gic_version,
                    boot_el,
                )
                .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string())),
            (None, Some(bytes)) => sim
                .load_aarch64_kernel_dtb_bytes(
                    kernel,
                    &bytes,
                    initrd,
                    append,
                    num_cpus,
                    gic_version,
                    boot_el,
                )
                .map_err(|err| pyo3::exceptions::PyRuntimeError::new_err(err.to_string())),
            (Some(_), Some(_)) => Err(pyo3::exceptions::PyValueError::new_err(
                "pass either dtb or dtb_bytes, not both",
            )),
        }
    }

    /// Set the ARM CPU core model.
    ///
    /// `arch_version` overrides the model's Arm architecture version
    /// (`"v8.3"`, `"v9.3"`, ...), which decides the pointer authentication the
    /// CPU advertises; `pauth` picks its algorithm, `"qarma5"` (default) or
    /// `"qarma3"` (Armv8.7 and up).
    #[pyo3(signature = (model, arch_version = None, pauth = None))]
    fn set_cpu_model(
        &mut self,
        model: &str,
        arch_version: Option<&str>,
        pauth: Option<&str>,
    ) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_cpu_model_with(model, arch_version, pauth)
            .map_err(|e| {
                pyo3::exceptions::PyValueError::new_err(format!(
                    "{e}. Valid: generic, cortex-a53, cortex-a55, cortex-a73, \
                 neoverse-n1, cortex-a78, cortex-x1, cortex-a510, cortex-a710"
                ))
            })
    }

    /// Set virtual-time scale factor (default 1). Higher values speed up
    /// delay loops by advancing the tick counter faster per instruction.
    fn set_tick_scale(&mut self, scale: u64) -> PyResult<()> {
        let sim = self.require_sim()?;
        sim.set_tick_scale(scale);
        Ok(())
    }

    /// Share the host directory `path` with the guest as a virtio-9p PCI
    /// function (QEMU `-virtfs`, #192). Call after `load_kernel()` and before
    /// the first `run()`: the guest finds the function when it enumerates
    /// PCI. The kernel must have been loaded with the Rust-generated DTB
    /// (no `dtb`/`dtb_bytes`), which describes the PCI host and its MSI frame.
    ///
    /// The guest mounts it with
    /// `mount -t 9p -o trans=virtio,version=9p2000.L <mount_tag> /mnt`.
    #[pyo3(signature = (path, mount_tag="host0", readonly=false, bus=0, slot=6, function=0, base=None))]
    #[allow(clippy::too_many_arguments)]
    fn add_virtio_9p(
        &mut self,
        path: &str,
        mount_tag: &str,
        readonly: bool,
        bus: u8,
        slot: u8,
        function: u8,
        base: Option<u64>,
    ) -> PyResult<()> {
        let base = base.unwrap_or(helm_platform::aarch64::virt::PCIE_MMIO_BASE + 0x40_0000);
        let sim = self.require_sim()?;
        sim.with_system_memory_mut(|sys_mem| {
            helm_engine::platform::arm_virt::install_arm_virt_pci_virtio_9p(
                sys_mem,
                bus,
                slot,
                function,
                base,
                std::path::Path::new(path),
                mount_tag,
                readonly,
            )
        })
        .ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(
                "add_virtio_9p requires a loaded AArch64 FS system (call load_kernel() first)",
            )
        })?
        .map_err(|err| pyo3::exceptions::PyValueError::new_err(err.to_string()))
    }
}

impl HelmSystem {
    pub(crate) fn require_sim(&mut self) -> PyResult<&mut HelmSim> {
        self.sim.as_mut().ok_or_else(|| {
            pyo3::exceptions::PyRuntimeError::new_err(
                "operation requires an instantiated system (call instantiate() or build_simulation())",
            )
        })
    }
}

impl Drop for HelmSystem {
    fn drop(&mut self) {
        self.finish();
    }
}
