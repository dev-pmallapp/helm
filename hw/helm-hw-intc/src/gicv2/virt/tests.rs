//! GICv2 virtualization extensions (#128).
//!
//! The GICv2 model had no GICH or GICV frame at all, so a hypervisor that
//! sizes its list registers from `GICH_VTR` read zero and gave up: L4Re's
//! uvmm panics "GIC implements fewer virtual line registers than required"
//! on `--gic-version v2`. These tests pin the architected behaviour of both
//! frames (IHI0048B chapter 5) at the device level.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use helm_devices::Device;

use super::{Gicv2HypInterface, Gicv2VirtCpuInterface, GICH_MAINTENANCE_IRQ};
use crate::gicv2::{build_gicv2_mp, GicSharedState};

const GICH_HCR: u64 = 0x00;
const GICH_VTR: u64 = 0x04;
const GICH_VMCR: u64 = 0x08;
const GICH_MISR: u64 = 0x10;
const GICH_EISR0: u64 = 0x20;
const GICH_ELRSR0: u64 = 0x30;
const GICH_LR0: u64 = 0x100;

const GICV_PMR: u64 = 0x04;
const GICV_IAR: u64 = 0x0C;
const GICV_EOIR: u64 = 0x10;
const GICV_RPR: u64 = 0x14;
const GICV_HPPIR: u64 = 0x18;

const HCR_EN: u32 = 1 << 0;
const HCR_UIE: u32 = 1 << 1;
const VMCR_GRP0_EN: u32 = 1 << 0;
const VMCR_PMR_OPEN: u32 = 0x1F << 27;
const MISR_EOI: u32 = 1 << 0;
const MISR_U: u32 = 1 << 1;

const LR_PENDING: u32 = 1 << 28;
const LR_ACTIVE: u32 = 1 << 29;
const LR_STATE: u32 = LR_PENDING | LR_ACTIVE;
const LR_EOI: u32 = 1 << 19;
const LR_HW: u32 = 1 << 31;

/// A software list register for `vintid` at `prio` with the given state bits.
fn lr(vintid: u32, prio: u8, bits: u32) -> u32 {
    vintid | ((u32::from(prio) >> 3) << 23) | bits
}

struct Rig {
    shared: Arc<Mutex<GicSharedState>>,
    gich: Gicv2HypInterface,
    gicv: Gicv2VirtCpuInterface,
}

impl Rig {
    fn new(num_cpus: usize) -> Self {
        let (_gicd, _giccs, _lines, shared) = build_gicv2_mp(128, num_cpus);
        Self {
            gich: Gicv2HypInterface::from_banked_shared(Arc::clone(&shared)),
            gicv: Gicv2VirtCpuInterface::from_banked_shared(Arc::clone(&shared)),
            shared,
        }
    }

    /// Interface on, Group 0 enabled, priority mask fully open.
    fn enabled(num_cpus: usize) -> Self {
        let mut rig = Self::new(num_cpus);
        rig.gich.write(GICH_HCR, 4, u64::from(HCR_EN));
        rig.gich
            .write(GICH_VMCR, 4, u64::from(VMCR_GRP0_EN | VMCR_PMR_OPEN));
        rig
    }

    fn on_cpu(&self, cpu: usize) {
        self.shared.lock().unwrap().set_active_cpu(cpu);
    }

    fn gich_read(&mut self, offset: u64) -> u32 {
        self.gich.read(offset, 4) as u32
    }

    fn gicv_read(&mut self, offset: u64) -> u32 {
        self.gicv.read(offset, 4) as u32
    }

    fn virq(&self, cpu: usize) -> bool {
        self.shared
            .lock()
            .unwrap()
            .virq_line(cpu)
            .expect("every CPU interface has a VIRQ line")
            .load(Ordering::Acquire)
    }

    fn maintenance_pending(&self, cpu: usize) -> bool {
        self.shared.lock().unwrap().private_pending_for_cpu(cpu) & (1 << GICH_MAINTENANCE_IRQ) != 0
    }
}

#[test]
fn gich_vtr_reports_four_list_registers_and_five_priority_bits() {
    let mut rig = Rig::new(1);
    let vtr = rig.gich_read(GICH_VTR);
    assert_eq!(vtr & 0x3F, 3, "ListRegs is the number of LRs minus one");
    assert_eq!(vtr >> 29, 4, "PRIbits: five priority bits");
    assert_eq!((vtr >> 26) & 7, 4, "PREbits: five preemption bits");
}

#[test]
fn list_registers_vmcr_and_hcr_read_back_what_the_hypervisor_wrote() {
    let mut rig = Rig::new(1);
    rig.gich.write(GICH_HCR, 4, u64::from(HCR_EN | HCR_UIE));
    rig.gich
        .write(GICH_VMCR, 4, u64::from(VMCR_GRP0_EN | VMCR_PMR_OPEN));
    for n in 0..4u64 {
        rig.gich.write(
            GICH_LR0 + 4 * n,
            4,
            u64::from(lr(32 + n as u32, 0xA0, LR_PENDING)),
        );
    }
    assert_eq!(rig.gich_read(GICH_HCR), HCR_EN | HCR_UIE);
    assert_eq!(rig.gich_read(GICH_VMCR), VMCR_GRP0_EN | VMCR_PMR_OPEN);
    for n in 0..4u64 {
        assert_eq!(
            rig.gich_read(GICH_LR0 + 4 * n),
            lr(32 + n as u32, 0xA0, LR_PENDING)
        );
    }
    assert_eq!(rig.gicv_read(GICV_PMR), 0xF8, "GICV_PMR is VMCR.VMPriMask");
}

#[test]
fn empty_list_registers_are_all_flagged_in_elrsr() {
    let mut rig = Rig::new(1);
    assert_eq!(rig.gich_read(GICH_ELRSR0), 0xF);
    rig.gich
        .write(GICH_LR0 + 4, 4, u64::from(lr(33, 0xA0, LR_PENDING)));
    assert_eq!(rig.gich_read(GICH_ELRSR0), 0xD);
}

#[test]
fn pending_list_register_raises_virq_and_is_acknowledged_through_gicv_iar() {
    let mut rig = Rig::enabled(1);
    assert!(!rig.virq(0));
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(27, 0xA0, LR_PENDING)));
    assert!(rig.virq(0), "a pending LR signals VIRQ");
    assert_eq!(rig.gicv_read(GICV_HPPIR), 27);

    assert_eq!(rig.gicv_read(GICV_IAR), 27);
    assert_eq!(
        rig.gich_read(GICH_LR0) & LR_STATE,
        LR_ACTIVE,
        "pending -> active"
    );
    assert_eq!(rig.gicv_read(GICV_RPR), 0xA0);
    assert!(!rig.virq(0), "nothing left to signal");
    assert_eq!(rig.gicv_read(GICV_IAR), 1023);
}

#[test]
fn virq_stays_low_while_the_interface_is_disabled_or_the_priority_is_masked() {
    let mut rig = Rig::new(1);
    rig.gich
        .write(GICH_VMCR, 4, u64::from(VMCR_GRP0_EN | VMCR_PMR_OPEN));
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(27, 0xA0, LR_PENDING)));
    assert!(!rig.virq(0), "GICH_HCR.En is clear");
    assert_eq!(rig.gicv_read(GICV_IAR), 1023);

    rig.gich.write(GICH_HCR, 4, u64::from(HCR_EN));
    assert!(rig.virq(0));
    rig.gicv.write(GICV_PMR, 4, 0xA0);
    assert!(!rig.virq(0), "priority 0xA0 is not below PMR 0xA0");
    assert_eq!(rig.gicv_read(GICV_IAR), 1023);
    rig.gicv.write(GICV_PMR, 4, 0xA8);
    assert_eq!(rig.gicv_read(GICV_IAR), 27);
}

#[test]
fn eoir_deactivates_an_eoi_list_register_and_raises_eoi_maintenance() {
    let mut rig = Rig::enabled(1);
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(40, 0xA0, LR_PENDING | LR_EOI)));
    assert_eq!(rig.gicv_read(GICV_IAR), 40);
    assert!(!rig.maintenance_pending(0));

    rig.gicv.write(GICV_EOIR, 4, 40);
    assert_eq!(rig.gich_read(GICH_LR0) & LR_STATE, 0, "active -> invalid");
    assert_eq!(rig.gicv_read(GICV_RPR), 0xFF, "priority dropped");
    assert_eq!(rig.gich_read(GICH_EISR0), 1);
    assert_eq!(
        rig.gich_read(GICH_ELRSR0) & 1,
        0,
        "not free until EOI is handled"
    );
    assert_eq!(rig.gich_read(GICH_MISR) & MISR_EOI, MISR_EOI);
    assert!(rig.maintenance_pending(0), "PPI 25 is raised");

    // The hypervisor consumes the LR: maintenance drops, the LR is free.
    rig.gich.write(GICH_LR0, 4, 0);
    assert_eq!(rig.gich_read(GICH_EISR0), 0);
    assert_eq!(rig.gich_read(GICH_ELRSR0) & 1, 1);
    assert!(!rig.maintenance_pending(0));
}

#[test]
fn eoir_of_a_list_register_without_eoi_frees_it_silently() {
    let mut rig = Rig::enabled(1);
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(40, 0xA0, LR_PENDING)));
    assert_eq!(rig.gicv_read(GICV_IAR), 40);
    rig.gicv.write(GICV_EOIR, 4, 40);
    assert_eq!(rig.gich_read(GICH_LR0) & LR_STATE, 0);
    assert_eq!(rig.gich_read(GICH_EISR0), 0);
    assert_eq!(rig.gich_read(GICH_ELRSR0) & 1, 1);
    assert_eq!(rig.gich_read(GICH_MISR), 0);
    assert!(!rig.maintenance_pending(0));
}

#[test]
fn underflow_maintenance_fires_once_at_most_one_list_register_is_valid() {
    let mut rig = Rig::enabled(1);
    rig.gich.write(GICH_HCR, 4, u64::from(HCR_EN | HCR_UIE));
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(40, 0xA0, LR_PENDING)));
    rig.gich
        .write(GICH_LR0 + 4, 4, u64::from(lr(41, 0xB0, LR_PENDING)));
    assert_eq!(rig.gich_read(GICH_MISR) & MISR_U, 0, "two valid LRs");
    assert!(!rig.maintenance_pending(0));

    assert_eq!(rig.gicv_read(GICV_IAR), 40);
    rig.gicv.write(GICV_EOIR, 4, 40);
    assert_eq!(
        rig.gich_read(GICH_MISR) & MISR_U,
        MISR_U,
        "one valid LR left"
    );
    assert!(rig.maintenance_pending(0));
}

#[test]
fn hardware_list_register_deactivates_its_physical_interrupt() {
    let mut rig = Rig::enabled(1);
    {
        let mut s = rig.shared.lock().unwrap();
        s.dist.active[1] |= 1 << (40 - 32);
    }
    let hw = lr(40, 0xA0, LR_PENDING | LR_HW) | (40 << 10);
    rig.gich.write(GICH_LR0, 4, u64::from(hw));
    assert_eq!(rig.gicv_read(GICV_IAR), 40);
    rig.gicv.write(GICV_EOIR, 4, 40);
    assert_eq!(
        rig.shared.lock().unwrap().dist.active[1] & (1 << (40 - 32)),
        0,
        "the guest's EOI deactivates physical INTID 40"
    );
    assert_eq!(
        rig.gich_read(GICH_ELRSR0) & 1,
        1,
        "a hardware LR frees at once"
    );
    assert!(!rig.maintenance_pending(0));
}

#[test]
fn gich_and_gicv_are_banked_per_cpu() {
    let mut rig = Rig::enabled(2);
    rig.on_cpu(1);
    rig.gich.write(GICH_HCR, 4, u64::from(HCR_EN));
    rig.gich
        .write(GICH_VMCR, 4, u64::from(VMCR_GRP0_EN | VMCR_PMR_OPEN));
    rig.gich
        .write(GICH_LR0, 4, u64::from(lr(27, 0xA0, LR_PENDING)));
    assert!(rig.virq(1));
    assert!(!rig.virq(0));

    rig.on_cpu(0);
    assert_eq!(
        rig.gich_read(GICH_LR0),
        0,
        "CPU 0 sees its own list registers"
    );
    assert_eq!(rig.gicv_read(GICV_IAR), 1023);

    rig.on_cpu(1);
    assert_eq!(rig.gicv_read(GICV_IAR), 27);
}
