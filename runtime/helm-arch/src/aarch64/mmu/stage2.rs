use helm_core::{AccessType, MemInterface};

use super::regime::{Granule, Stage1Permissions};
use super::{stage1_fault, stage2_fault, FaultKind, MmuAccess, MmuFault, TranslateResult};

/// Stage-2 context a stage-1 table walk runs under.
#[derive(Debug, Clone, Copy)]
pub(super) struct Stage2Regime {
    pub(super) vtcr_el2: u64,
    pub(super) vttbr_el2: u64,
}

pub(super) fn walk_stage2_and_check(
    va: u64,
    ipa: u64,
    vtcr_el2: u64,
    vttbr_el2: u64,
    current_el: u8,
    access: MmuAccess,
    stage1: Stage1Permissions,
    mem: &mut impl MemInterface,
) -> Result<TranslateResult, MmuFault> {
    let cfg = Stage2Config::parse(vtcr_el2);
    let walk = walk_stage2(ipa, vttbr_el2, &cfg, mem).map_err(|fault| match fault.kind {
        FaultKind::Translation => stage2_fault(va, ipa, fault.level, FaultKind::Translation),
        FaultKind::AccessFlag => stage2_fault(va, ipa, fault.level, FaultKind::AccessFlag),
        FaultKind::Permission => stage2_fault(va, ipa, fault.level, FaultKind::Permission),
        FaultKind::AddressSize => stage2_fault(va, ipa, fault.level, FaultKind::AddressSize),
    })?;

    if !walk.perms.check(
        current_el,
        access == MmuAccess::Write,
        access == MmuAccess::Execute,
    ) {
        return Err(stage2_fault(va, ipa, walk.level, FaultKind::Permission));
    }

    // The combined result is cached in the TLB, and the TLB hit path re-runs
    // `check_permissions()` on the cached `ap` / `pxn` / `uxn`. Returning the
    // zeroed stage-1 encoding here would make every cached stage-2 entry read
    // as "no EL0 access" (`ap & 1 == 0`), so the first EL0 access to a page
    // would walk and succeed while every later one took a bogus level-3
    // permission fault. Fold the two stages into one stage-1-shaped encoding
    // so the re-check sees the real effective permissions:
    //   * `AP[0]`  — EL0 may access: stage 1 allows it and stage 2 is readable
    //   * `AP[1]`  — read-only: either stage says so
    //   * `UXN`    — EL0 execute-never: either stage says so
    //   * `PXN`    — EL1 execute-never: either stage says so
    let el0_access = stage1.ap & 0b01 != 0 && walk.perms.readable;
    let read_only = stage1.ap & 0b10 != 0 || !walk.perms.writable;
    Ok(TranslateResult {
        pa: walk.pa,
        attr_idx: walk.attr_idx,
        ap: u8::from(el0_access) | (u8::from(read_only) << 1),
        pxn: stage1.pxn || !walk.perms.el1_executable,
        uxn: stage1.uxn || !walk.perms.el0_executable,
    })
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Stage2Config {
    pub(super) t0sz: u32,
    pub(super) sl0: u32,
    pub(super) tg0: Granule,
    pub(super) ha: bool,
}

impl Stage2Config {
    pub(super) fn parse(vtcr: u64) -> Self {
        let tg0 = match (vtcr >> 14) & 0x3 {
            0 => Granule::K4,
            1 => Granule::K64,
            2 => Granule::K16,
            _ => Granule::K4,
        };
        Self {
            t0sz: (vtcr & 0x3F) as u32,
            sl0: ((vtcr >> 6) & 0x3) as u32,
            tg0,
            ha: (vtcr >> 21) & 1 != 0,
        }
    }

    pub(super) fn start_level(self) -> u8 {
        match self.tg0 {
            Granule::K4 => match self.sl0 {
                0 => 2,
                1 => 1,
                2 => 0,
                _ => 2,
            },
            Granule::K16 => match self.sl0 {
                0 => 3,
                1 => 2,
                2 => 1,
                3 => 0,
                _ => 3,
            },
            Granule::K64 => match self.sl0 {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => 3,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Stage2Permissions {
    pub(super) readable: bool,
    pub(super) writable: bool,
    pub(super) el1_executable: bool,
    pub(super) el0_executable: bool,
}

impl Stage2Permissions {
    pub(super) fn check(self, el: u8, is_write: bool, is_fetch: bool) -> bool {
        if is_write && !self.writable {
            return false;
        }
        if !is_write && !is_fetch && !self.readable {
            return false;
        }
        if is_fetch {
            if el == 0 {
                return self.el0_executable;
            }
            return self.el1_executable;
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Stage2WalkResult {
    pub(super) pa: u64,
    pub(super) perms: Stage2Permissions,
    pub(super) attr_idx: u8,
    pub(super) level: u8,
}

pub(super) fn stage2_oa_mask(shift: u32) -> u64 {
    0x0000_FFFF_FFFF_F000u64 & !((1u64 << shift) - 1)
}

pub(super) fn stage2_table_addr(desc: u64, granule: Granule) -> u64 {
    desc & stage2_oa_mask(granule.page_shift())
}

pub(super) fn stage2_permissions(desc: u64) -> Stage2Permissions {
    let s2ap = ((desc >> 6) & 0x3) as u8;
    // Descriptor bits [54:53] are the two-bit `XN[1:0]` field, not a pair of
    // independent per-EL execute-never bits (ARM DDI0487, stage-2 attribute
    // fields under FEAT_XNX):
    //
    //   XN[1:0]  EL0 execute  EL1 execute
    //     0b00       yes          yes
    //     0b01       no           yes
    //     0b10       no           no
    //     0b11       yes          no
    //
    // Without FEAT_XNX, bit 53 is RES0 and bit 54 alone is `XN` for both ELs —
    // which the same table already covers, since 0b00 and 0b10 are exactly the
    // "executable at both" / "executable at neither" rows.
    let xn = (desc >> 53) & 0x3;
    Stage2Permissions {
        readable: s2ap & 0x1 != 0,
        writable: s2ap & 0x2 != 0,
        el1_executable: xn == 0b00 || xn == 0b01,
        el0_executable: xn == 0b00 || xn == 0b11,
    }
}

pub(super) fn walk_stage2(
    ipa: u64,
    vttbr_el2: u64,
    cfg: &Stage2Config,
    mem: &mut impl MemInterface,
) -> Result<Stage2WalkResult, MmuFault> {
    fn walk_stage2_from_level(
        ipa: u64,
        vttbr_el2: u64,
        cfg: &Stage2Config,
        mem: &mut impl MemInterface,
        start_level: u8,
    ) -> Result<Stage2WalkResult, MmuFault> {
        let page_shift = cfg.tg0.page_shift();
        let bits_per_level = cfg.tg0.bits_per_level();
        let mut table_base = vttbr_el2 & stage2_oa_mask(page_shift);
        let ipa_bits = 64u32.saturating_sub(cfg.t0sz);
        if ipa_bits < page_shift {
            return Err(stage1_fault(ipa, 0, FaultKind::AddressSize));
        }

        for level in start_level..=3u8 {
            let shift = page_shift + (3 - level) as u32 * bits_per_level;
            let index_mask = (1u64 << bits_per_level) - 1;
            let index = (ipa >> shift) & index_mask;
            let desc_addr = table_base + index * 8;
            let desc = mem
                .read(desc_addr, 8, AccessType::Load)
                .map_err(|_| stage1_fault(ipa, level, FaultKind::Translation))?;

            if desc & 1 == 0 {
                return Err(stage1_fault(ipa, level, FaultKind::Translation));
            }

            if level < 3 && desc & 0x3 == 0x3 {
                table_base = stage2_table_addr(desc, cfg.tg0);
                continue;
            }

            let is_block = level < 3 && desc & 0x2 == 0;
            let is_page = level == 3 && desc & 0x3 == 0x3;
            if !is_block && !is_page {
                return Err(stage1_fault(ipa, level, FaultKind::Translation));
            }

            if desc & (1u64 << 10) == 0 && !cfg.ha {
                return Err(stage1_fault(ipa, level, FaultKind::AccessFlag));
            }

            let block_shift = shift;
            let block_mask = (1u64 << block_shift) - 1;
            let pa = (desc & stage2_oa_mask(block_shift)) | (ipa & block_mask);
            return Ok(Stage2WalkResult {
                pa,
                perms: stage2_permissions(desc),
                attr_idx: ((desc >> 2) & 0x7) as u8,
                level,
            });
        }

        Err(stage1_fault(ipa, 3, FaultKind::Translation))
    }

    let page_shift = cfg.tg0.page_shift();
    let start_level = cfg.start_level();
    let ipa_bits = 64u32.saturating_sub(cfg.t0sz);
    if ipa_bits < page_shift {
        return Err(stage1_fault(ipa, 0, FaultKind::AddressSize));
    }

    match walk_stage2_from_level(ipa, vttbr_el2, cfg, mem, start_level) {
        Ok(result) => Ok(result),
        Err(fault)
            if matches!(cfg.tg0, Granule::K4)
                && cfg.sl0 == 2
                && start_level == 0
                && fault.kind == FaultKind::Translation =>
        {
            walk_stage2_from_level(ipa, vttbr_el2, cfg, mem, 1)
        }
        Err(fault) => Err(fault),
    }
}

// ---------------------------------------------------------------------------
// Internal page table walk
// ---------------------------------------------------------------------------
