use super::*;

#[test]
fn ttbr1_for_upper_addresses() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25 | (25 << 16); // T0SZ=25, T1SZ=25
    let mut mem = TestMem::new();

    // TTBR0 for lower half.
    let ttbr0_base: u64 = 0x1_0000;
    a.ttbr0_el1 = ttbr0_base;

    // TTBR1 for upper half.
    let ttbr1_base: u64 = 0xA_0000;
    a.ttbr1_el1 = ttbr1_base;

    // Use a kernel VA whose L1/L2/L3 indices are all 0 within the
    // TTBR1 address space.  With T1SZ=25 the VA range starts at
    // 0xFFFF_FF80_0000_0000.  L1[0], L2[0], L3[0].
    let va = 0xFFFF_FF80_0000_0000u64;

    // Set up TTBR1 page tables for kernel VA.
    let l2_table: u64 = 0xB_0000;
    mem.store_u64(ttbr1_base, l2_table | 0x3); // L1[0]
    let l3_table: u64 = 0xC_0000;
    mem.store_u64(l2_table, l3_table | 0x3); // L2[0]
    let page_pa: u64 = 0xD_0000;
    mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3); // L3[0]

    // Upper-half VA (bit63=1): should use TTBR1.
    let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, page_pa | (va & 0xFFF));
}

// -----------------------------------------------------------------------
// Test: Level 1 block descriptor (1 GB).
// -----------------------------------------------------------------------

#[test]
fn epd1_blocks_upper_half_walk() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25 | (25 << 16) | (1 << 23);
    a.ttbr1_el1 = 0xA_0000;
    let mut mem = TestMem::new();

    let va = 0xFFFF_FF80_0000_0000u64;
    let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Translation);
    assert_eq!(fault.level, 0);
}

#[test]
fn gap_address_faults_before_walk() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25 | (25 << 16);
    let mut mem = TestMem::new();

    let va = 0x0001_0000_0000_0000u64;
    let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::AddressSize);
    assert_eq!(fault.level, 0);
}

#[test]
fn el2_non_vhe_uses_ttbr0_el2_single_space() {
    let mut a = make_state_mmu_on();
    a.current_el = 2;
    a.sctlr_el2 = 1;
    a.sctlr_el1 = 0;
    a.tcr_el2 = 25;
    a.ttbr0_el2 = 0x8_0000;
    let mut mem = TestMem::new();

    let l2_table = 0x8_1000;
    let l3_table = 0x8_2000;
    let page_pa = 0x9_0000;
    mem.store_u64(a.ttbr0_el2, l2_table | 0x3);
    mem.store_u64(l2_table, l3_table | 0x3);
    mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

    let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, page_pa);
}

#[test]
fn el2_non_vhe_upper_half_faults() {
    let mut a = make_state_mmu_on();
    a.current_el = 2;
    a.sctlr_el2 = 1;
    a.sctlr_el1 = 0;
    a.tcr_el2 = 25;
    let mut mem = TestMem::new();

    let va = 0xFFFF_FF80_0000_0000u64;
    let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::AddressSize);
    assert_eq!(fault.level, 0);
}

#[test]
fn el2_vhe_uses_ttbr1_el2_for_upper_half() {
    let mut a = make_state_mmu_on();
    a.current_el = 2;
    a.sctlr_el2 = 1;
    a.sctlr_el1 = 0;
    a.hcr_el2 = HCR_E2H;
    a.tcr_el2 = 25 | (25 << 16);
    a.ttbr1_el2 = 0xA_0000;
    let mut mem = TestMem::new();

    let va = 0xFFFF_FF80_0000_0000u64;
    let l2_table = 0xA_1000;
    let l3_table = 0xA_2000;
    let page_pa = 0xB_0000;
    mem.store_u64(a.ttbr1_el2, l2_table | 0x3);
    mem.store_u64(l2_table, l3_table | 0x3);
    mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

    let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, page_pa | (va & 0xFFF));
}

#[test]
fn el3_uses_tcr_el3_and_ttbr0_el3() {
    let mut a = make_state_mmu_on();
    a.current_el = 3;
    a.sctlr_el3 = 1;
    a.sctlr_el1 = 0;
    a.tcr_el3 = 25;
    a.ttbr0_el3 = 0xC_0000;
    let mut mem = TestMem::new();

    let l2_table = 0xC_1000;
    let l3_table = 0xC_2000;
    let page_pa = 0xD_0000;
    mem.store_u64(a.ttbr0_el3, l2_table | 0x3);
    mem.store_u64(l2_table, l3_table | 0x3);
    mem.store_u64(l3_table, page_pa | (1 << 10) | (1u64 << 53) | 0x3);

    let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, page_pa);

    let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

// -----------------------------------------------------------------------
// Test: Attribute index extracted correctly.
// -----------------------------------------------------------------------
