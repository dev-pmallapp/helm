use super::*;

#[test]
fn mmu_off_identity_translation() {
    let a = make_state_mmu_off();
    let mut mem = TestMem::new();
    let result = translate(&a, 0x4000_0000, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, 0x4000_0000);
}

// -----------------------------------------------------------------------
// Test: Level 2 block descriptor (2 MB).
// -----------------------------------------------------------------------

#[test]
fn level2_block_2mb() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 16; // T0SZ=16 => 48-bit VA, start at level 0
    let mut mem = TestMem::new();

    let pgd_base: u64 = 0x1_0000;
    a.ttbr0_el1 = pgd_base;

    // L0[0] -> table at 0x2_0000
    let l1_table: u64 = 0x2_0000;
    mem.store_u64(pgd_base, l1_table | 0x3); // valid table

    // L1[0] -> table at 0x3_0000
    let l2_table: u64 = 0x3_0000;
    mem.store_u64(l1_table, l2_table | 0x3); // valid table

    // L2[0] -> 2 MB block at PA 0x8000_0000
    let block_pa: u64 = 0x8000_0000;
    mem.store_u64(l2_table, block_pa | (1 << 10) | 0x1); // valid block (bit1=0, bit0=1)

    // VA 0x10_0000: L0 idx=0, L1 idx=0, L2 idx=0, offset=0x10_0000
    let va = 0x0000_0000_0010_0000;
    let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, block_pa | (va & 0x1F_FFFF));
}

// -----------------------------------------------------------------------
// Test: Level 3 page descriptor (4 KB).
// -----------------------------------------------------------------------

#[test]
fn level3_page_4kb() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25; // T0SZ=25 => 39-bit VA, start at level 1
    let mut mem = TestMem::new();

    let l1_base: u64 = 0x1_0000;
    a.ttbr0_el1 = l1_base;

    // L1[0] -> table at 0x2_0000
    let l2_table: u64 = 0x2_0000;
    mem.store_u64(l1_base, l2_table | 0x3);

    // L2[0] -> table at 0x3_0000
    let l3_table: u64 = 0x3_0000;
    mem.store_u64(l2_table, l3_table | 0x3);

    // L3[0] -> 4KB page at PA 0x5_0000
    let page_pa: u64 = 0x5_0000;
    mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3); // valid page

    let va = 0x0000_0000_0000_0042;
    let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, page_pa | 0x42);
}

// -----------------------------------------------------------------------
// Test: Translation fault from invalid descriptor.
// -----------------------------------------------------------------------

#[test]
fn translation_fault_invalid_descriptor() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25;
    let mut mem = TestMem::new();

    let l1_base: u64 = 0x1_0000;
    a.ttbr0_el1 = l1_base;

    // L1[0] = 0 (invalid).
    mem.store_u64(l1_base, 0);

    let result = translate(&a, 0x0, MmuAccess::Read, &mut mem, None);
    assert!(result.is_err());
    let fault = result.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Translation);
    assert_eq!(fault.level, 1);
}

// -----------------------------------------------------------------------
// Test: Permission fault -- write to read-only mapping.
// -----------------------------------------------------------------------

#[test]
fn permission_fault_write_to_ro() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25;
    let mut mem = TestMem::new();

    let l1_base: u64 = 0x1_0000;
    a.ttbr0_el1 = l1_base;

    // L1[0] -> table
    let l2_table: u64 = 0x2_0000;
    mem.store_u64(l1_base, l2_table | 0x3);

    // L2[0] -> table
    let l3_table: u64 = 0x3_0000;
    mem.store_u64(l2_table, l3_table | 0x3);

    // L3[0] -> page with AP=0b10 (RO at EL1)
    let page_pa: u64 = 0x5_0000;
    let ap_ro: u64 = 0b10 << 6;
    mem.store_u64(l3_table, page_pa | (1 << 10) | ap_ro | 0x3);

    // Read should succeed.
    let result = translate(&a, 0, MmuAccess::Read, &mut mem, None);
    assert!(result.is_ok());

    // Write should fail with Permission fault.
    let result = translate(&a, 0, MmuAccess::Write, &mut mem, None);
    assert!(result.is_err());
    let fault = result.unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

// -----------------------------------------------------------------------
// Test: TTBR1 selected for upper-half (kernel) addresses.
// -----------------------------------------------------------------------

#[test]
fn level1_block_1gb() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 16; // T0SZ=16 => 48-bit VA, start at level 0
    let mut mem = TestMem::new();

    let pgd_base: u64 = 0x1_0000;
    a.ttbr0_el1 = pgd_base;

    // L0[0] -> table at 0x2_0000
    let l1_table: u64 = 0x2_0000;
    mem.store_u64(pgd_base, l1_table | 0x3);

    // L1[0] -> 1 GB block at PA 0x4000_0000
    let block_pa: u64 = 0x4000_0000;
    mem.store_u64(l1_table, block_pa | (1 << 10) | 0x1); // valid block

    let va = 0x1234_5678u64;
    let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, block_pa | (va & 0x3FFF_FFFF));
}

// -----------------------------------------------------------------------
// Test: Fault syndrome encoding carries the correct level.
// -----------------------------------------------------------------------

#[test]
fn mmu_fault_encodes_level() {
    let fault = stage1_fault(0x1000, 2, FaultKind::Translation);
    let iss = fault.iss_data(false);
    // Translation fault level 2: 0b000110 = 0x06
    assert_eq!(iss & 0x3F, 0b000110);
}

// -----------------------------------------------------------------------
// Test: Data-abort WnR bit set for write faults.
// -----------------------------------------------------------------------

#[test]
fn data_abort_wnr_bit() {
    let fault = stage1_fault(0x2000, 3, FaultKind::Permission);

    // Read fault: WnR = 0.
    let iss_read = fault.iss_data(false);
    assert_eq!(iss_read & (1 << 6), 0);

    // Write fault: WnR = 1.
    let iss_write = fault.iss_data(true);
    assert_ne!(iss_write & (1 << 6), 0);
}

// -----------------------------------------------------------------------
// Test: Instruction-abort syndrome encoding.
// -----------------------------------------------------------------------

#[test]
fn insn_abort_syndrome() {
    let fault = stage1_fault(0x3000, 1, FaultKind::Permission);
    let iss = fault.iss_insn();
    // Permission fault level 1: 0b001101 = 0x0D
    assert_eq!(iss & 0x3F, 0b001101);
}

// -----------------------------------------------------------------------
// Test: Address size fault encoding.
// -----------------------------------------------------------------------

#[test]
fn address_size_fault_encoding() {
    let fault = stage1_fault(0, 0, FaultKind::AddressSize);
    let iss = fault.iss_data(false);
    // Address size fault level 0: 0b000000
    assert_eq!(iss & 0x3F, 0b000000);
}

// -----------------------------------------------------------------------
// Test: Access flag fault encoding.
// -----------------------------------------------------------------------

#[test]
fn access_flag_fault_encoding() {
    let fault = stage1_fault(0, 2, FaultKind::AccessFlag);
    let iss = fault.iss_data(false);
    // Access flag fault level 2: 0b001010
    assert_eq!(iss & 0x3F, 0b001010);
}

// -----------------------------------------------------------------------
// Test: Non-zero page offset preserved through 4KB translation.
// -----------------------------------------------------------------------

#[test]
fn page_offset_preserved() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25; // T0SZ=25 => 39-bit VA
    let mut mem = TestMem::new();

    let l1_base: u64 = 0x1_0000;
    a.ttbr0_el1 = l1_base;

    let l2_table: u64 = 0x2_0000;
    mem.store_u64(l1_base, l2_table | 0x3);
    let l3_table: u64 = 0x3_0000;
    mem.store_u64(l2_table, l3_table | 0x3);
    let page_pa: u64 = 0x7_0000;
    mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

    // Translate with various offsets within the page.
    for offset in [0x000u64, 0x100, 0x7FF, 0xFFF] {
        let va = offset;
        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(
            result.pa,
            page_pa | offset,
            "offset {offset:#x} not preserved"
        );
    }
}

// -----------------------------------------------------------------------
// Test: EL1 execute access allowed when PXN clear.
// -----------------------------------------------------------------------

#[test]
fn execute_access_allowed() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    let page_pa: u64 = 0x5_0000;
    map_lower_l3_page(&mut a, &mut mem, 0, page_pa, (0b10 << 6) | (1 << 10));

    let result = translate(&a, 0, MmuAccess::Execute, &mut mem, None);
    assert!(result.is_ok());
}

#[test]
fn access_flag_fault_when_af_clear_and_ha_disabled() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 0);

    let fault = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::AccessFlag);
    assert_eq!(fault.level, 3);
}

#[test]
fn access_flag_clear_allowed_when_ha_enabled() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    a.tcr_el1 |= 1u64 << 39; // HA
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 0);

    let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, 0x5_0000);
}

#[test]
fn el0_read_faults_without_user_access() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 1 << 10);

    let fault = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

#[test]
fn el0_write_allowed_for_ap01() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (0b01 << 6));

    let result = translate(&a, 0, MmuAccess::Write, &mut mem, None).unwrap();
    assert_eq!(result.pa, 0x5_0000);
}

#[test]
fn el0_write_faults_for_user_ro_page() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (0b11 << 6));

    let fault = translate(&a, 0, MmuAccess::Write, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

#[test]
fn el0_execute_faults_when_uxn_set() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(
        &mut a,
        &mut mem,
        0,
        0x5_0000,
        (1 << 10) | (0b01 << 6) | (1u64 << 54),
    );

    let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

#[test]
fn el1_execute_faults_when_pxn_set() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (1u64 << 53));

    let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

#[test]
fn attr_index_extracted() {
    let mut a = make_state_mmu_on();
    a.tcr_el1 = 25;
    let mut mem = TestMem::new();

    let l1_base: u64 = 0x1_0000;
    a.ttbr0_el1 = l1_base;

    let l2_table: u64 = 0x2_0000;
    mem.store_u64(l1_base, l2_table | 0x3);
    let l3_table: u64 = 0x3_0000;
    mem.store_u64(l2_table, l3_table | 0x3);

    // Page with AttrIndx = 5 (bits[4:2] = 0b101).
    let page_pa: u64 = 0x5_0000;
    let attr_idx_val: u64 = 5 << 2; // AttrIndx[2:0] in bits[4:2]
    mem.store_u64(l3_table, page_pa | (1 << 10) | attr_idx_val | 0x3);

    let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.attr_idx, 5);
}

// -----------------------------------------------------------------------
// Issue #116: the TLB hit path.
// -----------------------------------------------------------------------

/// LDTR/STTR are checked with EL0 permissions at EL1, and at EL2 only when
/// HCR_EL2.{E2H,TGE} = {1,1}; anywhere else they are ordinary accesses.
/// Issue #38: there was no way to ask the MMU for that check at all.
#[test]
fn unprivileged_access_uses_el0_permissions_only_where_the_architecture_says() {
    let base = MmuConfig::from_arch(&make_state_mmu_on());
    let at = |el: u8, hcr: u64| MmuConfig {
        current_el: el,
        hcr_el2: hcr,
        ..base
    };
    let tge = 1u64 << 27;
    assert_eq!(at(1, 0).unprivileged_access(false), MmuAccess::ReadUnpriv);
    assert_eq!(at(1, 0).unprivileged_access(true), MmuAccess::WriteUnpriv);
    assert_eq!(
        at(2, HCR_E2H | tge).unprivileged_access(false),
        MmuAccess::ReadUnpriv
    );
    assert_eq!(
        at(2, HCR_E2H | tge).unprivileged_access(true),
        MmuAccess::WriteUnpriv
    );
    // The neighbouring levels keep the ordinary access.
    assert_eq!(at(0, 0).unprivileged_access(false), MmuAccess::Read);
    assert_eq!(at(0, 0).unprivileged_access(true), MmuAccess::Write);
    assert_eq!(at(2, 0).unprivileged_access(false), MmuAccess::Read);
    assert_eq!(at(2, HCR_E2H).unprivileged_access(true), MmuAccess::Write);
    assert_eq!(at(3, 0).unprivileged_access(false), MmuAccess::Read);
}

/// An unprivileged access must not ride a TLB entry filled by a privileged
/// one: the hit path re-checks the cached AP bits with the EL0 rule. Issue #38.
#[test]
fn unprivileged_read_after_a_privileged_one_still_faults_on_an_el1_only_page() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    // AP[2:1] = 0b00: read/write at EL1, no access at EL0.
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x8_0000, 1 << 10);
    let cfg = MmuConfig::from_arch(&a);
    let mut tlb = Tlb::new();
    assert!(translate_cfg(&cfg, 0x4000, MmuAccess::Read, &mut mem, Some(&mut tlb)).is_ok());
    for access in [MmuAccess::ReadUnpriv, MmuAccess::WriteUnpriv] {
        let fault = translate_cfg(&cfg, 0x4000, access, &mut mem, Some(&mut tlb))
            .expect_err("EL0 may not touch an AP=00 page");
        assert_eq!(fault.kind, FaultKind::Permission, "{access:?}");
        assert_eq!(fault.level, 3, "{access:?}");
    }
}

/// The neighbouring case: on a page EL0 may read and write, the unprivileged
/// accesses translate. Issue #38.
#[test]
fn unprivileged_access_translates_on_a_page_el0_may_use() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    // AP[2:1] = 0b01: read/write at EL1 and EL0.
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x8_0000, (1 << 10) | (0b01 << 6));
    let cfg = MmuConfig::from_arch(&a);
    let mut tlb = Tlb::new();
    for access in [MmuAccess::ReadUnpriv, MmuAccess::WriteUnpriv] {
        assert_eq!(
            translate_cfg(&cfg, 0x4000, access, &mut mem, Some(&mut tlb)).ok(),
            Some(0x8_0000),
            "{access:?}"
        );
    }
}
