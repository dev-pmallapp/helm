use crate::HelmSim;
use crate::StopReason;
impl HelmSim {
    /// Enable or disable the JIT backend.
    ///
    /// # Errors
    /// The JIT code arena could not be mapped; the JIT stays disabled.
    pub fn set_jit(&mut self, enabled: bool) -> Result<(), String> {
        match self {
            Self::VirtualTiming(e) => e.set_jit(enabled),
            Self::IntervalTiming(e) => e.set_jit(enabled),
            Self::AccurateTiming(e) => e.set_jit(enabled),
        }
    }

    /// Map the JIT code arena split-wx (RW and RX views of one memfd) instead
    /// of one RWX mapping. Takes effect for the next [`Self::set_jit`].
    pub fn set_jit_split_wx(&mut self, on: bool) {
        match self {
            Self::VirtualTiming(e) => e.set_jit_split_wx(on),
            Self::IntervalTiming(e) => e.set_jit_split_wx(on),
            Self::AccurateTiming(e) => e.set_jit_split_wx(on),
        }
    }

    /// Override shared JIT runtime policy knobs for this simulator instance.
    pub fn set_jit_runtime_config(&mut self, config: helm_jit::runtime::JitRuntimeConfig) {
        match self {
            Self::VirtualTiming(e) => e.set_jit_runtime_config(config),
            Self::IntervalTiming(e) => e.set_jit_runtime_config(config),
            Self::AccurateTiming(e) => e.set_jit_runtime_config(config),
        }
    }

    /// Run with JIT if enabled, otherwise fall back to interpreter.
    pub fn run_jit(&mut self, max_insns: u64) -> StopReason {
        match self {
            Self::VirtualTiming(e) => e.run_jit(max_insns),
            Self::IntervalTiming(e) => e.run_jit(max_insns),
            Self::AccurateTiming(e) => e.run_jit(max_insns),
        }
    }
}

// ── JIT debug forwarding on HelmSim ─────────────────────────────────────────

impl HelmSim {
    /// Add a JIT breakpoint at `pc`. Returns `true` if newly inserted.
    pub fn add_jit_breakpoint(&mut self, pc: u64) -> bool {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.add_breakpoint(pc),
            Self::IntervalTiming(e) => e.jit_debug.add_breakpoint(pc),
            Self::AccurateTiming(e) => e.jit_debug.add_breakpoint(pc),
        }
    }

    /// Remove a JIT breakpoint at `pc`. Returns `true` if it existed.
    pub fn remove_jit_breakpoint(&mut self, pc: u64) -> bool {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.remove_breakpoint(pc),
            Self::IntervalTiming(e) => e.jit_debug.remove_breakpoint(pc),
            Self::AccurateTiming(e) => e.jit_debug.remove_breakpoint(pc),
        }
    }

    /// Remove all JIT breakpoints.
    pub fn clear_jit_breakpoints(&mut self) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.clear_breakpoints(),
            Self::IntervalTiming(e) => e.jit_debug.clear_breakpoints(),
            Self::AccurateTiming(e) => e.jit_debug.clear_breakpoints(),
        }
    }

    /// Configure the JIT trace window (PC range and/or instruction count bounds).
    pub fn set_jit_trace_window(&mut self, window: helm_jit::debug::JitTraceWindow) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.set_trace_window(window),
            Self::IntervalTiming(e) => e.jit_debug.set_trace_window(window),
            Self::AccurateTiming(e) => e.jit_debug.set_trace_window(window),
        }
    }

    /// Remove the JIT trace window.
    pub fn clear_jit_trace_window(&mut self) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.clear_trace_window(),
            Self::IntervalTiming(e) => e.jit_debug.clear_trace_window(),
            Self::AccurateTiming(e) => e.jit_debug.clear_trace_window(),
        }
    }

    /// Set a PC range where JIT falls back to interpreter (for debugging).
    pub fn set_jit_interp_range(&mut self, start: u64, end: u64) {
        match self {
            Self::VirtualTiming(e) => e.jit_interp_range = Some((start, end)),
            Self::IntervalTiming(e) => e.jit_interp_range = Some((start, end)),
            Self::AccurateTiming(e) => e.jit_interp_range = Some((start, end)),
        }
    }

    /// Set a PC range where ONLY JIT is used; everything else uses interpreter.
    pub fn set_jit_only_range(&mut self, start: u64, end: u64) {
        match self {
            Self::VirtualTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
            Self::IntervalTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
            Self::AccurateTiming(e) => {
                e.jit_interp_range = Some((start, end));
                e.jit_interp_invert = true;
            }
        }
    }

    /// Force the JIT to use interpreter fallback for every block
    /// (enables per-instruction plugin/probe delivery).
    pub fn set_jit_force_interpreter(&mut self, force: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.force_interpreter = force,
            Self::IntervalTiming(e) => e.jit_debug.force_interpreter = force,
            Self::AccurateTiming(e) => e.jit_debug.force_interpreter = force,
        }
    }

    pub fn set_jit_verify(&mut self, enable: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.verify = enable,
            Self::IntervalTiming(e) => e.jit_debug.verify = enable,
            Self::AccurateTiming(e) => e.jit_debug.verify = enable,
        }
    }

    /// Stop the run on the first verification mismatch instead of restoring
    /// the JIT's state and continuing. Implies nothing on its own — pair it
    /// with [`Self::set_jit_verify`].
    pub fn set_jit_verify_stop(&mut self, enable: bool) {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.verify_stop = enable,
            Self::IntervalTiming(e) => e.jit_debug.verify_stop = enable,
            Self::AccurateTiming(e) => e.jit_debug.verify_stop = enable,
        }
    }

    /// Total instructions retired through the JIT debug controller.
    pub fn jit_debug_insns_retired(&self) -> u64 {
        match self {
            Self::VirtualTiming(e) => e.jit_debug.insns_retired(),
            Self::IntervalTiming(e) => e.jit_debug.insns_retired(),
            Self::AccurateTiming(e) => e.jit_debug.insns_retired(),
        }
    }
}
