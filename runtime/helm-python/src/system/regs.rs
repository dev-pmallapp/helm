use pyo3::prelude::*;

use super::*;

#[pymethods]
impl HelmSystem {
    // ── Register access ──────────────────────────────────────────────────────

    #[getter]
    fn pc(&self) -> u64 {
        self.sim.as_ref().map_or(0, helm_engine::HelmSim::debug_pc)
    }

    #[getter]
    fn sp(&self) -> u64 {
        self.xn(31)
    }

    #[getter]
    fn current_sp(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(helm_engine::HelmSim::debug_sp)
            .unwrap_or(0)
    }

    fn xn(&self, n: usize) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.debug_read_gpr(n))
            .unwrap_or(0)
    }

    fn vn(&self, n: usize) -> (u64, u64) {
        self.sim
            .as_ref()
            .and_then(|s| s.debug_vn(n))
            .unwrap_or((0, 0))
    }

    #[getter]
    fn nzcv(&self) -> u32 {
        self.sim
            .as_ref()
            .and_then(helm_engine::HelmSim::debug_nzcv)
            .unwrap_or(0)
    }

    #[getter]
    fn current_el(&self) -> u8 {
        self.sim
            .as_ref()
            .and_then(helm_engine::HelmSim::debug_current_el)
            .unwrap_or(0)
    }

    #[getter]
    fn daif(&self) -> u32 {
        self.sim
            .as_ref()
            .and_then(helm_engine::HelmSim::debug_daif)
            .unwrap_or(0)
    }

    #[getter]
    fn esr_el1(&self) -> u32 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.esr_el1)
    }

    #[getter]
    fn far_el1(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.far_el1)
    }

    #[getter]
    fn elr_el1(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.elr_el1)
    }

    #[getter]
    fn esr_el2(&self) -> u32 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.esr_el2)
    }

    #[getter]
    fn far_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.far_el2)
    }

    #[getter]
    fn elr_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.elr_el2)
    }

    /// IPA (bits 47:12, as architecturally encoded in bits 39:4) of the most
    /// recent stage-2 abort. Pair with `esr_el2` to tell a stage-2 fault from a
    /// stage-1 one when debugging an EL2 payload.
    #[getter]
    fn hpfar_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.hpfar_el2)
    }

    #[getter]
    fn hcr_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.hcr_el2)
    }

    #[getter]
    fn vttbr_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.vttbr_el2)
    }

    #[getter]
    fn vtcr_el2(&self) -> u64 {
        self.sim
            .as_ref()
            .and_then(|s| s.a64_state())
            .map_or(0, |s| s.vtcr_el2)
    }
}
