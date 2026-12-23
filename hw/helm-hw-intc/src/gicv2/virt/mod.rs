//! GICv2 virtualization extensions: the hypervisor control interface (GICH)
//! and the virtual CPU interface (GICV), ARM IHI0048B chapter 5.
//!
//! Not implemented yet (#128): both frames read as zero and ignore writes.

use std::sync::{Arc, Mutex};

use helm_devices::Device;

use super::GicSharedState;

/// List registers per CPU interface, as on GIC-400 and QEMU's GICv2.
pub const GICH_NUM_LRS: usize = 4;
/// The maintenance interrupt, PPI 9.
pub const GICH_MAINTENANCE_IRQ: u32 = 25;

/// Per-CPU state of the GICv2 virtual interface.
#[derive(Debug, Clone, Default)]
pub struct GicHypState {
    pub hcr: u32,
    pub vmcr: u32,
    pub apr: u32,
    pub lr: [u32; GICH_NUM_LRS],
}

/// GICH: the hypervisor's view of the virtual interface of the CPU that
/// accesses it.
pub struct Gicv2HypInterface {
    #[allow(dead_code)]
    shared: Arc<Mutex<GicSharedState>>,
}

impl Gicv2HypInterface {
    /// A GICH frame banked by `shared.active_cpu_idx`.
    pub fn from_banked_shared(shared: Arc<Mutex<GicSharedState>>) -> Self {
        Self { shared }
    }
}

impl Device for Gicv2HypInterface {
    fn read(&mut self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn write(&mut self, _offset: u64, _size: usize, _val: u64) {}

    fn region_size(&self) -> u64 {
        0x1_0000
    }
}

/// GICV: the guest's GICC, backed by the list registers of the CPU that
/// accesses it.
pub struct Gicv2VirtCpuInterface {
    #[allow(dead_code)]
    shared: Arc<Mutex<GicSharedState>>,
}

impl Gicv2VirtCpuInterface {
    /// A GICV frame banked by `shared.active_cpu_idx`.
    pub fn from_banked_shared(shared: Arc<Mutex<GicSharedState>>) -> Self {
        Self { shared }
    }
}

impl Device for Gicv2VirtCpuInterface {
    fn read(&mut self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn write(&mut self, _offset: u64, _size: usize, _val: u64) {}

    fn region_size(&self) -> u64 {
        0x1_0000
    }
}

#[cfg(test)]
mod tests;
