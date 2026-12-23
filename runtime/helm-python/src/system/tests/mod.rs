use super::*;
use helm_engine::{build_simulator, ExecMode, Isa, TimingChoice, TimingMemModelConfig};

mod checkpoint;
mod debug;
mod replay;
mod state;
mod timing;

pub(super) fn system_with_sim(sim: HelmSim) -> HelmSystem {
    HelmSystem {
        timing: "virtual".into(),
        mode: "functional".into(),
        ipc: 1.0,
        num_cpus: 1,
        gic_version: "v3".into(),
        sim: Some(sim),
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
    }
}
