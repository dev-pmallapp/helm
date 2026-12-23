use super::*;

#[test]
fn el1_stage2_translation_works_with_stage1_disabled() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x4000,
        0x1234_5000,
        (1 << 10) | (0b11 << 6),
    );

    let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, 0x1234_5123);
}

/// A combined stage-1 + stage-2 translation is cached in the TLB, and the
/// TLB hit path re-runs `check_permissions()` against the cached
/// `ap` / `pxn` / `uxn`. When the stage-2 path returned a zeroed stage-1
/// encoding, that re-check read as "no EL0 access", so the first EL0 access
/// to a page walked and succeeded while every later one took a bogus
/// level-3 permission fault — which stalled the L4Re bootstrap forever on
/// sigma0's second instruction fetch.
#[test]
fn el0_stage2_tlb_hit_keeps_effective_permissions() {
    for access in [MmuAccess::Read, MmuAccess::Write, MmuAccess::Execute] {
        let mut a = Aarch64ArchState::new();
        a.current_el = 0;
        // TGE=1 bypasses stage 1 for EL0, so stage 2 is the only
        // restriction — exactly the regime Fiasco runs L4 tasks in.
        a.hcr_el2 = HCR_VM | HCR_TGE;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            0x1234_5000,
            // AF | S2AP=RW | XN[1:0]=0b00 (executable at EL0 and EL1)
            (1 << 10) | (0b11 << 6),
        );

        let mut tlb = Tlb::new();
        let first = translate(&a, 0x4123, access, &mut mem, Some(&mut tlb))
            .unwrap_or_else(|e| panic!("{access:?}: first access faulted: {e:?}"));
        assert_eq!(first.pa, 0x1234_5123);

        let second = translate(&a, 0x4123, access, &mut mem, Some(&mut tlb))
            .unwrap_or_else(|e| panic!("{access:?}: TLB-hit access faulted: {e:?}"));
        assert_eq!(second.pa, 0x1234_5123);
    }
}

/// #58: the combined stage 1 + stage 2 TLB hit path re-checked the cached
/// permissions with `check_permissions(..)?`, which always reports a
/// stage-1 fault (no target EL, no IPA) even when stage 2 denied the access.
/// The hypervisor then never saw the fault. A denied hit must fall through
/// to the full walk so the miss path's stage/level/IPA reporting applies.
#[test]
fn stage2_write_to_read_only_page_on_tlb_hit_faults_to_el2() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x4000,
        0x1234_5000,
        // AF | S2AP=read-only
        (1 << 10) | (0b01 << 6),
    );

    let expected = translate(&a, 0x4123, MmuAccess::Write, &mut mem, None).unwrap_err();
    assert_eq!(expected.target_el, Some(2));

    let mut tlb = Tlb::new();
    translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
    let fault = translate(&a, 0x4123, MmuAccess::Write, &mut mem, Some(&mut tlb))
        .expect_err("write to a stage-2 read-only page must fault");

    assert_eq!(fault.kind, FaultKind::Permission);
    assert_eq!(fault.level, 3);
    assert_eq!(fault.target_el, Some(2));
    assert_eq!(fault.ipa, expected.ipa);
    assert!(fault.ipa.is_some());
    assert_eq!(fault.far, expected.far);
    assert_eq!(fault.level, expected.level);
    assert_eq!(fault.kind, expected.kind);
}

/// Neighbouring case for #58: a stage-1 denial on a TLB hit is still a
/// stage-1 fault, taken at EL1 (`target_el == None`), not routed to EL2.
#[test]
fn stage1_write_to_read_only_page_on_tlb_hit_stays_a_stage1_fault() {
    let mut a = make_state_mmu_on();
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    let ipa_page: u64 = 0x6000_0000;
    // AF | AP[2]=1 (read-only at EL1)
    map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, (1 << 10) | (1 << 7));
    map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        ipa_page,
        0x7000_0000,
        (1 << 10) | (0b11 << 6),
    );

    let mut tlb = Tlb::new();
    translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
    let fault = translate(&a, 0x4123, MmuAccess::Write, &mut mem, Some(&mut tlb))
        .expect_err("write to a stage-1 read-only page must fault");

    assert_eq!(fault.kind, FaultKind::Permission);
    assert_eq!(fault.target_el, None);
    assert_eq!(fault.ipa, None);
}

/// Stage-2 `XN[1:0]` is one two-bit field, not two independent per-EL
/// execute-never bits: `0b10` denies execution at both ELs and `0b11`
/// denies it only at EL1.
#[test]
fn stage2_xn_field_decodes_as_a_pair() {
    let perms = |xn: u64| stage2_permissions((1 << 10) | (0b11 << 6) | (xn << 53));

    for (xn, el0, el1) in [
        (0b00, true, true),
        (0b01, false, true),
        (0b10, false, false),
        (0b11, true, false),
    ] {
        let p = perms(xn);
        assert_eq!(p.el0_executable, el0, "XN={xn:#04b} EL0");
        assert_eq!(p.el1_executable, el1, "XN={xn:#04b} EL1");
    }
}

/// The composed encoding must still *deny* what stage 2 denies, both on the
/// initial walk and on the later TLB hit.
#[test]
fn el0_stage2_tlb_hit_still_denies_what_stage2_denies() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 0;
    a.hcr_el2 = HCR_VM | HCR_TGE;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x4000,
        0x1234_5000,
        // AF | S2AP=read-only | XN[1:0]=0b10 (not executable at either EL)
        (1 << 10) | (0b01 << 6) | (0b10 << 53),
    );

    let mut tlb = Tlb::new();
    // Prime the TLB with a permitted access.
    translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();

    for denied in [MmuAccess::Write, MmuAccess::Execute] {
        let fault = translate(&a, 0x4123, denied, &mut mem, Some(&mut tlb))
            .expect_err(&format!("{denied:?} should have been denied"));
        assert_eq!(fault.kind, FaultKind::Permission, "{denied:?}");
    }
}

#[test]
fn el1_stage1_and_stage2_translation_compose() {
    let mut a = make_state_mmu_on();
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    let ipa_page: u64 = 0x6000_0000;
    let pa_page: u64 = 0x7000_0000;
    map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);
    map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        ipa_page,
        pa_page,
        (1 << 10) | (0b11 << 6),
    );

    let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, pa_page | 0x123);
}

/// #66: the stage-1 walk read its tables at the IPA in TTBR0_EL1 as if it
/// were a PA. Under stage 2 every table address is an IPA, so a guest whose
/// RAM is not identity-mapped lost its first fetch after enabling the MMU.
#[test]
fn stage1_tables_are_read_through_stage2() {
    let mut a = make_state_mmu_on();
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);
    // Move the tables: they live at IPA + 0x5000_0000 only.
    for (addr, val) in std::mem::take(&mut mem.data) {
        mem.store_u64(addr + 0x5000_0000, val);
    }
    map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0x5000_0000);
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x6000_0000,
        0x7000_0000,
        (1 << 10) | (0b11 << 6),
    );

    let r = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(r.pa, 0x7000_0123);
}

/// #66: a stage-1 table that stage 2 does not map is a stage-2 fault on the
/// walk: EL2, S1PTW set, HPFAR = the IPA of the descriptor, FAR = the VA.
#[test]
fn unmapped_stage1_table_faults_to_el2_with_s1ptw() {
    let mut a = make_state_mmu_on();
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);

    let f = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(f.target_el, Some(2));
    assert_eq!(f.ipa, Some(0x1_0000));
    assert_eq!(f.far, 0x4123);
    assert_eq!(f.iss_data(false), 0x86); // S1PTW | translation fault, level 2
    assert_eq!(f.iss_insn(), 0x86);
}

/// Neighbouring case for #66: when stage 2 fails on the output address, not
/// on a table, S1PTW stays clear and the IPA is the page's.
#[test]
fn unmapped_output_page_faults_to_el2_without_s1ptw() {
    let mut a = make_state_mmu_on();
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);
    map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);

    let f = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(f.target_el, Some(2));
    assert_eq!(f.ipa, Some(0x6000_0123));
    assert_eq!(f.iss_data(false), 0x06);
}

#[test]
fn el0_tge_stage2_translation_uses_va_as_ipa() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    a.hcr_el2 = HCR_VM | HCR_TGE;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();

    // If EL0 under TGE incorrectly used the EL1 stage-1 tables, this VA
    // would resolve through ipa_page instead of using VA as IPA.
    let ipa_page: u64 = 0x6000_0000;
    let pa_page: u64 = 0x7000_0000;
    map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x4000,
        pa_page,
        (1 << 10) | (0b11 << 6),
    );

    let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
    assert_eq!(result.pa, pa_page | 0x123);
}

#[test]
fn el0_tge_stage2_fault_reports_ipa_from_va() {
    let mut a = make_state_mmu_on();
    a.current_el = 0;
    a.hcr_el2 = HCR_VM | HCR_TGE;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();

    let ipa_page: u64 = 0x6000_0000;
    map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);

    let fault = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Translation);
    assert_eq!(fault.target_el, Some(2));
    assert_eq!(fault.ipa, Some(0x4123));
    assert_eq!(fault.far, 0x4123);
}

#[test]
fn el1_stage2_fault_targets_el2() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    a.vtcr_el2 = 0;
    let mut mem = TestMem::new();

    let fault = translate(&a, 0x4000, MmuAccess::Read, &mut mem, None).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Translation);
    assert_eq!(fault.target_el, Some(2));
    assert_eq!(fault.ipa, Some(0x4000));
    assert_eq!(fault.far, 0x4000);
}

#[test]
fn el1_stage2_translation_works_for_l4re_vm_basic_style_vtcr() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x7fec_4000;
    a.vtcr_el2 = 0x8005_3590;
    let mut mem = TestMem::new();

    let ipa = 0x0040_498c_u64;
    let pa = 0x4129_7000_u64 + 0x498c;

    let l1_base = a.vttbr_el2;
    let l2_base = 0x7fec_7000_u64;
    let l3_base = 0x7fec_8000_u64;

    let l1_index = ((ipa >> 30) & 0x1FF) * 8;
    let l2_index = ((ipa >> 21) & 0x1FF) * 8;
    let l3_index = ((ipa >> 12) & 0x1FF) * 8;

    mem.store_u64(l1_base + l1_index, l2_base | 0x3);
    mem.store_u64(l2_base + l2_index, l3_base | 0x3);
    mem.store_u64(
        l3_base + l3_index,
        (pa & !0xFFF) | (1 << 10) | (0b11 << 6) | 0x3,
    );

    let translated = translate(&a, ipa, MmuAccess::Execute, &mut mem, None).unwrap();
    assert_eq!(translated.pa, pa);
}

#[test]
fn el1_stage2_translation_still_works_for_l0_root_style_sl0_2() {
    let mut a = Aarch64ArchState::new();
    a.current_el = 1;
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x7fec_4000;
    a.vtcr_el2 = 0x8005_3590;
    let mut mem = TestMem::new();

    let ipa = 0x0040_498c_u64;
    let pa = 0x4129_7000_u64 + 0x498c;

    let l0_base = a.vttbr_el2;
    let l1_base = 0x7fec_7000_u64;
    let l2_base = 0x7fed_4000_u64;
    let l3_base = 0x7fed_8000_u64;

    let l0_index = ((ipa >> 39) & 0x1FF) * 8;
    let l1_index = ((ipa >> 30) & 0x1FF) * 8;
    let l2_index = ((ipa >> 21) & 0x1FF) * 8;
    let l3_index = ((ipa >> 12) & 0x1FF) * 8;

    mem.store_u64(l0_base + l0_index, l1_base | 0x3);
    mem.store_u64(l1_base + l1_index, l2_base | 0x3);
    mem.store_u64(l2_base + l2_index, l3_base | 0x3);
    mem.store_u64(
        l3_base + l3_index,
        (pa & !0xFFF) | (1 << 10) | (0b11 << 6) | 0x3,
    );

    let translated = translate(&a, ipa, MmuAccess::Execute, &mut mem, None).unwrap();
    assert_eq!(translated.pa, pa);
}
