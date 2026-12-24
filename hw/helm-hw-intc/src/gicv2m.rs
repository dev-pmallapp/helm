//! GICv2m MSI frame (Arm "Server Base System Architecture", appendix E).
//!
//! The frame tells the guest which SPIs it may use as message-signalled
//! interrupts and where to write them: a PCI function signals MSI number `n`
//! by writing `n` to `MSI_SETSPI_NS` (frame + 0x40). Linux finds the frame
//! through an `arm,gic-v2m-frame` device-tree node and uses it for PCI
//! MSI/MSI-X whenever the GIC has no ITS — the case for both helm GIC models.
//!
//! In helm, PCI functions do not perform that write through the address
//! space: the PCI transport hands `(address, data)` to the platform's MSI
//! sink, which pends the SPI. The frame is therefore only the guest-visible
//! description: `MSI_TYPER` and the ID registers. A CPU store to
//! `MSI_SETSPI_NS` is ignored (no guest uses it; Linux never does).
//!
//! The frame knows its SPI window, never its own base address (design rule 4).

use helm_devices::Device;

/// `MSI_TYPER`: `BASE_SPI[25:16]`, `NUMBER_SPIS[9:0]`.
pub const V2M_MSI_TYPER: u64 = 0x008;
/// `MSI_SETSPI_NS`: write the SPI INTID to signal it.
pub const V2M_MSI_SETSPI_NS: u64 = 0x040;
/// `MSI_IIDR`: implementer identification.
pub const V2M_MSI_IIDR: u64 = 0xFCC;
/// Size of one frame.
pub const V2M_FRAME_SIZE: u64 = 0x1000;

/// One GICv2m MSI frame advertising `num_spis` SPIs from `base_spi`.
#[derive(Debug, Clone, Copy)]
pub struct GicV2mFrame {
    base_spi: u32,
    num_spis: u32,
}

impl GicV2mFrame {
    /// A frame for SPIs `base_spi .. base_spi + num_spis` (INTIDs).
    pub fn new(base_spi: u32, num_spis: u32) -> Self {
        Self { base_spi, num_spis }
    }
}

impl Device for GicV2mFrame {
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let word = match offset & !3 {
            V2M_MSI_TYPER => {
                (u64::from(self.base_spi & 0x3FF) << 16) | u64::from(self.num_spis & 0x3FF)
            }
            // IIDR 0: not one of the implementations Linux applies quirks to.
            _ => 0,
        };
        let shift = (offset & 3) * 8;
        let mask = if size >= 4 {
            u64::from(u32::MAX)
        } else {
            (1u64 << (size * 8)) - 1
        };
        (word >> shift) & mask
    }

    fn write(&mut self, _offset: u64, _size: usize, _val: u64) {}

    fn region_size(&self) -> u64 {
        V2M_FRAME_SIZE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typer_reports_the_spi_window() {
        let mut f = GicV2mFrame::new(144, 64);
        assert_eq!(f.read(V2M_MSI_TYPER, 4), (144 << 16) | 64);
        assert_eq!(f.read(V2M_MSI_IIDR, 4), 0);
        assert_eq!(f.read(V2M_MSI_SETSPI_NS, 4), 0);
        assert_eq!(f.region_size(), 0x1000);
    }
}
