//! GICv2 virtualization extensions: the hypervisor control interface (GICH)
//! and the virtual CPU interface (GICV), ARM IHI0048B chapter 5.
//!
//! Each CPU interface owns a [`GicHypState`]: four list registers plus the
//! control registers. The hypervisor programs them through GICH; its guest
//! sees them through GICV, which behaves like a GICC. Both frames are banked
//! by the GIC's active CPU, like the banked GICC.
//!
//! The virtual interface drives two outputs per CPU:
//! - VIRQ, the [`GicCpuState::virq_line`](super::GicCpuState::virq_line)
//!   the scheduler samples into the PE's virtual IRQ input;
//! - the maintenance interrupt, PPI 25, level-sensitive on the physical GIC.
//!
//! Not modelled: the per-CPU GICH aliases at offset 0x1000 and up (they read
//! as zero), and virtual FIQs (`GICV_CTLR.FIQEn` is stored, but Group 0 is
//! still signalled as a virtual IRQ).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use helm_devices::Device;

use super::{GicSharedState, SPURIOUS_IRQ};

/// List registers per CPU interface, as on GIC-400 and QEMU's GICv2.
pub const GICH_NUM_LRS: usize = 4;
/// The maintenance interrupt, PPI 9.
pub const GICH_MAINTENANCE_IRQ: u32 = 25;

/// `GICH_VTR`: five priority bits, five preemption bits, four list registers.
const GICH_VTR_VALUE: u32 = (4 << 29) | (4 << 26) | (GICH_NUM_LRS as u32 - 1);
/// Returned by an acknowledge of a Group 1 interrupt through `GICV_IAR`
/// while `GICV_CTLR.AckCtl` is clear.
const SPURIOUS_GROUP1_IRQ: u32 = 1022;

const LR_VIRTUAL_ID: u32 = 0x3FF;
const LR_PHYSICAL_SHIFT: u32 = 10;
const LR_CPUID: u32 = 0x7 << 10;
const LR_EOI: u32 = 1 << 19;
const LR_PRIORITY_SHIFT: u32 = 23;
const LR_PENDING: u32 = 1 << 28;
const LR_ACTIVE: u32 = 1 << 29;
const LR_STATE: u32 = LR_PENDING | LR_ACTIVE;
const LR_GROUP1: u32 = 1 << 30;
const LR_HW: u32 = 1 << 31;

const HCR_EN: u32 = 1 << 0;
const HCR_UIE: u32 = 1 << 1;
const HCR_LRENPIE: u32 = 1 << 2;
const HCR_NPIE: u32 = 1 << 3;
const HCR_VGRP0EIE: u32 = 1 << 4;
const HCR_VGRP0DIE: u32 = 1 << 5;
const HCR_VGRP1EIE: u32 = 1 << 6;
const HCR_VGRP1DIE: u32 = 1 << 7;
const HCR_EOICOUNT_SHIFT: u32 = 27;
const HCR_WRITABLE: u32 = 0xFF | (0x1F << HCR_EOICOUNT_SHIFT);

const VMCR_GRP0_EN: u32 = 1 << 0;
const VMCR_GRP1_EN: u32 = 1 << 1;
const VMCR_ACK_CTL: u32 = 1 << 2;
const VMCR_EOI_MODE: u32 = 1 << 9;
/// The `GICV_CTLR` bits VMCR holds: the enables, AckCtl, FIQEn, CBPR, EOImode.
const VMCR_CTLR: u32 = 0x1F | VMCR_EOI_MODE;
const VMCR_ABP_SHIFT: u32 = 18;
const VMCR_BP_SHIFT: u32 = 21;
const VMCR_PRIMASK_SHIFT: u32 = 27;
const VMCR_WRITABLE: u32 = VMCR_CTLR | (0x3F << VMCR_ABP_SHIFT) | (0x1F << VMCR_PRIMASK_SHIFT);

/// Minimum binary points with five priority bits (IHI0048B §5.3.3).
const MIN_BPR: u32 = 2;
const MIN_ABPR: u32 = 3;

const MISR_EOI: u32 = 1 << 0;
const MISR_U: u32 = 1 << 1;
const MISR_LRENP: u32 = 1 << 2;
const MISR_NP: u32 = 1 << 3;
const MISR_VGRP0E: u32 = 1 << 4;
const MISR_VGRP0D: u32 = 1 << 5;
const MISR_VGRP1E: u32 = 1 << 6;
const MISR_VGRP1D: u32 = 1 << 7;

const IDLE_PRIORITY: u8 = 0xFF;

/// Per-CPU state of the GICv2 virtual interface.
#[derive(Debug, Clone, Default)]
pub struct GicHypState {
    /// `GICH_HCR`.
    pub hcr: u32,
    /// `GICH_VMCR`: the guest's `GICV_CTLR`, `PMR`, `BPR` and `ABPR`.
    pub vmcr: u32,
    /// `GICH_APR` / `GICV_APR0`: one bit per active group priority.
    pub apr: u32,
    /// `GICH_LR0..3`.
    pub lr: [u32; GICH_NUM_LRS],
}

fn lr_priority(lr: u32) -> u8 {
    (((lr >> LR_PRIORITY_SHIFT) & 0x1F) << 3) as u8
}

fn lr_is_group1(lr: u32) -> bool {
    lr & LR_GROUP1 != 0
}

impl GicHypState {
    fn enabled(&self) -> bool {
        self.hcr & HCR_EN != 0
    }

    fn pmr(&self) -> u8 {
        (((self.vmcr >> VMCR_PRIMASK_SHIFT) & 0x1F) << 3) as u8
    }

    fn group_enabled(&self, lr: u32) -> bool {
        let enable = if lr_is_group1(lr) {
            VMCR_GRP1_EN
        } else {
            VMCR_GRP0_EN
        };
        self.vmcr & enable != 0
    }

    /// The group-priority mask for `lr`: Group 0 uses BPR, Group 1 uses ABPR
    /// unless CBPR shares BPR.
    fn group_priority_mask(&self, lr: u32) -> u8 {
        const VMCR_CBPR: u32 = 1 << 4;
        let bpr = ((self.vmcr >> VMCR_BP_SHIFT) & 7).max(MIN_BPR);
        let shift = if lr_is_group1(lr) && self.vmcr & VMCR_CBPR == 0 {
            ((self.vmcr >> VMCR_ABP_SHIFT) & 7).max(MIN_ABPR)
        } else {
            bpr + 1
        };
        (0xFFu32 << shift) as u8
    }

    /// `GICV_RPR`: the highest active group priority, from `APR`.
    fn running_priority(&self) -> u8 {
        if self.apr == 0 {
            IDLE_PRIORITY
        } else {
            (self.apr.trailing_zeros() << 3) as u8
        }
    }

    /// The highest-priority pending list register the guest may see: its
    /// group enabled and its priority below `PMR`. Ties go to the lowest LR.
    fn highest_pending(&self) -> Option<usize> {
        if !self.enabled() {
            return None;
        }
        let pmr = self.pmr();
        let mut best: Option<(usize, u8)> = None;
        for (index, &lr) in self.lr.iter().enumerate() {
            if lr & LR_STATE != LR_PENDING || !self.group_enabled(lr) {
                continue;
            }
            let prio = lr_priority(lr);
            if prio < pmr && best.map_or(true, |(_, p)| prio < p) {
                best = Some((index, prio));
            }
        }
        best.map(|(index, _)| index)
    }

    /// The list register VIRQ signals now: the highest pending one, if its
    /// group priority preempts the running priority.
    fn signalled(&self) -> Option<usize> {
        let index = self.highest_pending()?;
        let lr = self.lr[index];
        (lr_priority(lr) & self.group_priority_mask(lr) < self.running_priority()).then_some(index)
    }

    /// `GICV_IAR` (`group1_alias == false`) or `GICV_AIAR` (`true`).
    fn acknowledge(&mut self, group1_alias: bool) -> u32 {
        let Some(index) = self.signalled() else {
            return SPURIOUS_IRQ;
        };
        let group1 = lr_is_group1(self.lr[index]);
        if group1_alias && !group1 {
            return SPURIOUS_IRQ;
        }
        if !group1_alias && group1 && self.vmcr & VMCR_ACK_CTL == 0 {
            return SPURIOUS_GROUP1_IRQ;
        }
        self.activate(index)
    }

    fn activate(&mut self, index: usize) -> u32 {
        let lr = self.lr[index];
        self.lr[index] = (lr & !LR_STATE) | LR_ACTIVE;
        let group_prio = lr_priority(lr) & self.group_priority_mask(lr);
        self.apr |= 1 << (group_prio >> 3);
        let id = lr & LR_VIRTUAL_ID;
        // A software SGI reports its source CPU in IAR[12:10].
        if lr & LR_HW == 0 && id < 16 {
            id | (lr & LR_CPUID)
        } else {
            id
        }
    }

    /// `GICV_EOIR`: drop the running priority and, unless EOImode splits it
    /// off to `GICV_DIR`, deactivate. Returns a physical INTID to deactivate.
    fn end_of_interrupt(&mut self, value: u32) -> Option<u32> {
        if self.apr != 0 {
            self.apr &= self.apr - 1;
        }
        if self.vmcr & VMCR_EOI_MODE == 0 {
            self.deactivate(value)
        } else {
            None
        }
    }

    /// Deactivate the active list register holding virtual INTID `value`.
    /// With none, count the EOI in `GICH_HCR.EOICount`. Returns the physical
    /// INTID a hardware list register hands back to the distributor.
    fn deactivate(&mut self, value: u32) -> Option<u32> {
        let id = value & LR_VIRTUAL_ID;
        let found = self
            .lr
            .iter()
            .position(|&lr| lr & LR_ACTIVE != 0 && lr & LR_VIRTUAL_ID == id);
        let Some(index) = found else {
            let count = ((self.hcr >> HCR_EOICOUNT_SHIFT) + 1) & 0x1F;
            self.hcr = (self.hcr & !(0x1F << HCR_EOICOUNT_SHIFT)) | (count << HCR_EOICOUNT_SHIFT);
            return None;
        };
        let lr = self.lr[index];
        self.lr[index] = lr & !LR_ACTIVE;
        (lr & LR_HW != 0).then_some((lr >> LR_PHYSICAL_SHIFT) & 0x3FF)
    }

    /// `GICH_EISR0`: invalid software LRs that asked for EOI maintenance.
    fn eisr(&self) -> u32 {
        self.lr_mask(|lr| lr & LR_STATE == 0 && lr & LR_HW == 0 && lr & LR_EOI != 0)
    }

    /// `GICH_ELRSR0`: list registers the hypervisor may reuse.
    fn elrsr(&self) -> u32 {
        self.lr_mask(|lr| lr & LR_STATE == 0 && (lr & LR_HW != 0 || lr & LR_EOI == 0))
    }

    fn lr_mask(&self, pick: impl Fn(u32) -> bool) -> u32 {
        self.lr
            .iter()
            .enumerate()
            .filter(|(_, &lr)| pick(lr))
            .fold(0, |mask, (index, _)| mask | (1 << index))
    }

    /// `GICH_MISR`.
    fn misr(&self) -> u32 {
        let hcr = self.hcr;
        let valid = self.lr.iter().filter(|&&lr| lr & LR_STATE != 0).count();
        let any_pending = self.lr.iter().any(|&lr| lr & LR_PENDING != 0);
        let grp0 = self.vmcr & VMCR_GRP0_EN != 0;
        let grp1 = self.vmcr & VMCR_GRP1_EN != 0;
        let mut misr = 0;
        if self.eisr() != 0 {
            misr |= MISR_EOI;
        }
        if hcr & HCR_UIE != 0 && valid <= 1 {
            misr |= MISR_U;
        }
        if hcr & HCR_LRENPIE != 0 && hcr >> HCR_EOICOUNT_SHIFT != 0 {
            misr |= MISR_LRENP;
        }
        if hcr & HCR_NPIE != 0 && !any_pending {
            misr |= MISR_NP;
        }
        if hcr & HCR_VGRP0EIE != 0 && grp0 {
            misr |= MISR_VGRP0E;
        }
        if hcr & HCR_VGRP0DIE != 0 && !grp0 {
            misr |= MISR_VGRP0D;
        }
        if hcr & HCR_VGRP1EIE != 0 && grp1 {
            misr |= MISR_VGRP1E;
        }
        if hcr & HCR_VGRP1DIE != 0 && !grp1 {
            misr |= MISR_VGRP1D;
        }
        misr
    }

    /// Whether the maintenance interrupt is asserted.
    fn maintenance(&self) -> bool {
        self.enabled() && self.misr() != 0
    }
}

impl GicSharedState {
    /// Recompute CPU `cpu_idx`'s VIRQ output and maintenance interrupt after
    /// its virtual interface changed.
    fn update_virtual_interface(&mut self, cpu_idx: usize) {
        let Some(cpu) = self.cpus.get_mut(cpu_idx) else {
            return;
        };
        cpu.virq_line
            .store(cpu.hyp.signalled().is_some(), Ordering::Release);
        let level = cpu.hyp.maintenance();
        cpu.maintenance_level = level;
        let bit = 1u32 << GICH_MAINTENANCE_IRQ;
        if level {
            cpu.private_pending |= bit;
        } else {
            cpu.private_pending &= !bit;
        }
        self.update_irq_line(cpu_idx);
    }

    /// Deactivate physical `intid` on behalf of a hardware list register.
    fn deactivate_physical(&mut self, cpu_idx: usize, intid: u32) {
        if intid >= 16 {
            self.cpu_eoi(cpu_idx, intid);
        }
    }
}

fn selected_cpu(s: &GicSharedState) -> usize {
    s.active_cpu_idx.min(s.cpus.len().saturating_sub(1))
}

/// GICH: the hypervisor's view of the virtual interface of the CPU that
/// accesses it.
pub struct Gicv2HypInterface {
    shared: Arc<Mutex<GicSharedState>>,
}

impl Gicv2HypInterface {
    /// A GICH frame banked by `shared.active_cpu_idx`.
    pub fn from_banked_shared(shared: Arc<Mutex<GicSharedState>>) -> Self {
        Self { shared }
    }
}

impl Device for Gicv2HypInterface {
    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        let s = self.shared.lock().unwrap();
        let hyp = &s.cpus[selected_cpu(&s)].hyp;
        let value = match offset {
            0x00 => hyp.hcr,
            0x04 => GICH_VTR_VALUE,
            0x08 => hyp.vmcr,
            0x10 => hyp.misr(),
            0x20 => hyp.eisr(),
            0x30 => hyp.elrsr(),
            0xF0 => hyp.apr,
            0x100..=0x10C => hyp.lr[((offset - 0x100) / 4) as usize],
            // EISR1, ELRSR1, the LRs this GIC does not have, and the per-CPU
            // aliases: RAZ.
            _ => 0,
        };
        u64::from(value)
    }

    fn write(&mut self, offset: u64, _size: usize, val: u64) {
        let val = val as u32;
        let mut s = self.shared.lock().unwrap();
        let cpu_idx = selected_cpu(&s);
        let hyp = &mut s.cpus[cpu_idx].hyp;
        match offset {
            0x00 => hyp.hcr = val & HCR_WRITABLE,
            0x08 => hyp.vmcr = val & VMCR_WRITABLE,
            0xF0 => hyp.apr = val,
            0x100..=0x10C => hyp.lr[((offset - 0x100) / 4) as usize] = val,
            _ => return,
        }
        s.update_virtual_interface(cpu_idx);
    }

    fn region_size(&self) -> u64 {
        0x1_0000
    }
}

/// GICV: the guest's GICC, backed by the list registers of the CPU that
/// accesses it.
pub struct Gicv2VirtCpuInterface {
    shared: Arc<Mutex<GicSharedState>>,
}

impl Gicv2VirtCpuInterface {
    /// A GICV frame banked by `shared.active_cpu_idx`.
    pub fn from_banked_shared(shared: Arc<Mutex<GicSharedState>>) -> Self {
        Self { shared }
    }
}

impl Device for Gicv2VirtCpuInterface {
    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        let mut s = self.shared.lock().unwrap();
        let cpu_idx = selected_cpu(&s);
        let hyp = &mut s.cpus[cpu_idx].hyp;
        let value = match offset {
            0x00 => hyp.vmcr & VMCR_CTLR,
            0x04 => u32::from(hyp.pmr()),
            0x08 => ((hyp.vmcr >> VMCR_BP_SHIFT) & 7).max(MIN_BPR),
            0x0C | 0x20 => {
                let id = hyp.acknowledge(offset == 0x20);
                s.update_virtual_interface(cpu_idx);
                return u64::from(id);
            }
            0x14 => u32::from(hyp.running_priority()),
            0x18 | 0x28 => hyp
                .highest_pending()
                .map_or(SPURIOUS_IRQ, |index| hyp.lr[index] & LR_VIRTUAL_ID),
            0x1C => ((hyp.vmcr >> VMCR_ABP_SHIFT) & 7).max(MIN_ABPR),
            0xD0 => hyp.apr,
            // GICV_IIDR: as GICC_IIDR.
            0xFC => 0x0102_0043,
            _ => 0,
        };
        u64::from(value)
    }

    fn write(&mut self, offset: u64, _size: usize, val: u64) {
        let val = val as u32;
        let mut s = self.shared.lock().unwrap();
        let cpu_idx = selected_cpu(&s);
        let hyp = &mut s.cpus[cpu_idx].hyp;
        let physical = match offset {
            0x00 => {
                hyp.vmcr = (hyp.vmcr & !VMCR_CTLR) | (val & VMCR_CTLR);
                None
            }
            0x04 => {
                let mask = 0x1F << VMCR_PRIMASK_SHIFT;
                hyp.vmcr = (hyp.vmcr & !mask) | (((val >> 3) & 0x1F) << VMCR_PRIMASK_SHIFT);
                None
            }
            0x08 => {
                let mask = 7 << VMCR_BP_SHIFT;
                hyp.vmcr = (hyp.vmcr & !mask) | ((val & 7).max(MIN_BPR) << VMCR_BP_SHIFT);
                None
            }
            0x1C => {
                let mask = 7 << VMCR_ABP_SHIFT;
                hyp.vmcr = (hyp.vmcr & !mask) | ((val & 7).max(MIN_ABPR) << VMCR_ABP_SHIFT);
                None
            }
            0x10 | 0x24 => hyp.end_of_interrupt(val),
            0xD0 => {
                hyp.apr = val;
                None
            }
            0x1000 => hyp.deactivate(val),
            _ => return,
        };
        if let Some(intid) = physical {
            s.deactivate_physical(cpu_idx, intid);
        }
        s.update_virtual_interface(cpu_idx);
    }

    fn region_size(&self) -> u64 {
        0x1_0000
    }
}

#[cfg(test)]
mod tests;
