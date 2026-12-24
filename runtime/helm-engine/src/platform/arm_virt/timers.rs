//! Architected-timer injection for the ARM virt platform.

use std::sync::{Arc, Mutex};

use helm_platform::aarch64::virt::GICD_BASE;

use crate::address_space::HelmAddressSpace;
use crate::fs;
use crate::fs::FsState;
use helm_core::MemInterface;

/// Inject ARM generic timer PPIs into the GIC via `GICD_ISPENDR`/`GICD_ICPENDR`.
///
/// **Why MMIO and not `assert_irq`/`deassert_irq`?**
///
/// `GicState::assert_irq()` sets `physical_level[]`, which causes `cpu_eoi()` to
/// re-pend the interrupt immediately after the kernel's EOI write — even after
/// the kernel reprogrammed `CVAL` to a future deadline. The result is an infinite
/// timer ISR storm that locks up the boot.
///
/// Writing to `GICD_ISPENDR`/`ICPENDR` only touches `pending[]`, not
/// `physical_level[]`. After EOI the interrupt is fully quiesced; it re-fires
/// only when `check_timers` next finds the condition met. This matches the
/// approach used by the `../helm.git` reference implementation.
pub fn inject_timers_gicv2(
    a64: &mut helm_arch::Aarch64ArchState,
    fs: &mut FsState,
    sys_mem: &mut HelmAddressSpace,
) {
    const PTIMER_BIT: u64 = 1 << 30; // INTID 30 = PPI 14 (non-secure phys timer)
    const VTIMER_BIT: u64 = 1 << 27; // INTID 27 = PPI 11 (virtual timer)
    const HTIMER_BIT: u64 = 1 << 26; // INTID 26 = PPI 10 (hypervisor phys timer)
    const GICD_ISPENDR0: u64 = GICD_BASE + 0x200; // set-pending register[0]
    const GICD_ICPENDR0: u64 = GICD_BASE + 0x280; // clear-pending register[0]

    let (p_fire, v_fire, h_fire) = fs::check_timers(a64, fs);

    let ispendr = (if p_fire { PTIMER_BIT } else { 0 })
        | (if v_fire { VTIMER_BIT } else { 0 })
        | (if h_fire { HTIMER_BIT } else { 0 });
    let icpendr = (if p_fire { 0 } else { PTIMER_BIT })
        | (if v_fire { 0 } else { VTIMER_BIT })
        | (if h_fire { 0 } else { HTIMER_BIT });

    if ispendr != 0 {
        let _ = sys_mem.write(GICD_ISPENDR0, 4, ispendr, helm_core::AccessType::Store);
    }
    if icpendr != 0 {
        let _ = sys_mem.write(GICD_ICPENDR0, 4, icpendr, helm_core::AccessType::Store);
    }
}

/// Inject the timer PPIs of vCPU `vcpu_idx` for either GIC version.
///
/// GICv2's pending registers are banked by the GIC's active CPU, which is the
/// vCPU that ran last, not necessarily this one. Select `vcpu_idx` around the
/// write and put the previous CPU back (#83).
pub(crate) fn inject_timers_for_vcpu(
    a64: &mut helm_arch::Aarch64ArchState,
    fs: &mut FsState,
    gic: Option<&crate::session::HelmGic>,
    sys_mem: &mut HelmAddressSpace,
    vcpu_idx: usize,
) {
    match gic {
        Some(crate::session::HelmGic::V3(shared)) => {
            inject_timers_gicv3(a64, fs, shared, vcpu_idx);
        }
        Some(crate::session::HelmGic::V2(shared)) => {
            let previous = {
                let mut gic = shared.lock().unwrap();
                let previous = gic.active_cpu_idx;
                gic.set_active_cpu(vcpu_idx);
                previous
            };
            inject_timers_gicv2(a64, fs, sys_mem);
            shared.lock().unwrap().set_active_cpu(previous);
        }
        None => inject_timers_gicv2(a64, fs, sys_mem),
    }
}

/// Inject ARM generic timer PPIs into the vCPU-local GICv3 redistributor.
pub fn inject_timers_gicv3(
    a64: &mut helm_arch::Aarch64ArchState,
    fs: &mut FsState,
    gicv3: &Arc<Mutex<helm_hw_intc::GicV3SharedState>>,
    vcpu_idx: usize,
) {
    const PTIMER_BIT: u32 = 1 << 30;
    const VTIMER_BIT: u32 = 1 << 27;
    const HTIMER_BIT: u32 = 1 << 26;
    const MAINTENANCE_BIT: u32 = 1 << helm_arch::aarch64::vgic::MAINTENANCE_IRQ_PPI;

    let (p_fire, v_fire, h_fire) = fs::check_timers(a64, fs);
    let mut shared = gicv3.lock().unwrap();
    let Some(redist) = shared.redists.get_mut(vcpu_idx) else {
        return;
    };

    if p_fire {
        redist.sgi_ppi_pending |= PTIMER_BIT;
    } else {
        redist.sgi_ppi_pending &= !PTIMER_BIT;
    }
    if v_fire {
        redist.sgi_ppi_pending |= VTIMER_BIT;
    } else {
        redist.sgi_ppi_pending &= !VTIMER_BIT;
    }
    if h_fire {
        redist.sgi_ppi_pending |= HTIMER_BIT;
    } else {
        redist.sgi_ppi_pending &= !HTIMER_BIT;
    }

    if helm_arch::aarch64::vgic::maintenance_pending(a64) {
        redist.sgi_ppi_pending |= MAINTENANCE_BIT;
    } else {
        redist.sgi_ppi_pending &= !MAINTENANCE_BIT;
    }

    let _ = redist;
    shared.update_irq_line(vcpu_idx);
}
// ── Device index bookkeeping ──────────────────────────────────────────────────
