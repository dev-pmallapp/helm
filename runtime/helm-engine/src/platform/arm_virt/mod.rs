//! ARM virt platform — QEMU-compatible address map and device wiring.
//!
//! Devices:
//! - GICv2 Distributor at 0x0800_0000  (4 KiB)
//! - GICv2 CPU Interface at 0x0801_0000 (4 KiB)
//! - GICv2 hypervisor interface (GICH) at 0x0803_0000 and virtual CPU
//!   interface (GICV) at 0x0804_0000
//! - PL011 UART at 0x0900_0000         (4 KiB)
//! - RAM at 0x4000_0000
//!
//! The GIC distributor and CPU interface share state via `Arc<Mutex<>>` and
//! a single `Arc<AtomicBool>` IRQ line that the FS step loop polls each step.

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmVirtGicVersion {
    V2,
    V3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmVirtBootPolicy {
    ImageDefault,
    El1,
    El2,
    El3,
}

impl ArmVirtBootPolicy {
    fn resolve(self, image_boot_el: u8) -> u8 {
        match self {
            Self::ImageDefault => image_boot_el,
            Self::El1 => 1,
            Self::El2 => 2,
            Self::El3 => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ArmVirtBootPolicyError {
    #[error("unsupported arm-virt boot EL {0} (expected 1, 2, or 3)")]
    UnsupportedBootEl(u8),
}

pub fn arm_virt_boot_policy_from_override(
    boot_el: Option<u8>,
) -> Result<ArmVirtBootPolicy, ArmVirtBootPolicyError> {
    match boot_el {
        None => Ok(ArmVirtBootPolicy::ImageDefault),
        Some(1) => Ok(ArmVirtBootPolicy::El1),
        Some(2) => Ok(ArmVirtBootPolicy::El2),
        Some(3) => Ok(ArmVirtBootPolicy::El3),
        Some(other) => Err(ArmVirtBootPolicyError::UnsupportedBootEl(other)),
    }
}

mod build;
mod console_mux;
mod pci;
#[cfg(unix)]
mod raw_tty;
mod stdio;
#[cfg(test)]
mod tests;
mod timers;
mod virtio;

pub use build::*;
pub use pci::*;
pub use stdio::*;
pub use timers::*;
pub use virtio::*;
