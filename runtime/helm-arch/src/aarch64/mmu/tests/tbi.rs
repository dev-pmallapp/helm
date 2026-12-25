//! Top Byte Ignore (TCR_ELx.TBI0/TBI1/TBID) in stage-1 translation, issue #332.
//!
//! Before #332 `select_ttbr` range-checked the full 64-bit VA, so any nonzero
//! tag in bits [63:56] failed the TxSZ check and took an AddressSize fault
//! even with TBIx=1. That broke every MTE/HWASan/tagged-pointer guest.

use super::*;

const TBI0: u64 = 1 << 37;
const TBI1: u64 = 1 << 38;
const TBID0: u64 = 1 << 51;
const TBI_EL2: u64 = 1 << 20;
const LEAF: u64 = (1 << 10) | (1 << 6); // AF, AP=01 (RW at EL1 and EL0)
const PA_LOW: u64 = 0x5_0000;
const PA_HIGH: u64 = 0x6_0000;
const LOW_VA: u64 = 0x1000;
const HIGH_VA: u64 = 0xFFFF_FFFF_FFFF_F000;
const TAGGED_LOW: u64 = 0xAB00_0000_0000_1000;
const TAGGED_HIGH: u64 = 0x12FF_FFFF_FFFF_F000;

/// Map `va` through a 39-bit table set rooted at `root`.
fn map_page(mem: &mut TestMem, root: u64, va: u64, pa: u64) {
    let (l2, l3) = (root + 0x1000, root + 0x2000);
    mem.store_u64(root + ((va >> 30) & 0x1FF) * 8, l2 | 0x3);
    mem.store_u64(l2 + ((va >> 21) & 0x1FF) * 8, l3 | 0x3);
    mem.store_u64(l3 + ((va >> 12) & 0x1FF) * 8, pa | LEAF | 0x3);
}

/// EL1 machine with both ranges mapped: LOW_VA -> PA_LOW, HIGH_VA -> PA_HIGH.
fn machine(tcr_extra: u64) -> (Aarch64ArchState, TestMem) {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25 | (25 << 16) | tcr_extra;
    a.ttbr0_el1 = 0x10_0000;
    a.ttbr1_el1 = 0x20_0000;
    let mut mem = TestMem::new();
    map_page(&mut mem, a.ttbr0_el1, LOW_VA, PA_LOW);
    map_page(&mut mem, a.ttbr1_el1, HIGH_VA, PA_HIGH);
    (a, mem)
}

fn xlate(
    a: &Aarch64ArchState,
    mem: &mut TestMem,
    va: u64,
    access: MmuAccess,
    tlb: Option<&mut Tlb>,
) -> Result<u64, MmuFault> {
    translate_cfg(&MmuConfig::from_arch(a), va, access, mem, tlb)
}

#[test]
fn tbi_ignores_the_top_byte_of_a_data_address() {
    // #332: the tag made the VA fail the T0SZ check, so TBI0=1 was inert.
    let (a, mut mem) = machine(TBI0);
    assert_eq!(
        xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Read, None).ok(),
        Some(PA_LOW)
    );
    assert_eq!(
        xlate(&a, &mut mem, LOW_VA, MmuAccess::Read, None).ok(),
        Some(PA_LOW)
    );
}

#[test]
fn tagged_address_still_faults_when_tbi_is_clear() {
    // Neighbour of #332: with TBI0=0 the tag is part of the address.
    let (a, mut mem) = machine(0);
    let e = xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Read, None).unwrap_err();
    assert_eq!(e.kind, FaultKind::AddressSize);
}

#[test]
fn tbi1_ignores_the_top_byte_of_an_upper_range_address() {
    // #332: same defect in the TTBR1 range; tag sign-extends from bit 55.
    let (a, mut mem) = machine(TBI1);
    assert_eq!(
        xlate(&a, &mut mem, TAGGED_HIGH, MmuAccess::Read, None).ok(),
        Some(PA_HIGH)
    );
    let (a, mut mem) = machine(TBI0);
    let e = xlate(&a, &mut mem, TAGGED_HIGH, MmuAccess::Read, None).unwrap_err();
    assert_eq!(e.kind, FaultKind::AddressSize, "TBI1=0 keeps the tag");
}

#[test]
fn tbid0_makes_an_instruction_fetch_of_a_tagged_address_fault() {
    // #332: TBID suppresses TBI for instruction fetches only.
    let (a, mut mem) = machine(TBI0 | TBID0);
    assert_eq!(
        xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Read, None).ok(),
        Some(PA_LOW)
    );
    assert_eq!(
        xlate(&a, &mut mem, LOW_VA, MmuAccess::Execute, None).ok(),
        Some(PA_LOW)
    );
    let e = xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Execute, None).unwrap_err();
    assert_eq!(e.kind, FaultKind::AddressSize);
}

#[test]
fn tagged_and_untagged_addresses_share_tlb_entries() {
    // #332: the TLB was keyed on the tagged VA, so the two spellings of one
    // address must not diverge (the debug_assert in translate_cfg also
    // checks the hit against the full path).
    for order in [[LOW_VA, TAGGED_LOW], [TAGGED_LOW, LOW_VA]] {
        let (a, mut mem) = machine(TBI0);
        let mut tlb = Tlb::new();
        assert_eq!(
            xlate(&a, &mut mem, order[0], MmuAccess::Read, Some(&mut tlb)).ok(),
            Some(PA_LOW)
        );
        // Wipe the tables: only a TLB hit can answer now.
        mem.data.clear();
        assert_eq!(
            xlate(&a, &mut mem, order[1], MmuAccess::Read, Some(&mut tlb)).ok(),
            Some(PA_LOW),
            "second spelling must hit the first one's TLB entry"
        );
    }
}

#[test]
fn a_faulting_tagged_access_reports_the_original_tagged_va() {
    // #332: only the translation uses the canonical VA; FAR keeps the tag.
    let (a, mut mem) = machine(TBI0);
    let va = 0xCD00_0000_0000_2000;
    let e = xlate(&a, &mut mem, va, MmuAccess::Read, None).unwrap_err();
    assert_eq!(e.kind, FaultKind::Translation);
    assert_eq!(e.va, va);
    assert_eq!(e.far, va);
}

#[test]
fn el2_single_range_tbi_ignores_the_top_byte() {
    // #332: EL2 with E2H=0 takes TBI from TCR_EL2 bit 20; tag is zeroed.
    let mut a = Aarch64ArchState::new();
    a.current_el = 2;
    a.sctlr_el2 = 1;
    a.tcr_el2 = 25 | TBI_EL2;
    a.ttbr0_el2 = 0x10_0000;
    let mut mem = TestMem::new();
    map_page(&mut mem, a.ttbr0_el2, LOW_VA, PA_LOW);
    assert_eq!(
        xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Read, None).ok(),
        Some(PA_LOW)
    );
    a.tcr_el2 = 25;
    let e = xlate(&a, &mut mem, TAGGED_LOW, MmuAccess::Read, None).unwrap_err();
    assert_eq!(e.kind, FaultKind::AddressSize);
}
