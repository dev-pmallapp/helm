use helm_core::MemInterface;

use super::stage2::{walk_stage2, Stage2Config, Stage2Regime};
use super::{stage1_fault, stage2_fault, FaultKind, MmuFault};

/// Translate the address of a stage-1 descriptor.
///
/// Under stage 2, TTBRn_EL1 and the stage-1 table descriptors hold IPAs, so each
/// descriptor access is itself translated by stage 2 (ARM DDI0487, D8.2). A
/// fault there is a stage-2 fault to EL2 with `S1PTW` set: FAR holds the
/// original VA, HPFAR the IPA of the descriptor.
pub(super) fn stage1_desc_pa(
    va: u64,
    desc_ipa: u64,
    write: bool,
    stage2: Option<Stage2Regime>,
    mem: &mut impl MemInterface,
) -> Result<u64, MmuFault> {
    let Some(s2) = stage2 else {
        return Ok(desc_ipa);
    };
    let s1ptw_fault = |level, kind| MmuFault {
        s1ptw: true,
        ..stage2_fault(va, desc_ipa, level, kind)
    };
    let cfg = Stage2Config::parse(s2.vtcr_el2);
    let walk = walk_stage2(desc_ipa, s2.vttbr_el2, &cfg, mem)
        .map_err(|fault| s1ptw_fault(fault.level, fault.kind))?;
    let allowed = walk.perms.readable && (!write || walk.perms.writable);
    if !allowed {
        return Err(s1ptw_fault(walk.level, FaultKind::Permission));
    }
    Ok(walk.pa)
}

/// Stage-1 permissions as seen by a combined stage-1 + stage-2 translation.
///
/// When stage 1 is bypassed (`SCTLR_EL1.M = 0`, or EL0 under `HCR_EL2.TGE = 1`)
/// there is no stage-1 descriptor to restrict the access, so the identity value
/// grants EL0 read/write/execute and lets stage 2 be the only restriction.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stage1Permissions {
    pub(super) ap: u8,
    pub(super) pxn: bool,
    pub(super) uxn: bool,
}

impl Stage1Permissions {
    /// Permissions for a bypassed stage 1: `AP = 0b01` is "EL0 accessible,
    /// read/write" in the encoding `check_permissions` consumes.
    pub(super) const BYPASS: Self = Self {
        ap: 0b01,
        pxn: false,
        uxn: false,
    };
}

pub(super) fn select_ttbr(
    va: u64,
    tcr_el1: u64,
    ttbr0_el1: u64,
    ttbr1_el1: u64,
) -> Result<(u64, u32, bool), MmuFault> {
    let t0sz = (tcr_el1 & 0x3F) as u32;
    let t1sz = ((tcr_el1 >> 16) & 0x3F) as u32;
    let epd0 = (tcr_el1 >> 7) & 1 != 0;
    let epd1 = (tcr_el1 >> 23) & 1 != 0;
    let ha = (tcr_el1 >> 39) & 1 != 0;

    if va_in_lower_range(va, t0sz) {
        if epd0 {
            return Err(stage1_fault(va, 0, FaultKind::Translation));
        }
        return Ok((ttbr0_el1, t0sz, ha));
    }

    if va_in_upper_range(va, t1sz) {
        if epd1 {
            return Err(stage1_fault(va, 0, FaultKind::Translation));
        }
        return Ok((ttbr1_el1, t1sz, ha));
    }

    Err(stage1_fault(va, 0, FaultKind::AddressSize))
}

pub(super) fn select_ttbr_single(
    va: u64,
    tcr: u64,
    ttbr0: u64,
    ha: bool,
) -> Result<(u64, u32, bool), MmuFault> {
    let t0sz = (tcr & 0x3F) as u32;
    if va_in_lower_range(va, t0sz) {
        Ok((ttbr0, t0sz, ha))
    } else {
        Err(stage1_fault(va, 0, FaultKind::AddressSize))
    }
}

pub(super) const HCR_E2H: u64 = 1u64 << 34;

/// The exception level whose translation regime `current_el` runs in.
///
/// EL0 normally belongs to the EL1&0 regime, but with `HCR_EL2.{E2H,TGE}` =
/// `{1,1}` (a VHE host's user space) it belongs to the EL2&0 regime:
/// TTBR0_EL2/TTBR1_EL2/TCR_EL2/SCTLR_EL2, and no stage 2. Issue #177.
#[inline]
pub(crate) fn regime_el(current_el: u8, hcr_el2: u64) -> u8 {
    const E2H_TGE: u64 = HCR_E2H | (1u64 << 27);
    if current_el == 0 && hcr_el2 & E2H_TGE == E2H_TGE {
        2
    } else {
        current_el
    }
}

pub(super) struct ActiveRegime {
    pub(super) mmu_enabled: bool,
    pub(super) split: bool,
    pub(super) tcr: u64,
    pub(super) ttbr0: u64,
    pub(super) ttbr1: u64,
    pub(super) ha: bool,
}

pub(super) fn active_regime(
    current_el: u8,
    sctlr_el1: u64,
    sctlr_el2: u64,
    sctlr_el3: u64,
    tcr_el1: u64,
    tcr_el2: u64,
    tcr_el3: u64,
    ttbr0_el1: u64,
    ttbr0_el2: u64,
    ttbr0_el3: u64,
    ttbr1_el1: u64,
    ttbr1_el2: u64,
    hcr_el2: u64,
) -> ActiveRegime {
    match regime_el(current_el, hcr_el2) {
        2 => {
            let split = (hcr_el2 & HCR_E2H) != 0;
            ActiveRegime {
                mmu_enabled: sctlr_el2 & 1 != 0,
                split,
                tcr: tcr_el2,
                ttbr0: ttbr0_el2,
                ttbr1: if split { ttbr1_el2 } else { 0 },
                ha: if split {
                    (tcr_el2 >> 39) & 1 != 0
                } else {
                    (tcr_el2 >> 21) & 1 != 0
                },
            }
        }
        3 => ActiveRegime {
            mmu_enabled: sctlr_el3 & 1 != 0,
            split: false,
            tcr: tcr_el3,
            ttbr0: ttbr0_el3,
            ttbr1: 0,
            ha: (tcr_el3 >> 21) & 1 != 0,
        },
        _ => ActiveRegime {
            mmu_enabled: sctlr_el1 & 1 != 0,
            split: true,
            tcr: tcr_el1,
            ttbr0: ttbr0_el1,
            ttbr1: ttbr1_el1,
            ha: (tcr_el1 >> 39) & 1 != 0,
        },
    }
}

/// The VA a stage-1 translation actually uses once Top Byte Ignore is applied.
///
/// `EffectiveTBI` follows the pointer-authentication rules: in a two-range
/// regime (EL1&0, and EL2&0 with `HCR_EL2.E2H`) VA bit 55 picks TBI0/TBID0
/// (TCR bits 37/51) or TBI1/TBID1 (38/52); a single-range regime (EL2 with
/// E2H=0, EL3) uses TBI bit 20 and TBID bit 29. TBID turns TBI off for
/// instruction fetches. When TBI is effective, bits [63:56] are replaced by
/// copies of bit 55 (two ranges) or by zeros (single range), so a tagged VA
/// and its untagged twin select the same TTBR, TLB entry and table walk.
/// Issue #332.
#[inline]
pub(super) fn canonical_va(
    va: u64,
    current_el: u8,
    hcr_el2: u64,
    tcr_el1: u64,
    tcr_el2: u64,
    tcr_el3: u64,
    is_instr: bool,
) -> u64 {
    let (tcr, split) = match regime_el(current_el, hcr_el2) {
        3 => (tcr_el3, false),
        2 => (tcr_el2, hcr_el2 & HCR_E2H != 0),
        _ => (tcr_el1, true),
    };
    let upper = (va >> 55) & 1;
    let (tbi, tbid) = if split {
        ((tcr >> (37 + upper)) & 1, (tcr >> (51 + upper)) & 1)
    } else {
        ((tcr >> 20) & 1, (tcr >> 29) & 1)
    };
    if tbi == 0 || (tbid != 0 && is_instr) {
        return va;
    }
    const TAG: u64 = 0xFF << 56;
    let top = if split && upper != 0 { TAG } else { 0 };
    (va & !TAG) | top
}

#[inline]
pub(super) fn va_in_lower_range(va: u64, tsz: u32) -> bool {
    let ia_bits = 64u32.saturating_sub(tsz);
    if ia_bits >= 64 {
        return true;
    }
    if ia_bits == 0 {
        return false;
    }
    let top_mask = !((1u64 << ia_bits) - 1);
    va & top_mask == 0
}

#[inline]
pub(super) fn va_in_upper_range(va: u64, tsz: u32) -> bool {
    let ia_bits = 64u32.saturating_sub(tsz);
    if ia_bits == 0 {
        return false;
    }
    if ia_bits >= 64 {
        return va == u64::MAX;
    }
    let top_mask = !((1u64 << ia_bits) - 1);
    va & top_mask == top_mask
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Granule {
    K4,
    K16,
    K64,
}

impl Granule {
    pub(super) fn page_shift(self) -> u32 {
        match self {
            Self::K4 => 12,
            Self::K16 => 14,
            Self::K64 => 16,
        }
    }

    pub(super) fn bits_per_level(self) -> u32 {
        match self {
            Self::K4 => 9,
            Self::K16 => 11,
            Self::K64 => 13,
        }
    }
}
