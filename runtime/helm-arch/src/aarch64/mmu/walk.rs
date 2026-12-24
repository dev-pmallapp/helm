use helm_core::{AccessType, MemInterface};

use super::regime::stage1_desc_pa;
use super::stage2::Stage2Regime;
use super::{stage1_fault, FaultKind, MmuAccess, MmuFault, TranslateResult};

/// Perform the page table walk from `start_level` to level 3.
///
/// Each level indexes into a 512-entry table (9 bits of VA) using 8-byte
/// descriptors read from physical memory via `mem.read()`.
pub(super) fn walk(
    va: u64,
    table_base: u64,
    start_level: u8,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    current_el: u8,
    ha: bool,
    stage2: Option<Stage2Regime>,
) -> Result<TranslateResult, MmuFault> {
    let mut table_addr = table_base;

    for level in start_level..=3 {
        // VA index bits for this level:
        //   Level 0: VA[47:39]  (shift = 39)
        //   Level 1: VA[38:30]  (shift = 30)
        //   Level 2: VA[29:21]  (shift = 21)
        //   Level 3: VA[20:12]  (shift = 12)
        let shift = ((3 - level) as u64) * 9 + 12;
        let index = (va >> shift) & 0x1FF;

        // Read the 8-byte descriptor at physical address.
        let desc_addr = table_addr + index * 8;
        let desc_pa = stage1_desc_pa(va, desc_addr, false, stage2, mem)?;
        let desc = mem
            .read(desc_pa, 8, AccessType::Load)
            .map_err(|_| stage1_fault(va, level, FaultKind::Translation))?;

        // Bit 0 = valid.
        if desc & 1 == 0 {
            return Err(stage1_fault(va, level, FaultKind::Translation));
        }

        if level == 3 {
            // Level 3: must be a page descriptor (bits[1:0] = 0b11).
            if desc & 0x3 != 0x3 {
                return Err(stage1_fault(va, level, FaultKind::Translation));
            }
            return finish_page(
                va, desc, desc_addr, level, access, mem, current_el, ha, 12, stage2,
            );
        }

        // Levels 0-2: bit 1 distinguishes table (1) vs block (0).
        if desc & 0x2 == 0 {
            // Block descriptor (valid at level 1 and level 2 only).
            return match level {
                1 => finish_page(
                    va, desc, desc_addr, level, access, mem, current_el, ha, 30, stage2,
                ),
                2 => finish_page(
                    va, desc, desc_addr, level, access, mem, current_el, ha, 21, stage2,
                ),
                _ => Err(stage1_fault(va, level, FaultKind::Translation)),
            };
        }

        // Table descriptor: next-level table address = desc[47:12].
        table_addr = desc & 0x0000_FFFF_FFFF_F000;
    }

    // Should never reach here -- the loop covers levels start..=3.
    Err(stage1_fault(va, 3, FaultKind::Translation))
}

/// Extract the physical address and attributes from a page/block descriptor,
/// check permissions, and return the `TranslateResult`.
///
/// `page_shift` is 12 for 4KB pages, 21 for 2MB blocks, 30 for 1GB blocks.
///
/// Hardware Access Flag (HA): when `ha=true` and `AF=0` in the descriptor,
/// the hardware sets `AF=1` by writing the updated descriptor back to memory
/// (atomically on real hardware; plain write here since we're single-threaded
/// per-vCPU). This avoids software AF fault handling.
pub(super) fn finish_page(
    va: u64,
    desc: u64,
    desc_addr: u64,
    level: u8,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    current_el: u8,
    ha: bool,
    page_shift: u32,
    stage2: Option<Stage2Regime>,
) -> Result<TranslateResult, MmuFault> {
    // Physical base address from descriptor bits [47:page_shift].
    let pa_mask = 0x0000_FFFF_FFFF_F000u64 & !((1u64 << page_shift) - 1);
    let pa_base = desc & pa_mask;

    // Offset within the page/block.
    let offset_mask = (1u64 << page_shift) - 1;
    let pa = pa_base | (va & offset_mask);

    // Descriptor attribute fields.
    let attr_idx = ((desc >> 2) & 0x7) as u8; // AttrIndx[2:0]
    let ap = ((desc >> 6) & 0x3) as u8; // AP[2:1]
    let pxn = desc & (1u64 << 53) != 0;
    let uxn = desc & (1u64 << 54) != 0;
    let af = desc & (1u64 << 10) != 0;

    if !af {
        if ha {
            // Hardware Access Flag management (TCR.HA=1): set AF in the
            // page table entry in memory, avoiding a software AF fault.
            let updated = desc | (1u64 << 10);
            let desc_pa = stage1_desc_pa(va, desc_addr, true, stage2, mem)?;
            let _ = mem.write(desc_pa, 8, updated, AccessType::Store);
        } else {
            return Err(stage1_fault(va, level, FaultKind::AccessFlag));
        }
    }

    // Permission check.
    check_permissions(va, level, ap, pxn, uxn, access, current_el)?;

    Ok(TranslateResult {
        pa,
        attr_idx,
        ap,
        pxn,
        uxn,
    })
}

// ---------------------------------------------------------------------------
// Permission checks
// ---------------------------------------------------------------------------

/// Check access permissions from AP[2:1] bits.
///
/// AP[2:1] encoding (EL1 accesses, 4KB granule):
///
/// | AP[2:1] | EL1       | EL0       |
/// |---------|-----------|-----------|
/// | `00`    | RW        | No access |
/// | `01`    | RW        | RW        |
/// | `10`    | RO        | No access |
/// | `11`    | RO        | RO        |
///
/// Enforces AP read/write rules plus PXN/UXN execute permissions for EL0/EL1/EL2/EL3.
pub(super) fn check_permissions(
    va: u64,
    level: u8,
    ap: u8,
    pxn: bool,
    uxn: bool,
    access: MmuAccess,
    current_el: u8,
) -> Result<(), MmuFault> {
    if permits(ap, pxn, uxn, access, current_el) {
        Ok(())
    } else {
        Err(stage1_fault(va, level, FaultKind::Permission))
    }
}

/// The rule [`check_permissions`] enforces, as a plain answer: may an access
/// of this kind at `current_el` use a page with these cached permissions.
#[inline]
pub(super) fn permits(ap: u8, pxn: bool, uxn: bool, access: MmuAccess, current_el: u8) -> bool {
    match (current_el, access) {
        (0, MmuAccess::Read) => ap & 0x1 != 0,
        (0, MmuAccess::Write) => ap == 0b01,
        (0, MmuAccess::Execute) => ap & 0x1 != 0 && !uxn,
        (_, MmuAccess::Read) => true,
        (_, MmuAccess::Write) => ap & 0x2 == 0,
        (_, MmuAccess::Execute) => !pxn,
        // The EL0 rules, whatever the current level: the caller made these
        // only where the architecture checks the access as EL0 would.
        (_, MmuAccess::ReadUnpriv) => ap & 0x1 != 0,
        (_, MmuAccess::WriteUnpriv) => ap == 0b01,
    }
}

// ===========================================================================
// Tests
// ===========================================================================
