use super::*;

/// Issue #33: the JIT keeps an inline copy of translations and drops it
/// when this counter moves, so an invalidation that forgot to bump it
/// would leave compiled code reading through a stale mapping.
#[test]
fn every_tlb_invalidation_bumps_the_generation() {
    let mut tlb = Tlb::new();
    let mut last = tlb.generation();
    let mut bumped = |tlb: &Tlb, what: &str| {
        assert_ne!(tlb.generation(), last, "{what} did not bump the generation");
        last = tlb.generation();
    };
    tlb.flush();
    bumped(&tlb, "flush");
    tlb.invalidate_va(0x1000);
    bumped(&tlb, "invalidate_va");
    tlb.flush_asid(3);
    bumped(&tlb, "flush_asid");
    tlb.flush_vmid(3);
    bumped(&tlb, "flush_vmid");
    tlb.flush_ipa(3, 0x2000);
    bumped(&tlb, "flush_ipa");
}

#[test]
fn filling_the_tlb_does_not_bump_the_generation() {
    let mut tlb = Tlb::new();
    let before = tlb.generation();
    let result = TranslateResult {
        pa: 0x2000,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };
    tlb.insert(0x1000, result, 7);
    assert!(tlb.lookup(0x1000, 7).is_some());
    assert_eq!(tlb.generation(), before);
}

#[test]
fn tlb_flush_asid_only_removes_matching_entries() {
    let mut tlb = Tlb::new();
    let result = TranslateResult {
        pa: 0x8000_0000,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };

    tlb.insert(0x1000, result, 0x0012_0000_0000_0000);
    tlb.insert(0x2000, result, 0x0034_0000_0000_0000);

    assert!(tlb.lookup(0x1000, 0x0012_0000_0000_0000).is_some());
    assert!(tlb.lookup(0x2000, 0x0034_0000_0000_0000).is_some());

    tlb.flush_asid(0x12);

    assert!(tlb.lookup(0x1000, 0x0012_0000_0000_0000).is_none());
    assert!(tlb.lookup(0x2000, 0x0034_0000_0000_0000).is_some());
}

#[test]
fn tlb_tag_uses_ttbr1_asid_when_a1_set() {
    let tcr_el1 = (1u64 << 22) | (1u64 << 36);
    let ttbr0_el1 = 0x0011_0000_0001_0000;
    let ttbr1_el1 = 0x00aa_0000_0002_0000;
    let selected_ttbr = ttbr0_el1;

    let tag = tlb_tag(selected_ttbr, 1, tcr_el1, ttbr0_el1, ttbr1_el1);

    assert_eq!(tag & TTBR_BASE_MASK, selected_ttbr & TTBR_BASE_MASK);
    assert_eq!((tag >> TTBR_ASID_SHIFT) as u16, 0x00aa);
}

#[test]
fn tlb_lookup_with_distinct_vmid_misses() {
    // Insert a stage-2 entry under VMID 1 and confirm a lookup under
    // VMID 2 misses without disturbing the stored entry. This is the
    // observable VMID-aware contract the rest of the engine depends on.
    let mut tlb = Tlb::new();
    let result = TranslateResult {
        pa: 0x4000_0000,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };

    tlb.insert_vmid(0x1000, result, 0xdead_0000_0000_0000, 1, 0x4000_0000);

    assert!(tlb.lookup_vmid(0x1000, 0xdead_0000_0000_0000, 1).is_some());
    assert!(tlb.lookup_vmid(0x1000, 0xdead_0000_0000_0000, 2).is_none());
    // Also: the legacy `lookup()` (which targets `TLB_VMID_NONE`) must
    // not alias onto VMID-tagged entries.
    assert!(tlb.lookup(0x1000, 0xdead_0000_0000_0000).is_none());
}

#[test]
fn tlb_flush_vmid_only_removes_matching_vmid_entries() {
    let mut tlb = Tlb::new();
    let r = TranslateResult {
        pa: 0,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };

    tlb.insert_vmid(0x1000, r, 0x1000_0000_0000_0000, 1, 0xa000);
    tlb.insert_vmid(0x2000, r, 0x2000_0000_0000_0000, 2, 0xb000);
    tlb.insert(0x3000, r, 0x3000_0000_0000_0000); // non-stage-2

    tlb.flush_vmid(1);

    assert!(tlb.lookup_vmid(0x1000, 0x1000_0000_0000_0000, 1).is_none());
    assert!(tlb.lookup_vmid(0x2000, 0x2000_0000_0000_0000, 2).is_some());
    assert!(tlb.lookup(0x3000, 0x3000_0000_0000_0000).is_some());
}

#[test]
fn tlb_flush_keeps_no_vmid_entries_after_full_flush() {
    let mut tlb = Tlb::new();
    let r = TranslateResult {
        pa: 0,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };
    tlb.insert_vmid(0x1000, r, 0x1, 7, 0xc000);
    tlb.insert(0x2000, r, 0x2);

    tlb.flush();

    assert!(tlb.lookup_vmid(0x1000, 0x1, 7).is_none());
    assert!(tlb.lookup(0x2000, 0x2).is_none());
}

#[test]
fn tlb_flush_ipa_only_drops_matching_vmid_and_ipa() {
    let mut tlb = Tlb::new();
    let r = TranslateResult {
        pa: 0,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };
    // Two stage-2 entries inside VMID 1 mapping different IPAs.
    tlb.insert_vmid(0x1000, r, 0xaaaa, 1, 0x4000_0000);
    tlb.insert_vmid(0x2000, r, 0xbbbb, 1, 0x4000_1000);
    // One stage-2 entry inside VMID 2 with the same IPA as the first.
    tlb.insert_vmid(0x3000, r, 0xcccc, 2, 0x4000_0000);
    // One non-stage-2 entry whose tag happens to equal the IPA we're
    // about to flush; it must not be dropped because TLB_VMID_NONE
    // never matches a real VMID.
    tlb.insert(0x4000, r, 0xdddd);

    tlb.flush_ipa(1, 0x4000_0000);

    assert!(tlb.lookup_vmid(0x1000, 0xaaaa, 1).is_none());
    // Different IPA inside the same VMID survives.
    assert!(tlb.lookup_vmid(0x2000, 0xbbbb, 1).is_some());
    // Same IPA but different VMID survives.
    assert!(tlb.lookup_vmid(0x3000, 0xcccc, 2).is_some());
    // Non-stage-2 entry survives.
    assert!(tlb.lookup(0x4000, 0xdddd).is_some());
}

#[test]
fn tlb_flush_ipa_treats_low_bits_as_page_offset() {
    let mut tlb = Tlb::new();
    let r = TranslateResult {
        pa: 0,
        attr_idx: 0,
        ap: 0,
        pxn: false,
        uxn: false,
    };
    tlb.insert_vmid(0x9000, r, 0xeeee, 3, 0x8000_0000);

    // Argument with low 12 bits set must still match the page.
    tlb.flush_ipa(3, 0x8000_0fff);
    assert!(tlb.lookup_vmid(0x9000, 0xeeee, 3).is_none());
}

#[test]
fn vttbr_vmid_extracts_high_16_bits() {
    assert_eq!(vttbr_vmid(0x0000_0000_0000_0000), 0);
    assert_eq!(vttbr_vmid(0x00aa_0000_0000_0000), 0x00aa);
    assert_eq!(vttbr_vmid(0xbeef_0000_0000_0000), 0xbeef);
}

// -----------------------------------------------------------------------
// Test: MMU disabled => identity translation.
// -----------------------------------------------------------------------

#[test]
fn tlb_fast_path_rechecks_permissions_for_el0() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    let mut tlb = Tlb::new();
    map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 1 << 10);

    let warm = translate(&a, 0, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
    assert_eq!(warm.pa, 0x5_0000);

    a.current_el = 0;
    let fault = translate(&a, 0, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Permission);
}

/// Issue #116: every translation, a TLB hit included, went through
/// `translate_inner`, which takes the fifteen `MmuConfig` fields one by one
/// and re-derives the stage-2 condition, the active regime, the TTBR and the
/// ASID tag before it looks at the TLB. A hit cost ~18 ns where the lookup
/// itself is ~2 ns, and an idle L4Re guest translates its fetch address on
/// every dispatch. A hit must be answered without the full path.
#[test]
fn a_tlb_hit_is_answered_without_the_full_translation_path() {
    // Stage 1 at EL1.
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1234_5000, 1 << 10);
    let cfg = MmuConfig::from_arch(&a);
    let mut tlb = Tlb::new();
    translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
    FULL_TRANSLATIONS.with(|n| n.set(0));
    for off in (0..0x1000u64).step_by(0x40) {
        let pa = translate_cfg(
            &cfg,
            0x4000 | off,
            MmuAccess::Read,
            &mut mem,
            Some(&mut tlb),
        );
        assert_eq!(pa.unwrap(), 0x1234_5000 | off);
    }
    let full = FULL_TRANSLATIONS.with(|n| n.get());
    assert_eq!(full, 0, "{full} of 64 stage-1 TLB hits took the full path");

    // Stage 2 under a guest at EL1 (stage 1 + stage 2 combined entry).
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x5000, 1 << 10);
    a.hcr_el2 = HCR_VM;
    a.vttbr_el2 = 0x8_0000;
    map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
    map_stage2_l3_page(
        &mut mem,
        a.vttbr_el2,
        0x9_0000,
        0x5000,
        0x7_7000,
        (1 << 10) | (0b11 << 6),
    );
    let cfg = MmuConfig::from_arch(&a);
    let mut tlb = Tlb::new();
    translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
    FULL_TRANSLATIONS.with(|n| n.set(0));
    for _ in 0..64 {
        let pa = translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb));
        assert_eq!(pa.unwrap(), 0x7_7123);
    }
    let full = FULL_TRANSLATIONS.with(|n| n.get());
    assert_eq!(full, 0, "{full} of 64 stage-2 TLB hits took the full path");
}

/// A translation through a TLB that already holds the page must give what
/// the full path gives without a TLB: the same PA, or the same fault with
/// the same level, kind, target EL and IPA. Covers every regime the hit
/// path distinguishes, so a faster hit cannot answer for the wrong one.
#[test]
fn a_tlb_hit_gives_what_the_full_translation_gives_in_every_regime() {
    const AF: u64 = 1 << 10;
    const AP_EL0_RW: u64 = 0b01 << 6;
    const AP_RO: u64 = 0b10 << 6;
    let upper = 0xFFFF_FF80_0000_4123u64;
    let stage1 = |leaf: u64, edit: &dyn Fn(&mut Aarch64ArchState)| {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1234_5000, leaf);
        edit(&mut a);
        (a, mem)
    };
    let mut cases: Vec<(&str, Aarch64ArchState, TestMem, u64)> = Vec::new();
    let (a, m) = stage1(AF, &|_| {});
    cases.push(("EL1 lower", a, m, 0x4123));
    let (a, m) = stage1(AF, &|a| a.ttbr0_el1 |= 0x2A << 48);
    cases.push(("EL1 lower, ASID 42", a, m, 0x4123));
    let (a, m) = stage1(AF, &|a| {
        a.ttbr1_el1 = a.ttbr0_el1 | (0x7 << 48);
        a.tcr_el1 |= 1 << 22; // A1: the ASID comes from TTBR1
    });
    cases.push(("EL1 upper via TTBR1, A1", a, m, upper));
    let (a, m) = stage1(AF | AP_EL0_RW, &|a| a.current_el = 0);
    cases.push(("EL0, page EL0-accessible", a, m, 0x4123));
    let (a, m) = stage1(AF, &|a| a.current_el = 0);
    cases.push(("EL0, page EL1-only", a, m, 0x4123));
    let (a, m) = stage1(AF | AP_RO, &|_| {});
    cases.push(("EL1, read-only page", a, m, 0x4123));
    let (a, m) = stage1(AF, &|a| a.tcr_el1 |= 1 << 7);
    cases.push(("EL1, EPD0 set", a, m, 0x4123));
    let (a, m) = stage1(AF, &|_| {});
    cases.push(("EL1, VA outside both ranges", a, m, 0x0000_8000_0000_4123));
    let (a, m) = stage1(AF, &|a| {
        a.current_el = 2;
        a.sctlr_el2 = 1;
        a.tcr_el2 = 25;
        a.ttbr0_el2 = a.ttbr0_el1;
        a.sctlr_el1 = 0;
    });
    cases.push(("EL2, no E2H", a, m, 0x4123));
    let (a, m) = stage1(AF, &|a| {
        a.current_el = 2;
        a.sctlr_el2 = 1;
        a.hcr_el2 = HCR_E2H;
        a.tcr_el2 = 25 | (25 << 16);
        a.ttbr0_el2 = a.ttbr0_el1;
        a.ttbr1_el2 = a.ttbr0_el1;
    });
    cases.push(("EL2, E2H upper", a, m, upper));
    {
        let mut a = Aarch64ArchState::new();
        a.current_el = 0;
        a.hcr_el2 = HCR_VM | HCR_TGE;
        a.vttbr_el2 = 0x8_0000;
        let mut m = TestMem::new();
        map_stage2_l3_page(
            &mut m,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            0x1234_5000,
            AF | (0b11 << 6),
        );
        cases.push(("EL0, TGE: stage 2 only", a, m, 0x4123));
    }
    {
        let (mut a, mut m) = stage1(AF, &|_| {});
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        map_stage1_tables_at_stage2(&mut m, a.vttbr_el2, 0x9_0000, 0);
        map_stage2_l3_page(
            &mut m,
            a.vttbr_el2,
            0x9_0000,
            0x1234_5000,
            0x7_7000,
            AF | (0b11 << 6),
        );
        cases.push(("EL1 guest, stage 1 + stage 2", a, m, 0x4123));
    }
    {
        let (mut a, mut m) = stage1(AF, &|_| {});
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        map_stage1_tables_at_stage2(&mut m, a.vttbr_el2, 0x9_0000, 0);
        // Stage 2 maps the data page read-only.
        map_stage2_l3_page(
            &mut m,
            a.vttbr_el2,
            0x9_0000,
            0x1234_5000,
            0x7_7000,
            AF | (0b01 << 6),
        );
        cases.push(("EL1 guest, stage 2 read-only", a, m, 0x4123));
    }

    for (name, a, mut mem, va) in cases {
        let cfg = MmuConfig::from_arch(&a);
        for access in [MmuAccess::Read, MmuAccess::Write, MmuAccess::Execute] {
            let want = format!("{:?}", translate_cfg(&cfg, va, access, &mut mem, None));
            let mut tlb = Tlb::new();
            // Fill the TLB with a read where the page allows one, then ask.
            let _ = translate_cfg(&cfg, va, MmuAccess::Read, &mut mem, Some(&mut tlb));
            for round in 0..2 {
                let got = format!(
                    "{:?}",
                    translate_cfg(&cfg, va, access, &mut mem, Some(&mut tlb))
                );
                assert_eq!(got, want, "{name}, {access:?}, round {round}");
            }
        }
    }
}

/// An entry filled under one address space must not answer for another
/// that maps the same VA elsewhere: another ASID at EL1, or EL2's own
/// tables. The tag the hit path computes has to be the one the full path
/// filled the entry with.
#[test]
fn a_tlb_hit_never_answers_for_another_address_space() {
    let mut a = make_state_mmu_on();
    let mut mem = TestMem::new();
    map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1111_1000, 1 << 10);
    // A second tree at 0x5_0000.. mapping the same VA to another frame.
    mem.store_u64(0x5_0000, 0x6_0000 | 0x3);
    mem.store_u64(0x6_0000, 0x7_0000 | 0x3);
    mem.store_u64(0x7_0000 + 4 * 8, 0x2222_2000 | (1 << 10) | 0x3);
    let mut tlb = Tlb::new();
    let base = MmuConfig::from_arch(&a);
    let asid1 = MmuConfig {
        ttbr0_el1: base.ttbr0_el1 | (1 << 48),
        ..base
    };
    let asid2 = MmuConfig {
        ttbr0_el1: 0x5_0000 | (2 << 48),
        ..base
    };
    let el2 = MmuConfig {
        current_el: 2,
        sctlr_el2: 1,
        tcr_el2: 25,
        ttbr0_el2: 0x5_0000,
        ..base
    };
    for _ in 0..2 {
        for (cfg, want) in [
            (asid1, 0x1111_1123),
            (asid2, 0x2222_2123),
            (el2, 0x2222_2123),
        ] {
            let pa = translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb));
            assert_eq!(
                pa.unwrap(),
                want,
                "EL{} TTBR0 {:#x}",
                cfg.current_el,
                cfg.ttbr0_el1
            );
        }
    }
}
