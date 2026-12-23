//! Simulator build request, frozen config and `build_simulator*` entry points.

use crate::engine::HelmEngine;
use crate::platform::arm_virt;
use crate::sim::HelmSim;
use crate::timing_mem::TimingMemModelConfig;
use crate::{ExecMode, Isa};
use helm_platform::BuiltInPlatform;
use helm_timing::{AccurateTiming, IntervalTiming, TimingModel, VirtualTiming};

// ── build_simulator ───────────────────────────────────────────────────────────

/// Constructor called from configuration code (or Rust tests).
pub fn build_simulator_from_request(request: SimulatorBuildRequest) -> HelmSim {
    let SimulatorBuildRequest {
        isa,
        mode,
        timing,
        platform,
        mem_base,
        mem_size,
        built_in_num_cpus,
        built_in_gic_version,
    } = request;

    match timing {
        TimingChoice::VirtualTiming { ipc } => {
            HelmSim::VirtualTiming(maybe_realize_builtin_platform(
                HelmEngine::new(isa, mode, VirtualTiming::new(ipc), mem_base, mem_size),
                platform,
                built_in_num_cpus,
                built_in_gic_version,
            ))
        }
        TimingChoice::IntervalTiming {
            ipc,
            interval_len,
            mem_model,
        } => HelmSim::IntervalTiming(maybe_realize_builtin_platform(
            HelmEngine::new(
                isa,
                mode,
                IntervalTiming::new(ipc, interval_len),
                mem_base,
                mem_size,
            )
            .with_timing_mem_model_config(mem_model),
            platform,
            built_in_num_cpus,
            built_in_gic_version,
        )),
        TimingChoice::AccurateTiming => HelmSim::AccurateTiming(maybe_realize_builtin_platform(
            HelmEngine::new(isa, mode, AccurateTiming::default(), mem_base, mem_size),
            platform,
            built_in_num_cpus,
            built_in_gic_version,
        )),
    }
}

/// Compatibility constructor called from older scalar-argument call sites.
///
/// `mem_base` and `mem_size` define the flat guest-physical memory window.
pub fn build_simulator(
    isa: Isa,
    mode: ExecMode,
    timing: TimingChoice,
    mem_base: u64,
    mem_size: usize,
) -> HelmSim {
    build_simulator_from_request(SimulatorBuildRequest::new(
        isa, mode, timing, mem_base, mem_size,
    ))
}

/// Timing configuration passed to `build_simulator`.
#[derive(Debug, Clone, Copy)]
pub enum TimingChoice {
    VirtualTiming {
        ipc: f64,
    },
    IntervalTiming {
        ipc: f64,
        interval_len: u64,
        mem_model: TimingMemModelConfig,
    },
    AccurateTiming,
}

/// Frozen request for constructing one simulator instance.
///
/// This is the shared typed build input between configuration/discovery code
/// and the engine-side constructor. It narrows the construction boundary away
/// from ad hoc scalar argument plumbing.
#[derive(Debug, Clone, Copy)]
pub struct SimulatorBuildRequest {
    /// Selected guest ISA.
    pub isa: Isa,
    /// Requested execution mode.
    pub mode: ExecMode,
    /// Timing model configuration.
    pub timing: TimingChoice,
    /// Optional built-in platform to realize for system-mode execution.
    pub platform: Option<BuiltInPlatform>,
    /// Requested guest-visible RAM base.
    pub mem_base: u64,
    /// Requested guest-visible RAM size in bytes.
    pub mem_size: usize,
    /// Built-in platform CPU count hint used when realizing default system boards.
    pub built_in_num_cpus: usize,
    /// Built-in platform GIC version hint used when realizing default arm-virt boards.
    pub built_in_gic_version: arm_virt::ArmVirtGicVersion,
}

impl SimulatorBuildRequest {
    pub fn new(
        isa: Isa,
        mode: ExecMode,
        timing: TimingChoice,
        mem_base: u64,
        mem_size: usize,
    ) -> Self {
        Self {
            isa,
            mode,
            timing,
            platform: None,
            mem_base,
            mem_size,
            built_in_num_cpus: 1,
            built_in_gic_version: arm_virt::ArmVirtGicVersion::V3,
        }
    }

    pub fn with_platform(mut self, platform: BuiltInPlatform) -> Self {
        self.platform = Some(platform);
        self
    }

    pub fn with_arm_virt_defaults(
        mut self,
        num_cpus: usize,
        gic_version: arm_virt::ArmVirtGicVersion,
    ) -> Self {
        self.built_in_num_cpus = num_cpus.max(1);
        self.built_in_gic_version = gic_version;
        self
    }
}

/// Frozen simulator config after discovery and validation, before construction.
#[derive(Debug, Clone)]
pub struct FrozenSimulatorConfig {
    /// Scalar simulator build request.
    pub request: SimulatorBuildRequest,
    /// Discovered built-in mappings preserved for later projection.
    pub mappings: Vec<helm_platform::BuiltInMappedDevice>,
}

pub(crate) fn maybe_realize_builtin_platform<T: TimingModel>(
    mut engine: HelmEngine<T>,
    platform: Option<BuiltInPlatform>,
    built_in_num_cpus: usize,
    built_in_gic_version: arm_virt::ArmVirtGicVersion,
) -> HelmEngine<T> {
    let Some(platform) = platform else {
        return engine;
    };

    match (engine.isa, engine.mode, platform) {
        (Isa::AArch64, ExecMode::System, BuiltInPlatform::ArmVirt) => {
            let mem_mib = engine.mem_size.div_ceil(1024 * 1024).max(1);
            engine
                .install_arm_virt_board(
                    mem_mib,
                    built_in_num_cpus,
                    built_in_gic_version,
                    Box::new(arm_virt::StdioCharBackend::new()),
                )
                .expect("built-in arm-virt realization should succeed");
            engine
        }
        _ => engine,
    }
}
