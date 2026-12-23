//! Live derivation of read-only EL2 virtual-interrupt status registers.
//!
//! GICv3 expects `ICH_MISR_EL2`, `ICH_EISR_EL2`, and `ICH_ELRSR_EL2` to be
//! read-as-derived from the writable list-register / control register state
//! (`ICH_LR<n>_EL2`, `ICH_HCR_EL2`, `ICH_VMCR_EL2`). An EL2 hypervisor
//! polls these every world-switch to decide whether to deliver a
//! maintenance interrupt to itself, so reporting them as zero — as the
//! prior stub did — masks every real maintenance event.
//!
//! This module computes those derivations from
//! [`crate::aarch64::Aarch64ArchState`]. The intent is to keep the sysreg
//! dispatcher free of the bit-field shuffling and to keep the field layout
//! co-located with focused unit tests.
//!
//! # `ICH_LR<n>_EL2` field layout
//! - bits 63:62 = `State` (00 Invalid, 01 Pending, 10 Active, 11 P+A)
//! - bit 61    = `HW`     (1 = hardware physical IRQ tracked, 0 = SW only)
//! - bit 60    = `Group`  (0 = Group 0, 1 = Group 1)
//! - bits 55:48 = `Priority`
//! - bit 41    = `EOI`    (only meaningful when `HW=0`)
//! - bits 31:0 = `vINTID`
//!
//! # `ICH_HCR_EL2` field layout (subset used here)
//! - bit 0 `En`        — virtual CPU interface enable
//! - bit 1 `UIE`       — underflow maintenance interrupt enable
//! - bit 2 `LRENPIE`   — list-register-entry-not-present maintenance enable
//! - bit 3 `NPIE`      — no-pending maintenance enable
//! - bit 4 `VGrp0EIE`  — vgroup0-enabled maintenance enable
//! - bit 5 `VGrp0DIE`  — vgroup0-disabled maintenance enable
//! - bit 6 `VGrp1EIE`  — vgroup1-enabled maintenance enable
//! - bit 7 `VGrp1DIE`  — vgroup1-disabled maintenance enable
//! - bits 31:27 `EOIcount` (5-bit saturating counter of EOI maintenance)
//!
//! # `ICH_VMCR_EL2` field layout (subset used here)
//! - bit 0 `VENG0` — virtual Group-0 enable
//! - bit 1 `VENG1` — virtual Group-1 enable

use crate::aarch64::arch_state::Aarch64ArchState;

/// Total number of list registers Helm models. Must match the array length
/// in `Aarch64ArchState::ich_lr_el2` and the `ICH_VTR_EL2.ListRegs` value
/// reported by the sysreg dispatcher.
pub const ICH_LR_COUNT: usize = 16;

// ICH_LR.State encoding.
const LR_STATE_INVALID: u64 = 0b00;
const LR_STATE_PENDING: u64 = 0b01;
#[cfg_attr(not(test), allow(dead_code))]
const LR_STATE_ACTIVE: u64 = 0b10;
const LR_STATE_PEND_ACTIVE: u64 = 0b11;

// ICH_HCR_EL2 maintenance enable bits.
const ICH_HCR_UIE: u64 = 1 << 1;
const ICH_HCR_LRENPIE: u64 = 1 << 2;
const ICH_HCR_NPIE: u64 = 1 << 3;
const ICH_HCR_VGRP0EIE: u64 = 1 << 4;
const ICH_HCR_VGRP0DIE: u64 = 1 << 5;
const ICH_HCR_VGRP1EIE: u64 = 1 << 6;
const ICH_HCR_VGRP1DIE: u64 = 1 << 7;
/// Mask covering ICH_HCR_EL2.EOIcount (`bits[31:27]`).
const ICH_HCR_EOICOUNT_MASK: u64 = 0xF800_0000;
const ICH_HCR_EOICOUNT_SHIFT: u32 = 27;

// ICH_MISR_EL2 status bits.
const ICH_MISR_EOI: u64 = 1 << 0;
const ICH_MISR_U: u64 = 1 << 1;
const ICH_MISR_LRENP: u64 = 1 << 2;
const ICH_MISR_NP: u64 = 1 << 3;
const ICH_MISR_VGRP0E: u64 = 1 << 4;
const ICH_MISR_VGRP0D: u64 = 1 << 5;
const ICH_MISR_VGRP1E: u64 = 1 << 6;
const ICH_MISR_VGRP1D: u64 = 1 << 7;

// ICH_VMCR_EL2 group enables.
const ICH_VMCR_VENG0: u64 = 1 << 0;
const ICH_VMCR_VENG1: u64 = 1 << 1;

/// Extract ICH_LR.State for a single list register value.
#[inline]
pub fn lr_state(lr: u64) -> u64 {
    (lr >> 62) & 0b11
}

/// Extract ICH_LR.HW (1 = hardware-tracked physical IRQ, 0 = software).
#[inline]
pub fn lr_hw(lr: u64) -> bool {
    (lr >> 61) & 1 != 0
}

/// Extract ICH_LR.EOI (only meaningful when `HW=0`).
#[inline]
pub fn lr_eoi_request(lr: u64) -> bool {
    (lr >> 41) & 1 != 0
}

/// True if list register `i` should request an EOI maintenance interrupt:
/// the entry has retired (`State==Invalid`), but the hypervisor asked to be
/// notified by setting `EOI=1` on a software-tracked entry.
#[inline]
fn lr_requests_eoi_maintenance(lr: u64) -> bool {
    lr_state(lr) == LR_STATE_INVALID && !lr_hw(lr) && lr_eoi_request(lr)
}

/// True if list register `i` is currently pending (either pure pending or
/// pending+active). Used by both the underflow and no-pending derivations.
#[inline]
fn lr_is_pending(lr: u64) -> bool {
    matches!(lr_state(lr), LR_STATE_PENDING | LR_STATE_PEND_ACTIVE)
}

/// True if list register `i` is occupied (any state other than Invalid).
#[inline]
pub fn lr_is_occupied(lr: u64) -> bool {
    !matches!(lr_state(lr), LR_STATE_INVALID)
}

/// Derive `ICH_ELRSR_EL2` (Empty List Register Status). Bit `i` set if
/// LR_i is empty (`State==Invalid`).
///
/// Co-located here so the sysreg dispatcher can route every read-as-derived
/// ICH register through one module; the inline body is identical to the
/// previous open-coded loop in `helpers.rs`.
#[inline]
pub fn derive_ich_elrsr_el2(a: &Aarch64ArchState) -> u64 {
    let mut mask = 0u64;
    for (i, lr) in a.ich_lr_el2.iter().enumerate() {
        if lr_state(*lr) == LR_STATE_INVALID {
            mask |= 1u64 << i;
        }
    }
    mask
}

/// Derive `ICH_EISR_EL2` (EOIed list register status).
///
/// Bit `i` is set when LR_i has retired into the Invalid state but is
/// still asking the hypervisor for an EOI maintenance interrupt
/// (`HW=0 && EOI=1`).
#[inline]
pub fn derive_ich_eisr_el2(a: &Aarch64ArchState) -> u64 {
    let mut mask = 0u64;
    for (i, lr) in a.ich_lr_el2.iter().enumerate() {
        if lr_requests_eoi_maintenance(*lr) {
            mask |= 1u64 << i;
        }
    }
    mask
}

/// Derive `ICH_MISR_EL2` (Maintenance Interrupt Status Register).
///
/// Each bit reflects whether the corresponding maintenance condition is
/// both *enabled* in `ICH_HCR_EL2` and *currently true* given the live
/// LR / VMCR state. The hypervisor reads MISR from its IRQ handler to
/// dispatch on the cause; reporting zero before this slice meant every
/// real maintenance interrupt looked spurious.
#[inline]
pub fn derive_ich_misr_el2(a: &Aarch64ArchState) -> u64 {
    let hcr = a.ich_hcr_el2;
    let vmcr = a.ich_vmcr_el2;
    let mut misr = 0u64;

    // EOI: any LR is asking for an EOI maintenance — gated by HCR.En via
    // the rule that maintenance interrupts only fire while the virtual
    // CPU interface is enabled. This bit is *not* gated by a dedicated
    // HCR enable; the EOI request itself comes from the LR.
    let any_eoi_pending = a
        .ich_lr_el2
        .iter()
        .any(|lr| lr_requests_eoi_maintenance(*lr));
    if any_eoi_pending {
        misr |= ICH_MISR_EOI;
    }

    // U (Underflow): UIE set, and the number of LRs currently in Pending
    // state (alone or as P+A) is less than 2 — the architectural threshold
    // that triggers underflow.
    if hcr & ICH_HCR_UIE != 0 {
        let pending_count = a.ich_lr_el2.iter().filter(|lr| lr_is_pending(**lr)).count();
        if pending_count < 2 {
            misr |= ICH_MISR_U;
        }
    }

    // LRENP (List Register Entry Not Present): LRENPIE set, and HCR.EOIcount
    // is non-zero. EOIcount tracks how many EOIs have been received with
    // no matching LR, so a non-zero value means the guest asked the hyper
    // for help refilling list registers.
    if hcr & ICH_HCR_LRENPIE != 0 && (hcr & ICH_HCR_EOICOUNT_MASK) != 0 {
        misr |= ICH_MISR_LRENP;
    }

    // NP (No Pending): NPIE set, and zero LRs are in pending state.
    if hcr & ICH_HCR_NPIE != 0 && !a.ich_lr_el2.iter().any(|lr| lr_is_pending(*lr)) {
        misr |= ICH_MISR_NP;
    }

    // VGrp0E / VGrp0D: VENG0 transitions vs. the corresponding xIE bits.
    let veng0 = vmcr & ICH_VMCR_VENG0 != 0;
    if hcr & ICH_HCR_VGRP0EIE != 0 && veng0 {
        misr |= ICH_MISR_VGRP0E;
    }
    if hcr & ICH_HCR_VGRP0DIE != 0 && !veng0 {
        misr |= ICH_MISR_VGRP0D;
    }

    // VGrp1E / VGrp1D: same as above for Group 1.
    let veng1 = vmcr & ICH_VMCR_VENG1 != 0;
    if hcr & ICH_HCR_VGRP1EIE != 0 && veng1 {
        misr |= ICH_MISR_VGRP1E;
    }
    if hcr & ICH_HCR_VGRP1DIE != 0 && !veng1 {
        misr |= ICH_MISR_VGRP1D;
    }

    misr
}

/// Read the live `ICH_HCR_EL2.EOIcount` field. Useful for tests that want
/// to check the cached count without re-deriving the whole MISR.
#[inline]
pub fn ich_hcr_eoicount(a: &Aarch64ArchState) -> u8 {
    ((a.ich_hcr_el2 & ICH_HCR_EOICOUNT_MASK) >> ICH_HCR_EOICOUNT_SHIFT) as u8
}

// ---------------------------------------------------------------------------
// Virtual CPU interface (ICV_*)
// ---------------------------------------------------------------------------

#[cfg(test)]
const ICH_HCR_EN: u64 = 1 << 0;
const ICH_VMCR_VEOIM: u64 = 1 << 9;
const HCR_FMO: u64 = 1 << 3;
const HCR_IMO: u64 = 1 << 4;
const HCR_VI: u64 = 1 << 7;
const HCR_TGE: u64 = 1 << 27;
const SPURIOUS_INTID: u64 = 1023;
/// Priority of an idle virtual CPU interface (`ICV_RPR_EL1`).
const IDLE_PRIORITY: u8 = 0xFF;

const fn enc(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    (op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2
}

const ICC_PMR_EL1: u32 = enc(3, 0, 4, 6, 0);
const ICC_DIR_EL1: u32 = enc(3, 0, 12, 11, 1);
const ICC_RPR_EL1: u32 = enc(3, 0, 12, 11, 3);
const ICC_SGI1R_EL1: u32 = enc(3, 0, 12, 11, 5);
const ICC_ASGI1R_EL1: u32 = enc(3, 0, 12, 11, 6);
const ICC_SGI0R_EL1: u32 = enc(3, 0, 12, 11, 7);
const ICC_IAR1_EL1: u32 = enc(3, 0, 12, 12, 0);
const ICC_EOIR1_EL1: u32 = enc(3, 0, 12, 12, 1);
const ICC_HPPIR1_EL1: u32 = enc(3, 0, 12, 12, 2);
const ICC_BPR1_EL1: u32 = enc(3, 0, 12, 12, 3);
const ICC_CTLR_EL1: u32 = enc(3, 0, 12, 12, 4);
const ICC_IGRPEN1_EL1: u32 = enc(3, 0, 12, 12, 7);
const ICC_AP1R0_EL1: u32 = enc(3, 0, 12, 9, 0);

/// What a guest's access to an `ICC_*_EL1` register did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcvAccess {
    /// Not virtualised: use the physical CPU interface.
    Physical,
    /// EL2 takes the access (EC 0x18).
    TrapToEl2,
    /// Handled by the virtual CPU interface. A read returns `value`. When the
    /// guest retired a hardware-backed interrupt, `deactivate` is the physical
    /// INTID to deactivate.
    Virtual { value: u64, deactivate: Option<u32> },
}

fn lr_with_state(lr: u64, state: u64) -> u64 {
    (lr & !(0b11 << 62)) | (state << 62)
}

/// `ICV_RPR_EL1`: the group priority of the highest active virtual interrupt.
fn virtual_running_priority(a: &Aarch64ArchState) -> u8 {
    let active = a.ich_ap0r_el2[0] | a.ich_ap1r_el2[0];
    if active == 0 {
        IDLE_PRIORITY
    } else {
        (active.trailing_zeros() as u8) << 3
    }
}

/// The list register whose Group 1 interrupt the virtual CPU interface signals
/// now: pending, enabled, above `VPMR` and above the running priority.
fn signalled_virtual_irq(a: &Aarch64ArchState) -> Option<usize> {
    let (index, _) = next_pending_virtual_irq(a)?;
    let lr = a.ich_lr_el2[index];
    ((lr >> 60) & 1 != 0 && lr_priority(lr) & !0x7 < virtual_running_priority(a)).then_some(index)
}

/// Whether a virtual IRQ is signalled to EL1 or EL0 now, whatever PSTATE.I says.
///
/// A pending interrupt ends a WFI even when PSTATE.I masks it, so the scheduler
/// asks this and not [`virtual_irq_taken`].
#[inline]
pub fn virtual_irq_pending(a: &Aarch64ArchState) -> bool {
    if a.hcr_el2 & (HCR_IMO | HCR_TGE) != HCR_IMO || a.current_el > 1 {
        return false;
    }
    a.hcr_el2 & HCR_VI != 0 || a.gic_virq || signalled_virtual_irq(a).is_some()
}

/// Whether a virtual IRQ is to be taken now: pending and not masked by
/// PSTATE.I, at EL0 as at EL1.
#[inline]
pub fn virtual_irq_taken(a: &Aarch64ArchState) -> bool {
    virtual_irq_pending(a) && a.daif & 0x2 == 0
}

/// Deactivate `intid` in the list registers; returns the physical INTID when
/// the entry is hardware-backed.
fn virtual_deactivate(a: &mut Aarch64ArchState, intid: u32) -> Option<u32> {
    for lr in &mut a.ich_lr_el2 {
        let state = lr_state(*lr);
        if lr_vintid(*lr) == intid && matches!(state, LR_STATE_ACTIVE | LR_STATE_PEND_ACTIVE) {
            let next = if state == LR_STATE_ACTIVE {
                LR_STATE_INVALID
            } else {
                LR_STATE_PENDING
            };
            *lr = lr_with_state(*lr, next);
            return lr_hw(*lr).then_some(((*lr >> 32) & 0x3FF) as u32);
        }
    }
    // No matching list register: count it for the hypervisor.
    let count = (a.ich_hcr_el2 & ICH_HCR_EOICOUNT_MASK) >> ICH_HCR_EOICOUNT_SHIFT;
    a.ich_hcr_el2 =
        (a.ich_hcr_el2 & !ICH_HCR_EOICOUNT_MASK) | (((count + 1) & 0x1F) << ICH_HCR_EOICOUNT_SHIFT);
    None
}

/// Route a guest's `ICC_*_EL1` access. With `HCR_EL2.IMO` set, EL1 sees the
/// virtual CPU interface (`ICV_*`) and its SGI registers trap to EL2.
/// `write` is the value of an MSR, or `None` for an MRS.
pub fn icv_access(a: &mut Aarch64ArchState, encoded: u32, write: Option<u64>) -> IcvAccess {
    if a.current_el != 1 {
        return IcvAccess::Physical;
    }
    if matches!(encoded, ICC_SGI1R_EL1 | ICC_ASGI1R_EL1 | ICC_SGI0R_EL1)
        && a.hcr_el2 & (HCR_IMO | HCR_FMO) != 0
    {
        return IcvAccess::TrapToEl2;
    }
    if a.hcr_el2 & HCR_IMO == 0 {
        return IcvAccess::Physical;
    }
    let vmcr = a.ich_vmcr_el2;
    let mut deactivate = None;
    let mut value = 0;
    let mut set_vmcr = |mask: u64, bits: u64| a.ich_vmcr_el2 = (vmcr & !mask) | (bits & mask);
    match (encoded, write) {
        (ICC_PMR_EL1, Some(v)) => set_vmcr(0xF8 << 24, v << 24),
        (ICC_PMR_EL1, None) => value = (vmcr >> 24) & 0xFF,
        (ICC_BPR1_EL1, Some(v)) => set_vmcr(0x7 << 18, v << 18),
        (ICC_BPR1_EL1, None) => value = (vmcr >> 18) & 0x7,
        (ICC_IGRPEN1_EL1, Some(v)) => set_vmcr(ICH_VMCR_VENG1, v << 1),
        (ICC_IGRPEN1_EL1, None) => value = (vmcr >> 1) & 1,
        // EOImode[1] is VEOIM[9], CBPR[0] is VCBPR[4].
        (ICC_CTLR_EL1, Some(v)) => set_vmcr(
            ICH_VMCR_VEOIM | (1 << 4),
            (((v >> 1) & 1) << 9) | ((v & 1) << 4),
        ),
        // PRIbits[10:8] = 4 (5 bits), as ICH_VTR_EL2 reports.
        (ICC_CTLR_EL1, None) => value = (4 << 8) | (((vmcr >> 9) & 1) << 1) | ((vmcr >> 4) & 1),
        (ICC_RPR_EL1, None) => value = u64::from(virtual_running_priority(a)),
        (ICC_HPPIR1_EL1, None) => {
            value = signalled_virtual_irq(a)
                .map_or(SPURIOUS_INTID, |i| u64::from(lr_vintid(a.ich_lr_el2[i])));
        }
        (ICC_IAR1_EL1, None) => match signalled_virtual_irq(a) {
            Some(i) => {
                let lr = a.ich_lr_el2[i];
                a.ich_lr_el2[i] = lr_with_state(lr, LR_STATE_ACTIVE);
                a.ich_ap1r_el2[0] |= 1 << (lr_priority(lr) >> 3);
                value = u64::from(lr_vintid(lr));
            }
            None => value = SPURIOUS_INTID,
        },
        (ICC_EOIR1_EL1, Some(v)) => {
            let intid = v as u32 & 0xFF_FFFF;
            if intid < 1020 {
                a.ich_ap1r_el2[0] &= a.ich_ap1r_el2[0].wrapping_sub(1);
                if vmcr & ICH_VMCR_VEOIM == 0 {
                    deactivate = virtual_deactivate(a, intid);
                }
            }
        }
        (ICC_DIR_EL1, Some(v)) => {
            if vmcr & ICH_VMCR_VEOIM != 0 {
                deactivate = virtual_deactivate(a, v as u32 & 0xFF_FFFF);
            }
        }
        (ICC_AP1R0_EL1, Some(v)) => a.ich_ap1r_el2[0] = v as u32,
        (ICC_AP1R0_EL1, None) => value = u64::from(a.ich_ap1r_el2[0]),
        // ICC_SRE_EL1 and Group 0 stay with the physical interface.
        _ => return IcvAccess::Physical,
    }
    a.vgic_written |= write.is_some() || encoded == ICC_IAR1_EL1;
    IcvAccess::Virtual { value, deactivate }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lr(state: u64, hw: bool, eoi: bool) -> u64 {
        let mut v = (state & 0b11) << 62;
        if hw {
            v |= 1 << 61;
        }
        if eoi {
            v |= 1 << 41;
        }
        v
    }

    #[test]
    fn elrsr_marks_only_invalid_lrs() {
        let mut a = Aarch64ArchState::new();
        a.ich_lr_el2[0] = lr(LR_STATE_INVALID, false, false);
        a.ich_lr_el2[1] = lr(LR_STATE_PENDING, false, false);
        a.ich_lr_el2[2] = lr(LR_STATE_ACTIVE, false, false);
        a.ich_lr_el2[3] = lr(LR_STATE_PEND_ACTIVE, false, false);

        // bits 0, 4..15 should be set (Invalid); 1, 2, 3 cleared.
        let mask = derive_ich_elrsr_el2(&a);
        assert_eq!(mask & 0xF, 0b0001);
        assert_eq!(mask >> 4, (1u64 << 12) - 1);
    }

    #[test]
    fn eisr_only_for_invalid_sw_lrs_with_eoi_set() {
        let mut a = Aarch64ArchState::new();
        a.ich_lr_el2[0] = lr(LR_STATE_INVALID, false, true); // qualifies
        a.ich_lr_el2[1] = lr(LR_STATE_INVALID, true, true); // HW=1 disqualifies
        a.ich_lr_el2[2] = lr(LR_STATE_PENDING, false, true); // not Invalid
        a.ich_lr_el2[3] = lr(LR_STATE_INVALID, false, false); // EOI=0

        assert_eq!(derive_ich_eisr_el2(&a), 0b0001);
    }

    #[test]
    fn misr_eoi_bit_set_when_any_lr_requests_maintenance() {
        let mut a = Aarch64ArchState::new();
        // No LRs requesting => EOI bit clear.
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_EOI, 0);
        a.ich_lr_el2[5] = lr(LR_STATE_INVALID, false, true);
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_EOI, ICH_MISR_EOI);
    }

    #[test]
    fn misr_underflow_requires_uie_and_few_pending() {
        let mut a = Aarch64ArchState::new();
        // UIE clear: no underflow even with no pending LRs.
        a.ich_hcr_el2 = 0;
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_U, 0);

        // UIE set, zero pending LRs => underflow.
        a.ich_hcr_el2 = ICH_HCR_UIE;
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_U, ICH_MISR_U);

        // One pending LR is still below the threshold of 2 => underflow.
        a.ich_lr_el2[0] = lr(LR_STATE_PENDING, false, false);
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_U, ICH_MISR_U);

        // Two pending LRs clears the underflow bit.
        a.ich_lr_el2[1] = lr(LR_STATE_PENDING, false, false);
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_U, 0);
    }

    #[test]
    fn misr_lrenp_requires_lrenpie_and_nonzero_eoicount() {
        let mut a = Aarch64ArchState::new();
        // EOIcount non-zero but LRENPIE clear: no bit.
        a.ich_hcr_el2 = 1u64 << ICH_HCR_EOICOUNT_SHIFT;
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_LRENP, 0);

        // LRENPIE set + EOIcount non-zero => bit set.
        a.ich_hcr_el2 = ICH_HCR_LRENPIE | (3u64 << ICH_HCR_EOICOUNT_SHIFT);
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_LRENP, ICH_MISR_LRENP);
        assert_eq!(ich_hcr_eoicount(&a), 3);

        // LRENPIE set but EOIcount zero => bit clear.
        a.ich_hcr_el2 = ICH_HCR_LRENPIE;
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_LRENP, 0);
    }

    #[test]
    fn misr_np_requires_npie_and_no_pending_lrs() {
        let mut a = Aarch64ArchState::new();
        a.ich_hcr_el2 = ICH_HCR_NPIE;
        // No pending LRs => bit set.
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_NP, ICH_MISR_NP);
        // Pending LR clears the bit.
        a.ich_lr_el2[0] = lr(LR_STATE_PEND_ACTIVE, false, false);
        assert_eq!(derive_ich_misr_el2(&a) & ICH_MISR_NP, 0);
    }

    #[test]
    fn misr_vgroup_bits_track_vmcr_enable() {
        let mut a = Aarch64ArchState::new();
        // VGrp0E gated by EIE && VENG0=1.
        a.ich_hcr_el2 = ICH_HCR_VGRP0EIE | ICH_HCR_VGRP1DIE;
        a.ich_vmcr_el2 = ICH_VMCR_VENG0; // VENG0=1, VENG1=0

        let misr = derive_ich_misr_el2(&a);
        assert_eq!(misr & ICH_MISR_VGRP0E, ICH_MISR_VGRP0E);
        assert_eq!(misr & ICH_MISR_VGRP1D, ICH_MISR_VGRP1D);
        assert_eq!(misr & (ICH_MISR_VGRP0D | ICH_MISR_VGRP1E), 0);

        // Flip VMCR enables: VGrp0E should drop, VGrp1D should drop too
        // because now VENG1=1.
        a.ich_vmcr_el2 = ICH_VMCR_VENG1;
        let misr = derive_ich_misr_el2(&a);
        assert_eq!(misr & ICH_MISR_VGRP0E, 0);
        assert_eq!(misr & ICH_MISR_VGRP1D, 0);
    }

    #[test]
    fn lr_helpers_decode_state_hw_eoi() {
        let v = lr(LR_STATE_PEND_ACTIVE, true, true);
        assert_eq!(lr_state(v), LR_STATE_PEND_ACTIVE);
        assert!(lr_hw(v));
        assert!(lr_eoi_request(v));
        assert!(lr_is_pending(v));
        assert!(lr_is_occupied(v));
    }

    fn lr_full(state: u64, group: u8, prio: u8, vintid: u32) -> u64 {
        let mut v = (state & 0b11) << 62;
        v |= ((group as u64) & 0x1) << 60;
        v |= ((prio as u64) & 0xFF) << 48;
        v |= vintid as u64;
        v
    }

    #[test]
    fn maintenance_pending_requires_hcr_enabled() {
        let mut a = Aarch64ArchState::new();
        // Set up an EOI-pending LR but leave HCR.En clear.
        a.ich_lr_el2[0] = lr(LR_STATE_INVALID, false, true);
        assert!(!maintenance_pending(&a));
        // En=1 surfaces the maintenance condition.
        a.ich_hcr_el2 = 1;
        assert!(maintenance_pending(&a));
        // En=1 but no qualifying condition => quiescent.
        a.ich_lr_el2[0] = 0;
        assert!(!maintenance_pending(&a));
    }

    #[test]
    fn next_pending_virtual_irq_picks_lowest_priority_first() {
        let mut a = Aarch64ArchState::new();
        a.ich_hcr_el2 = 1; // En=1
                           // VENG0=1, VPMR=0xF0 (only priorities < 0xF0 fire).
        a.ich_vmcr_el2 = ICH_VMCR_VENG0 | (0xF0 << 24);

        a.ich_lr_el2[3] = lr_full(LR_STATE_PENDING, 0, 0x80, 33);
        a.ich_lr_el2[5] = lr_full(LR_STATE_PENDING, 0, 0x40, 42);
        a.ich_lr_el2[7] = lr_full(LR_STATE_PENDING, 0, 0xF8, 99); // masked

        let pick = next_pending_virtual_irq(&a).unwrap();
        assert_eq!(pick, (5, 42));
    }

    #[test]
    fn next_pending_virtual_irq_respects_group_disable() {
        let mut a = Aarch64ArchState::new();
        a.ich_hcr_el2 = 1;
        // Only Group 1 enabled.
        a.ich_vmcr_el2 = ICH_VMCR_VENG1 | (0xFF << 24);
        a.ich_lr_el2[0] = lr_full(LR_STATE_PENDING, 0, 0x10, 33); // Group 0
        a.ich_lr_el2[1] = lr_full(LR_STATE_PENDING, 1, 0x80, 44); // Group 1

        let pick = next_pending_virtual_irq(&a).unwrap();
        assert_eq!(pick.1, 44);
    }

    #[test]
    fn next_pending_virtual_irq_skips_non_pending_states() {
        let mut a = Aarch64ArchState::new();
        a.ich_hcr_el2 = 1;
        a.ich_vmcr_el2 = ICH_VMCR_VENG0 | ICH_VMCR_VENG1 | (0xFF << 24);
        a.ich_lr_el2[0] = lr_full(LR_STATE_INVALID, 0, 0x10, 33);
        a.ich_lr_el2[1] = lr_full(LR_STATE_ACTIVE, 0, 0x10, 44);
        a.ich_lr_el2[2] = lr_full(LR_STATE_PEND_ACTIVE, 0, 0x10, 55);
        // P+A is "active+pending" but the spec says delivery happens via the
        // pure Pending path; a P+A entry is already running on the guest.
        assert!(next_pending_virtual_irq(&a).is_none());
    }

    #[test]
    fn next_pending_virtual_irq_none_when_hcr_disabled() {
        let mut a = Aarch64ArchState::new();
        a.ich_hcr_el2 = 0;
        a.ich_vmcr_el2 = ICH_VMCR_VENG0 | (0xFF << 24);
        a.ich_lr_el2[0] = lr_full(LR_STATE_PENDING, 0, 0x10, 33);
        assert!(next_pending_virtual_irq(&a).is_none());
    }

    #[test]
    fn maintenance_irq_ppi_is_arm_virt_default() {
        // The arm-virt board fixes the EL2 maintenance interrupt at PPI25.
        // Pin the constant so future board-side wiring stays in sync.
        assert_eq!(MAINTENANCE_IRQ_PPI, 25);
    }

    /// EL1 guest under a hypervisor: IMO, interface and Group 1 on, PMR open.
    fn guest_with_lr0(lr0: u64) -> Aarch64ArchState {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.daif = 0;
        a.hcr_el2 = HCR_IMO;
        a.ich_hcr_el2 = ICH_HCR_EN;
        a.ich_vmcr_el2 = ICH_VMCR_VENG1 | (0xF0 << 24);
        a.ich_lr_el2[0] = lr0;
        a
    }

    // Pending, Group 1, priority 0xA0, HW with pINTID 27, vINTID 27.
    const LR_HW_27: u64 =
        (LR_STATE_PENDING << 62) | (1 << 61) | (1 << 60) | (0xA0 << 48) | (27 << 32) | 27;

    // #69: list registers were stored but never signalled, so a guest waiting
    // for its timer slept forever.
    #[test]
    fn pending_list_register_raises_a_virtual_irq_at_el1() {
        let mut a = guest_with_lr0(LR_HW_27);
        assert!(virtual_irq_taken(&a));
        a.daif = 0x2;
        assert!(!virtual_irq_taken(&a), "masked by PSTATE.I");
        a.daif = 0;
        a.current_el = 2;
        assert!(!virtual_irq_taken(&a), "never taken at EL2");
        assert!(!virtual_irq_pending(&a), "never signalled at EL2");
        a.current_el = 1;
        a.ich_vmcr_el2 = ICH_VMCR_VENG1 | (0xA0 << 24);
        assert!(!virtual_irq_taken(&a), "priority not above VPMR");
    }

    // #69: PSTATE.I masks a virtual IRQ at EL0 as well as at EL1.
    #[test]
    fn virtual_irq_is_masked_by_pstate_i_at_el0() {
        let mut a = guest_with_lr0(LR_HW_27);
        a.current_el = 0;
        assert!(virtual_irq_taken(&a));
        a.daif = 0x2;
        assert!(!virtual_irq_taken(&a));
    }

    // #69: a masked virtual IRQ is still pending: it must end a WFI.
    #[test]
    fn virtual_irq_pending_ignores_pstate_i() {
        for el in [0, 1] {
            let mut a = guest_with_lr0(LR_HW_27);
            a.current_el = el;
            a.daif = 0x2;
            assert!(virtual_irq_pending(&a), "EL{el}");
            assert!(!virtual_irq_taken(&a), "EL{el}");
        }
    }

    // #69: HCR_EL2.VI raises a virtual IRQ with no list register at all, and
    // only for a guest, not under TGE.
    #[test]
    fn hcr_vi_alone_raises_a_virtual_irq() {
        let mut a = guest_with_lr0(0);
        a.hcr_el2 = HCR_IMO | HCR_VI;
        assert!(virtual_irq_pending(&a));
        assert!(virtual_irq_taken(&a));
        a.hcr_el2 = HCR_VI;
        assert!(!virtual_irq_pending(&a), "VI is ignored without IMO");
        a.hcr_el2 = HCR_IMO | HCR_TGE | HCR_VI;
        assert!(!virtual_irq_pending(&a), "VI is ignored under TGE");
    }

    // #128: a GICv2 virtual CPU interface lives in the GIC, not in ICH_*_EL2,
    // so its VIRQ output reaches the PE as an input line. Nothing consulted
    // that line, so a hypervisor's list registers never interrupted its guest.
    // Routed like HCR_EL2.VI: to a guest only, never under TGE or at EL2.
    #[test]
    fn gicv2_virq_input_raises_a_virtual_irq_for_a_guest_only() {
        let mut a = guest_with_lr0(0);
        a.hcr_el2 = HCR_IMO;
        assert!(!virtual_irq_pending(&a));
        a.gic_virq = true;
        assert!(virtual_irq_pending(&a));
        assert!(virtual_irq_taken(&a));
        a.daif |= 0x2;
        assert!(!virtual_irq_taken(&a), "masked by PSTATE.I");
        assert!(virtual_irq_pending(&a), "but still ends WFI");
        a.daif &= !0x2;
        a.hcr_el2 = 0;
        assert!(!virtual_irq_pending(&a), "ignored without IMO");
        a.hcr_el2 = HCR_IMO | HCR_TGE;
        assert!(!virtual_irq_pending(&a), "ignored under TGE");
        a.hcr_el2 = HCR_IMO;
        a.current_el = 2;
        assert!(!virtual_irq_pending(&a), "never signalled at EL2");
    }

    #[test]
    fn guest_acknowledge_and_eoi_retire_the_list_register() {
        let mut a = guest_with_lr0(LR_HW_27);
        let read = |value| IcvAccess::Virtual {
            value,
            deactivate: None,
        };
        assert_eq!(icv_access(&mut a, ICC_IAR1_EL1, None), read(27));
        assert_eq!(lr_state(a.ich_lr_el2[0]), LR_STATE_ACTIVE);
        assert_eq!(icv_access(&mut a, ICC_RPR_EL1, None), read(0xA0));
        assert!(!virtual_irq_taken(&a));
        assert_eq!(icv_access(&mut a, ICC_IAR1_EL1, None), read(1023));
        assert_eq!(
            icv_access(&mut a, ICC_EOIR1_EL1, Some(27)),
            IcvAccess::Virtual {
                value: 0,
                deactivate: Some(27)
            }
        );
        assert_eq!(lr_state(a.ich_lr_el2[0]), LR_STATE_INVALID);
        assert_eq!(icv_access(&mut a, ICC_RPR_EL1, None), read(0xFF));
    }

    // #69: a guest's SGI went out through the physical GIC.
    #[test]
    fn guest_sgi_traps_to_el2_only_under_imo() {
        let mut a = guest_with_lr0(0);
        assert_eq!(
            icv_access(&mut a, ICC_SGI1R_EL1, Some(1)),
            IcvAccess::TrapToEl2
        );
        a.hcr_el2 = 0;
        assert_eq!(
            icv_access(&mut a, ICC_SGI1R_EL1, Some(1)),
            IcvAccess::Physical
        );
        assert_eq!(icv_access(&mut a, ICC_IAR1_EL1, None), IcvAccess::Physical);
    }
}
/// Architectural ID of the GICv3 EL2 maintenance interrupt PPI on
/// `arm-virt`. See "Arm GIC Architecture Specification" rev G v1
/// (PE physical EL2 maintenance interrupt is a PPI; the platform
/// fixes it at this ID).
pub const MAINTENANCE_IRQ_PPI: u32 = 25;

/// True if the EL2 virtual CPU interface is enabled and any maintenance
/// condition is currently asserted. The companion driver (engine /
/// arm-virt board) is expected to assert the maintenance PPI line when
/// this transitions false → true.
///
/// `ICH_HCR_EL2.En` (bit 0) gates every maintenance source: a guest
/// running with the virtual interface disabled does not get spurious
/// maintenance interrupts even when the LR / VMCR state would otherwise
/// satisfy the conditions.
#[inline]
pub fn maintenance_pending(a: &Aarch64ArchState) -> bool {
    const ICH_HCR_EN: u64 = 1 << 0;
    if a.ich_hcr_el2 & ICH_HCR_EN == 0 {
        return false;
    }
    derive_ich_misr_el2(a) != 0
}

/// Read priority field (bits 55:48) from an LR.
#[inline]
pub fn lr_priority(lr: u64) -> u8 {
    ((lr >> 48) & 0xFF) as u8
}

/// Read group field (bit 60) from an LR.
#[inline]
pub fn lr_group(lr: u64) -> u8 {
    ((lr >> 60) & 0x1) as u8
}

/// Read vINTID (bits 31:0) from an LR.
#[inline]
pub fn lr_vintid(lr: u64) -> u32 {
    (lr & 0xFFFF_FFFF) as u32
}

/// Highest-priority list register that is currently *eligible* to be
/// delivered as a virtual IRQ to the guest, plus its index. Returns
/// `None` if no entry qualifies.
///
/// Eligibility rules (subset that the EL1 guest IRQ delivery path needs):
/// * `ICH_HCR_EL2.En` is set,
/// * the LR is in `Pending` state (Pend+Active counts as already-active),
/// * the LR's group is enabled in `ICH_VMCR_EL2` (`VENG0`/`VENG1`),
/// * the LR's priority is *numerically less* than the unmasked threshold
///   reported by `ICH_VMCR_EL2.VPMR`.
///
/// Tie-break is by lower priority value, then by lower LR index — which
/// matches the deterministic selection rule the hypervisor already
/// programs in.
pub fn next_pending_virtual_irq(a: &Aarch64ArchState) -> Option<(usize, u32)> {
    const ICH_HCR_EN: u64 = 1 << 0;
    if a.ich_hcr_el2 & ICH_HCR_EN == 0 {
        return None;
    }
    let vmcr = a.ich_vmcr_el2;
    let veng0 = vmcr & ICH_VMCR_VENG0 != 0;
    let veng1 = vmcr & ICH_VMCR_VENG1 != 0;
    let vpmr = ((vmcr >> 24) & 0xFF) as u8;

    let mut best: Option<(usize, u8, u32)> = None;
    for (i, lr) in a.ich_lr_el2.iter().enumerate() {
        if lr_state(*lr) != LR_STATE_PENDING {
            continue;
        }
        let group = lr_group(*lr);
        let group_enabled = if group == 0 { veng0 } else { veng1 };
        if !group_enabled {
            continue;
        }
        let prio = lr_priority(*lr);
        if prio >= vpmr {
            continue;
        }
        let vintid = lr_vintid(*lr);
        match best {
            None => best = Some((i, prio, vintid)),
            Some((_, best_prio, _)) if prio < best_prio => {
                best = Some((i, prio, vintid));
            }
            _ => {}
        }
    }
    best.map(|(idx, _, vintid)| (idx, vintid))
}
