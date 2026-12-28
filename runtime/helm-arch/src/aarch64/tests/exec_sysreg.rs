//! AArch64 system register and exception tests. Ported from exec_sysreg.rs.
use super::harness::*;
use crate::aarch64::arch_state::IcacheFlush;

const NOP: u32 = 0xD503_201F;
const ERET: u32 = 0xD69F_03E0;

fn encode_mrs(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (1 << 21)
        | (1 << 20)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}
fn encode_msr(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (0 << 21)
        | (1 << 20)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}
fn encode_msr_daifset(imm: u32) -> u32 {
    0xD503_40DF | ((imm & 0xF) << 8)
}
fn encode_msr_daifclr(imm: u32) -> u32 {
    0xD503_40FF | ((imm & 0xF) << 8)
}
fn encode_msr_spsel(imm: u32) -> u32 {
    0xD500_40BF | ((imm & 0xF) << 8)
}
fn encode_sys(rt: u32, op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD508_0000 | (op0 << 19) | (op1 << 16) | (crn << 12) | (crm << 8) | (op2 << 5) | rt
}

#[test]
fn mrs_current_el() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 1, 0, 4, 2, 2)]);
    c.current_el = 1;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 1 << 2);
}
#[test]
fn msr_mrs_vbar_el1() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 0, 12, 0, 0), encode_mrs(2, 1, 0, 12, 0, 0)]);
    c.x[1] = 0xFFFF_0000_1000_0000;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0xFFFF_0000_1000_0000);
    assert_eq!(c.vbar_el1, 0xFFFF_0000_1000_0000);
}
#[test]
fn msr_mrs_sctlr_el1() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 0, 1, 0, 0), encode_mrs(2, 1, 0, 1, 0, 0)]);
    c.x[1] = 0xDEAD_BEEE;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0xDEAD_BEEE);
}
#[test]
fn msr_mrs_ttbr0_el1() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 0, 2, 0, 0), encode_mrs(2, 1, 0, 2, 0, 0)]);
    c.x[1] = 0x4000_0000;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0x4000_0000);
}
#[test]
fn msr_mrs_tcr_el1() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(3, 1, 0, 2, 0, 2), encode_mrs(4, 1, 0, 2, 0, 2)]);
    c.x[3] = 0x0000_0000_B510_1510;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[4], 0x0000_0000_B510_1510);
}

#[test]
fn msr_mrs_vttbr_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 2, 1, 0), encode_mrs(2, 3, 4, 2, 1, 0)]);
    c.current_el = 2;
    c.x[1] = 0x1234_5000;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.vttbr_el2, 0x1234_5000);
    assert_eq!(c.x[2], 0x1234_5000);
}

#[test]
fn msr_mrs_vtcr_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 2, 1, 2), encode_mrs(2, 3, 4, 2, 1, 2)]);
    c.current_el = 2;
    c.x[1] = 0x0000_0000_0020_0040;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.vtcr_el2, 0x0000_0000_0020_0040);
    assert_eq!(c.x[2], 0x0000_0000_0020_0040);
}

#[test]
fn mrs_hpfar_el2() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 6, 0, 4)]);
    c.current_el = 2;
    c.hpfar_el2 = 0x1234_0000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x1234_0000);
}

#[test]
fn msr_mrs_mdcr_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 1, 1, 1), encode_mrs(2, 3, 4, 1, 1, 1)]);
    c.current_el = 2;
    c.x[1] = 0x84E60;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.mdcr_el2, 0x84E60);
    assert_eq!(c.x[2], 0x84E60);
}

#[test]
fn msr_mrs_cptr_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 1, 1, 2), encode_mrs(2, 3, 4, 1, 1, 2)]);
    c.current_el = 2;
    c.x[1] = 0x1033FF;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cptr_el2, 0x1033FF);
    assert_eq!(c.x[2], 0x1033FF);
}

#[test]
fn msr_mrs_hstr_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 1, 1, 3), encode_mrs(2, 3, 4, 1, 1, 3)]);
    c.current_el = 2;
    c.x[1] = 0x9F6F;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.hstr_el2, 0x9F6F);
    assert_eq!(c.x[2], 0x9F6F);
}

// ── GICv3 hypervisor virtual interface (ICH_*) sysreg coverage ───────────

#[test]
fn msr_mrs_ich_hcr_el2() {
    // ICH_HCR_EL2 = s3_4_c12_c11_0
    let (mut c, mut m) = cpu_with_code(&[
        encode_msr(1, 3, 4, 12, 11, 0),
        encode_mrs(2, 3, 4, 12, 11, 0),
    ]);
    c.current_el = 2;
    c.x[1] = 0x0000_0000_0000_00C5;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.ich_hcr_el2, 0x0000_0000_0000_00C5);
    assert_eq!(c.x[2], 0x0000_0000_0000_00C5);
}

#[test]
fn msr_mrs_ich_vmcr_el2() {
    // ICH_VMCR_EL2 = s3_4_c12_c11_7
    let (mut c, mut m) = cpu_with_code(&[
        encode_msr(1, 3, 4, 12, 11, 7),
        encode_mrs(2, 3, 4, 12, 11, 7),
    ]);
    c.current_el = 2;
    c.x[1] = 0x00FF_0000_0000_0203;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.ich_vmcr_el2, 0x00FF_0000_0000_0203);
    assert_eq!(c.x[2], 0x00FF_0000_0000_0203);
}

#[test]
fn mrs_ich_vtr_el2_advertises_16_lrs() {
    // ICH_VTR_EL2 = s3_4_c12_c11_1; expected:
    //   PRIbits=4 (5 priority bits), PREbits=4, IDbits=0 (16-bit), A3V=1, ListRegs=15.
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 12, 11, 1)]);
    c.current_el = 2;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x9020_000F);
}

#[test]
fn msr_mrs_ich_ap0r_ap1r_el2() {
    // ICH_AP0R0_EL2 = s3_4_c12_c8_0; ICH_AP1R0_EL2 = s3_4_c12_c9_0.
    let (mut c, mut m) = cpu_with_code(&[
        encode_msr(1, 3, 4, 12, 8, 0),
        encode_msr(2, 3, 4, 12, 9, 0),
        encode_mrs(3, 3, 4, 12, 8, 0),
        encode_mrs(4, 3, 4, 12, 9, 0),
    ]);
    c.current_el = 2;
    c.x[1] = 0xDEAD_BEEF;
    c.x[2] = 0xCAFE_F00D;
    for _ in 0..4 {
        step(&mut c, &mut m).unwrap();
    }
    assert_eq!(c.ich_ap0r_el2[0], 0xDEAD_BEEF);
    assert_eq!(c.ich_ap1r_el2[0], 0xCAFE_F00D);
    assert_eq!(c.x[3], 0xDEAD_BEEF);
    assert_eq!(c.x[4], 0xCAFE_F00D);
}

#[test]
fn msr_mrs_ich_lr_low_and_high_banks() {
    // ICH_LR0_EL2 = s3_4_c12_c12_0; ICH_LR8_EL2 = s3_4_c12_c13_0.
    let (mut c, mut m) = cpu_with_code(&[
        encode_msr(1, 3, 4, 12, 12, 0),
        encode_msr(2, 3, 4, 12, 13, 0),
        encode_mrs(3, 3, 4, 12, 12, 0),
        encode_mrs(4, 3, 4, 12, 13, 0),
    ]);
    c.current_el = 2;
    c.x[1] = 0x4000_0000_0000_0021;
    c.x[2] = 0x8000_0000_0000_0042;
    for _ in 0..4 {
        step(&mut c, &mut m).unwrap();
    }
    assert_eq!(c.ich_lr_el2[0], 0x4000_0000_0000_0021);
    assert_eq!(c.ich_lr_el2[8], 0x8000_0000_0000_0042);
    assert_eq!(c.x[3], 0x4000_0000_0000_0021);
    assert_eq!(c.x[4], 0x8000_0000_0000_0042);
}

#[test]
fn mrs_ich_elrsr_el2_reflects_empty_list_registers() {
    // Empty (State=0b00) LRs should appear as 1 in ICH_ELRSR_EL2.
    // ICH_ELRSR_EL2 = s3_4_c12_c11_5.
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 12, 11, 5)]);
    c.current_el = 2;
    // Mark LR2 as Pending (State=0b01) and LR5 as Active (State=0b10).
    c.ich_lr_el2[2] = 0x4000_0000_0000_0000;
    c.ich_lr_el2[5] = 0x8000_0000_0000_0000;
    step(&mut c, &mut m).unwrap();
    let mut expected = (1u64 << 16) - 1;
    expected &= !(1u64 << 2);
    expected &= !(1u64 << 5);
    assert_eq!(c.x[0], expected);
}
#[test]
fn msr_mrs_mair_el1() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 0, 10, 2, 0), encode_mrs(2, 1, 0, 10, 2, 0)]);
    c.x[1] = 0xFF44_00BB_0400_FFCC;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0xFF44_00BB_0400_FFCC);
}
#[test]
fn mrs_midr_el1() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 1, 0, 0, 0, 0)]);
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x4810_D050); // non-ARM implementer 0x48, A55 part number
}
#[test]
fn mrs_cntfrq_el0() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 1, 3, 14, 0, 0)]);
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 62_500_000);
}

#[test]
fn msr_mrs_tpidrro_el0() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 3, 13, 0, 3), encode_mrs(2, 3, 3, 13, 0, 3)]);
    c.current_el = 1;
    c.x[1] = 0xCAFE_1000;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.tpidrro_el0, 0xCAFE_1000);
    assert_eq!(c.x[2], 0xCAFE_1000);
}

#[test]
fn msr_mrs_cnthctl_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 14, 1, 0), encode_mrs(2, 3, 4, 14, 1, 0)]);
    c.current_el = 2;
    c.x[1] = 0x123;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cnthctl_el2, 0x123);
    assert_eq!(c.x[2], 0x123);
}

#[test]
fn msr_mrs_cnthp_ctl_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 14, 2, 1), encode_mrs(2, 3, 4, 14, 2, 1)]);
    c.current_el = 2;
    c.x[1] = 0x5;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cnthp_ctl_el2, 0x5);
    assert_eq!(c.x[2], 0x5);
}

#[test]
fn msr_mrs_cnthp_cval_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 14, 2, 2), encode_mrs(2, 3, 4, 14, 2, 2)]);
    c.current_el = 2;
    c.x[1] = 0x4186_04D;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cnthp_cval_el2, 0x4186_04D);
    assert_eq!(c.x[2], 0x4186_04D);
}

#[test]
fn msr_mrs_cntvoff_el2() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 3, 4, 14, 0, 3), encode_mrs(2, 3, 4, 14, 0, 3)]);
    c.current_el = 2;
    c.x[1] = 0x55AA;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cntvoff_el2, 0x55AA);
    assert_eq!(c.x[2], 0x55AA);
}

#[test]
fn msr_cnthp_tval_el2_sets_cval_relative_to_counter() {
    let (mut c, mut m) = cpu_with_code(&[encode_msr(1, 3, 4, 14, 2, 0)]);
    c.current_el = 2;
    c.cntvct_el0 = 1000;
    c.x[1] = 250;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.cnthp_cval_el2, 1250);
}

#[test]
fn mrs_cnthp_tval_el2_reports_remaining_ticks() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 14, 2, 0)]);
    c.current_el = 2;
    c.cntvct_el0 = 1000;
    c.cnthp_cval_el2 = 1250;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 250);
}
#[test]
fn daifset_masks_interrupts() {
    let (mut c, mut m) = cpu_with_code(&[encode_msr_daifset(0xF)]);
    c.daif = 0;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.daif, 0xF);
}
#[test]
fn daifclr_unmasks_interrupts() {
    let (mut c, mut m) = cpu_with_code(&[encode_msr_daifclr(0xF)]);
    c.daif = 0xF;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.daif, 0);
}
#[test]
fn spsel_switches_sp() {
    let (mut c, mut m) = cpu_with_code(&[encode_msr_spsel(1), NOP]);
    c.current_el = 1;
    c.sp = 0x1000;
    c.sp_el1 = 0x2000;
    c.spsel = false;
    step(&mut c, &mut m).unwrap();
    assert!(c.spsel);
    assert_eq!(c.sp_el1, 0x2000);
}
#[test]
fn mrs_dczid_el0_reports_64b_zva() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 1, 3, 0, 0, 7)]);
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x4);
}
/// `IC` used to be a silent no-op, which left the JIT no way to learn that the
/// guest had patched code it had already translated. Issue #26.
#[test]
fn ic_instructions_report_which_code_to_invalidate() {
    for (op1, crm, op2, expected) in [
        (3, 5, 1, IcacheFlush::Va(0x4020_1040)), // IC IVAU, X0
        (0, 5, 0, IcacheFlush::All),             // IC IALLU
        (0, 1, 0, IcacheFlush::All),             // IC IALLUIS
    ] {
        let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, op1, 7, crm, op2)]);
        c.x[0] = 0x4020_1040;
        step(&mut c, &mut m).unwrap();
        assert_eq!(c.icache_flush, Some(expected));
    }
}

/// `icache_flush` is one slot, so a second `IC IVAU` before the engine took
/// the first used to overwrite it and leave the first page's code stale.
/// Issue #26.
#[test]
fn second_ic_ivau_on_another_page_does_not_lose_the_first() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_sys(0, 1, 3, 7, 5, 1), encode_sys(1, 1, 3, 7, 5, 1)]);
    c.x[0] = 0x4020_1040;
    c.x[1] = 0x4030_2000;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.icache_flush, Some(IcacheFlush::All));
}

/// The neighbouring case: two IVAUs on one page lose nothing by keeping the
/// pending address, so the cheaper per-page invalidation is preserved.
/// Issue #26.
#[test]
fn second_ic_ivau_on_the_same_page_keeps_the_page_invalidation() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_sys(0, 1, 3, 7, 5, 1), encode_sys(1, 1, 3, 7, 5, 1)]);
    c.x[0] = 0x4020_1040;
    c.x[1] = 0x4020_1FC0;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    match c.icache_flush {
        Some(IcacheFlush::Va(va)) => assert_eq!(va >> 12, 0x4020_1040 >> 12),
        other => panic!("expected a Va on the same page, got {other:?}"),
    }
}

/// `DC CVAU` precedes `IC IVAU` in every code-patching sequence and must not
/// be mistaken for it. Issue #26.
#[test]
fn dc_cvau_does_not_request_an_icache_flush() {
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 3, 7, 11, 1)]);
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.icache_flush, None);
}

#[test]
fn tlbi_sets_tlb_flush_pending() {
    // TLBI VMALLE1IS, X0 (Rt ignored for all-entry form)
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 0)]);
    assert!(!c.tlb_flush_pending);
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
}

#[test]
fn tlbi_vae1is_sign_extends_high_kernel_va() {
    // TLBI VAE1IS, X0
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 1)]);
    c.x[0] = 0xFFFF_0000_1234_5000u64 >> 12;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_va, Some(0xFFFF_0000_1234_5000));
}

#[test]
fn tlbi_vale1is_records_per_va_flush() {
    // TLBI VALE1IS, X0
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 7, 1)]);
    c.x[0] = 0x12345;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_va, Some(0x12345_000));
}

#[test]
fn tlbi_aside1is_records_asid_flush() {
    // TLBI ASIDE1IS, X0
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 2)]);
    c.tcr_el1 |= 1u64 << 36;
    c.x[0] = 0x1234u64 << 48;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_asid, Some(0x1234));
    assert_eq!(c.tlb_flush_va, None);
}

#[test]
fn tlbi_aside1is_masks_to_8bit_asid_when_tcr_as_clear() {
    // TLBI ASIDE1IS, X0
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 2)]);
    c.tcr_el1 &= !(1u64 << 36);
    c.x[0] = 0x1234u64 << 48;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.tlb_flush_asid, Some(0x34));
}

#[test]
fn tlbi_vmalle1is_under_stage2_records_vmid_flush() {
    // TLBI VMALLE1IS encoding (op1=0, CRn=8, CRm=3, op2=0). When stage-2 is
    // active (HCR_EL2.VM=1) the architectural intent is to invalidate only
    // the current VMID's stage-1+stage-2 entries, so the executor records a
    // VMID-scoped flush rather than a global one.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 0)]);
    c.hcr_el2 |= 1; // VM=1
    c.vttbr_el2 = 0x00aa_0000_0000_0000;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_vmid, Some(0x00aa));
    assert_eq!(c.tlb_flush_va, None);
    assert_eq!(c.tlb_flush_asid, None);
}

#[test]
fn tlbi_vmalls12e1is_records_vmid_flush() {
    // TLBI VMALLS12E1IS encoding (op1=4, CRn=8, CRm=3, op2=6). EL2 issues
    // this when retiring a guest VM context, so we always honour the VMID.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 4, 8, 3, 6)]);
    c.hcr_el2 |= 1;
    c.vttbr_el2 = 0xbeef_0000_0000_0000;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_vmid, Some(0xbeef));
}

#[test]
fn tlbi_vmalle1_without_stage2_falls_back_to_full_flush() {
    // Same TLBI VMALLE1IS encoding, but HCR_EL2.VM=0: the executor must
    // remain conservative and request a full flush instead of a no-op
    // VMID flush against a meaningless VTTBR_EL2.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 8, 3, 0)]);
    c.hcr_el2 = 0;
    c.vttbr_el2 = 0x1234_0000_0000_0000;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_vmid, None);
    assert_eq!(c.tlb_flush_va, None);
    assert_eq!(c.tlb_flush_asid, None);
}

#[test]
fn tlbi_ipas2e1is_records_per_ipa_flush() {
    // TLBI IPAS2E1IS, X0 (op1=4, CRn=8, CRm=0, op2=1).
    // X0 carries the IPA shifted right by 12, so a value of 0xabcd_e
    // means IPA[51:12] = 0xabcd_e, i.e. the page-aligned IPA is
    // 0xabcde_000.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 4, 8, 0, 1)]);
    c.hcr_el2 |= 1;
    c.vttbr_el2 = 0x0042_0000_0000_0000;
    c.x[0] = 0xabcd_e;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_ipa, Some((0x0042, 0xabcde_000)));
    // VA-targeted, ASID-targeted, and VMID-targeted slots stay clear so
    // the engine routes to flush_ipa, not the broader fallbacks.
    assert_eq!(c.tlb_flush_va, None);
    assert_eq!(c.tlb_flush_asid, None);
    assert_eq!(c.tlb_flush_vmid, None);
}

#[test]
fn tlbi_ipas2le1_records_per_ipa_flush() {
    // TLBI IPAS2LE1, X0 (op1=4, CRn=8, CRm=4, op2=5). Same architectural
    // contract as IPAS2E1{IS}: per-IPA flush scoped to the current VMID.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 4, 8, 4, 5)]);
    c.hcr_el2 |= 1;
    c.vttbr_el2 = 0x0007_0000_0000_0000;
    c.x[0] = 0x1_2345;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_ipa, Some((0x0007, 0x1_2345_000)));
}

#[test]
fn tlbi_ipas2e1_without_stage2_falls_back_to_full_flush() {
    // Without HCR_EL2.VM=1 the IPA-targeted flush has no meaningful VMID
    // to scope it to, so we leave tlb_flush_ipa unset and fall through to
    // a conservative full flush — same conservatism as VMALLE1.
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 4, 8, 0, 1)]);
    c.hcr_el2 = 0;
    c.x[0] = 0x1;
    step(&mut c, &mut m).unwrap();
    assert!(c.tlb_flush_pending);
    assert_eq!(c.tlb_flush_ipa, None);
    assert_eq!(c.tlb_flush_vmid, None);
}

#[test]
fn at_s1e1r_mm_off_sets_par_el1_identity() {
    // AT S1E1R, X0
    let (mut c, mut m) = cpu_with_code(&[encode_sys(0, 1, 0, 7, 8, 0)]);
    c.sctlr_el1 &= !1;
    c.x[0] = 0x4000_1234;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.par_el1, 0x4000_1000);
}
#[test]
#[ignore = "SVC at EL0 returns EnvironmentCall, not exception entry in this SE-mode executor"]
fn exception_entry_saves_state() {}
#[test]
fn eret_restores_state() {
    let mut mem = TestMem::new();
    let eret_addr = 0x40_0000u64;
    mem.map_zeroed(eret_addr, 0x1000);
    mem.load_u32(eret_addr, ERET);
    mem.map_zeroed(0x7FFF_0000, 0x10000);

    let mut c = crate::aarch64::Aarch64ArchState::new();
    c.pc = eret_addr;
    c.current_el = 1;
    c.spsel = true;
    c.daif = 0xF;
    c.elr_el1 = 0x50_0000;
    c.spsr_el1 = (1 << 30) | 0; // Z=1, EL0, SP_EL0

    step(&mut c, &mut mem).unwrap();

    assert_eq!(c.pc, 0x50_0000);
    assert_eq!(c.current_el, 0);
    assert!(!c.spsel);
    assert_eq!(c.nzcv, 1 << 30);
    assert_eq!(c.daif, 0);
}

/// MSR/MRS for SP_EL1 must use op1=4 (not op1=6, which is SP_EL2).
///
/// Regression test: prior to this fix, both encodings aliased to
/// `sp_el2`, so an EL2 hypervisor (e.g. L4Re/Fiasco at EL2) seeding the
/// guest's SP_EL1 would silently zero its own SP_EL2 and crash on the
/// next stack access.
#[test]
fn msr_mrs_sp_el1_op1_is_4() {
    // MSR SP_EL1, X1 ; MRS X2, SP_EL1
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 4, 4, 1, 0), encode_mrs(2, 1, 4, 4, 1, 0)]);
    c.current_el = 2;
    c.spsel = true;
    c.x[1] = 0xDEAD_BEEF_1000_0000;
    c.sp_el2 = 0xCAFE_0000_1000_0000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(
        c.sp_el1, 0xDEAD_BEEF_1000_0000,
        "MSR SP_EL1 must hit sp_el1"
    );
    assert_eq!(
        c.sp_el2, 0xCAFE_0000_1000_0000,
        "MSR SP_EL1 must not touch sp_el2"
    );
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0xDEAD_BEEF_1000_0000, "MRS SP_EL1 must read sp_el1");
}

/// MSR/MRS for SP_EL2 uses op1=6 (only accessible from EL3).
#[test]
fn msr_mrs_sp_el2_op1_is_6() {
    let (mut c, mut m) =
        cpu_with_code(&[encode_msr(1, 1, 6, 4, 1, 0), encode_mrs(2, 1, 6, 4, 1, 0)]);
    c.current_el = 3;
    c.spsel = true;
    c.x[1] = 0xAAAA_BBBB_2000_0000;
    c.sp_el1 = 0x1111_2222_3333_4444;
    step(&mut c, &mut m).unwrap();
    assert_eq!(
        c.sp_el2, 0xAAAA_BBBB_2000_0000,
        "MSR SP_EL2 must hit sp_el2"
    );
    assert_eq!(
        c.sp_el1, 0x1111_2222_3333_4444,
        "MSR SP_EL2 must not touch sp_el1"
    );
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[2], 0xAAAA_BBBB_2000_0000, "MRS SP_EL2 must read sp_el2");
}

#[test]
fn mrs_ich_misr_el2_reflects_live_lr_state() {
    // Reading ICH_MISR_EL2 (s3_4_c12_c11_2) must return the live derivation
    // from ICH_HCR_EL2 / ICH_LR_EL2[*] / ICH_VMCR_EL2, not the prior
    // hardcoded zero. Build a state where:
    //   * an LR has retired and is asking for an EOI maintenance,
    //   * NPIE is set and no LRs are pending,
    // so MISR.EOI (bit 0) and MISR.NP (bit 3) should both read back.
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 12, 11, 2)]);
    c.current_el = 2;
    c.ich_hcr_el2 = (1 << 3) /* NPIE */;
    // LR0: State=Invalid, HW=0, EOI=1.
    c.ich_lr_el2[0] = (1u64 << 41);
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0] & 0xF, 0b1001);
}

#[test]
fn mrs_ich_eisr_el2_reflects_live_lr_state() {
    // Reading ICH_EISR_EL2 (s3_4_c12_c11_3) must surface the per-LR EOI
    // maintenance request bits — not the prior hardcoded zero.
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 3, 4, 12, 11, 3)]);
    c.current_el = 2;
    // LR2 + LR5 ask for EOI maintenance; LR3 is HW-tracked so it shouldn't
    // contribute even with EOI=1.
    c.ich_lr_el2[2] = 1u64 << 41;
    c.ich_lr_el2[3] = (1u64 << 61) | (1u64 << 41);
    c.ich_lr_el2[5] = 1u64 << 41;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], (1 << 2) | (1 << 5));
}

// #70: VPIDR_EL2 and VMPIDR_EL2 writes were dropped, so a guest at EL1 read the
// physical IDs instead of the ones its hypervisor gave it.
#[test]
fn el1_reads_the_virtual_ids_that_el2_wrote() {
    let (mut c, mut m) = cpu_with_code(&[
        0xd51c_0002, // MSR VPIDR_EL2, X2
        0xd51c_00a3, // MSR VMPIDR_EL2, X3
        0xd538_0000, // MRS X0, MIDR_EL1
        0xd538_00a1, // MRS X1, MPIDR_EL1
    ]);
    c.current_el = 2;
    c.x[2] = 0x411f_d070;
    c.x[3] = 0x8000_0003;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    c.current_el = 1;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0x411f_d070);
    assert_eq!(c.x[1], 0x8000_0003);
}

// Neighbouring cases: EL2 itself reads the physical IDs even after it wrote
// the virtual ones, and EL1 before any EL2 write reads them too.
#[test]
fn physical_ids_are_read_at_el2_and_at_el1_without_a_hypervisor() {
    for (el, virt) in [(2, Some((0x411f_d070, 0x8000_0003))), (1, None)] {
        let (mut c, mut m) = cpu_with_code(&[
            0xd538_0000, // MRS X0, MIDR_EL1
            0xd538_00a1, // MRS X1, MPIDR_EL1
        ]);
        c.current_el = el;
        c.vpidr_el2 = virt.map(|v| v.0);
        c.vmpidr_el2 = virt.map(|v| v.1);
        step(&mut c, &mut m).unwrap();
        step(&mut c, &mut m).unwrap();
        assert_eq!(c.x[0], c.midr_el1, "MIDR_EL1 at EL{el}");
        assert_eq!(c.x[1], c.mpidr_el1, "MPIDR_EL1 at EL{el}");
    }
}

/// Run `f` with this thread's diagnostics routed to a private file, and
/// return the `aarch64-sysreg` stub lines it emitted.
///
/// Only the thread-local monitor is set, never the process-wide one, so
/// tests running in parallel neither see nor disturb this capture.
fn sysreg_stubs_during(tag: &str, f: impl FnOnce()) -> Vec<String> {
    let path = std::env::temp_dir().join(format!(
        "helm-arch-sysreg-stubs-{tag}-{}.log",
        std::process::id()
    ));
    std::fs::remove_file(&path).ok();
    let (sink, monitor) = helm_diag::DiagSink::open(&format!("file:{}", path.display())).unwrap();
    helm_diag::DIAG_MONITOR.with(|cell| *cell.borrow_mut() = Some(monitor));
    f();
    // Drop the last sender so the drain thread exits, then join it.
    helm_diag::DIAG_MONITOR.with(|cell| *cell.borrow_mut() = None);
    drop(sink);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::remove_file(&path).ok();
    text.lines()
        .filter(|l| l.contains("aarch64-sysreg"))
        .map(str::to_owned)
        .collect()
}

// AFSR0/AFSR1 had no arm in read_sysreg/write_sysreg, so every access fell
// through to the unknown-register catch-all and logged a STUB; a guest that
// saves and restores EL1 context does that on every switch, and the noise hid
// the stubs that matter. The AFSRs are IMPLEMENTATION DEFINED, and RAZ/WI is
// a valid choice (Cortex-A57 makes them RES0), so they are modelled that way.
// Issue #93.
#[test]
fn afsr_accesses_read_as_zero_ignore_writes_and_log_no_stub() {
    // (op1, EL to run at): AFSRn_EL1, AFSRn_EL2, AFSRn_EL3.
    for (op1, el) in [(0, 1), (4, 2), (6, 3)] {
        let stubs = sysreg_stubs_during(&format!("afsr-op1-{op1}"), || {
            let (mut c, mut m) = cpu_with_code(&[
                encode_msr(1, 1, op1, 5, 1, 0), // MSR AFSR0_ELx, X1
                encode_msr(1, 1, op1, 5, 1, 1), // MSR AFSR1_ELx, X1
                encode_mrs(2, 1, op1, 5, 1, 0), // MRS X2, AFSR0_ELx
                encode_mrs(3, 1, op1, 5, 1, 1), // MRS X3, AFSR1_ELx
            ]);
            c.current_el = el;
            c.x[1] = 0xDEAD_BEEF;
            c.x[2] = 0x1111;
            c.x[3] = 0x2222;
            for _ in 0..4 {
                step(&mut c, &mut m).unwrap();
            }
            assert_eq!(c.current_el, el, "AFSR access at EL{el} must not trap");
            assert_eq!(c.x[2], 0, "AFSR0 (op1={op1}) reads as zero");
            assert_eq!(c.x[3], 0, "AFSR1 (op1={op1}) reads as zero");
        });
        assert!(
            stubs.is_empty(),
            "AFSR access (op1={op1}) logged: {stubs:?}"
        );
    }
}

// Neighbouring case: a register Helm really does not model still logs its
// stub, so the test above cannot pass merely because capture stopped working.
#[test]
fn unknown_sysreg_access_still_logs_a_stub() {
    let stubs = sysreg_stubs_during("unknown", || {
        let (mut c, mut m) = cpu_with_code(&[encode_mrs(0, 1, 0, 15, 15, 7)]);
        c.current_el = 1;
        step(&mut c, &mut m).unwrap();
    });
    assert_eq!(stubs.len(), 1, "got: {stubs:?}");
    assert!(stubs[0].contains("s3_0_c15_c15_7"), "got: {stubs:?}");
}

// A privilege UNDEF raised from inside `read_sysreg`/`write_sysreg` set PC to
// the vector, but `exec_sysreg` never learned an exception had been taken: it
// returned `Ok(false)` ("PC not written") so the step loop added 4 and the
// guest entered its handler at vector + 4, and MRS also zeroed Xt after the
// fact. The other traps in those arms (TVM, missing feature) return `Ok(true)`.
// Issue #117.
const UNDEF_VBAR: u64 = 0x4000_0000;
const SYNC_SAME_EL_SPX: u64 = 0x200;
const ESR_IL: u32 = 1 << 25;

#[test]
fn mrs_of_a_higher_el_register_enters_the_handler_at_the_vector_and_leaves_xt_alone() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(1, 1, 4, 4, 0, 1)]); // MRS X1, ELR_EL2
    c.current_el = 1;
    c.spsel = true;
    c.vbar_el1 = UNDEF_VBAR;
    c.x[1] = 0x5E47_1E1;
    step(&mut c, &mut m).unwrap();
    assert_eq!(
        c.pc,
        UNDEF_VBAR + SYNC_SAME_EL_SPX,
        "handler entered at vector + 4?"
    );
    assert_eq!(
        c.x[1], 0x5E47_1E1,
        "Xt must not be written by a refused MRS"
    );
    assert_eq!(c.esr_el1 >> 26, 0, "EC must be 0 (unknown reason)");
    assert_ne!(c.esr_el1 & ESR_IL, 0, "IL must be set");
}

#[test]
fn msr_to_a_higher_el_register_enters_the_handler_at_the_vector() {
    let (mut c, mut m) = cpu_with_code(&[encode_msr(2, 1, 4, 4, 0, 0)]); // MSR SPSR_EL2, X2
    c.current_el = 1;
    c.spsel = true;
    c.vbar_el1 = UNDEF_VBAR;
    c.x[2] = 0xFFFF;
    step(&mut c, &mut m).unwrap();
    assert_eq!(
        c.pc,
        UNDEF_VBAR + SYNC_SAME_EL_SPX,
        "handler entered at vector + 4?"
    );
    assert_eq!(c.esr_el1 >> 26, 0, "EC must be 0 (unknown reason)");
    assert_ne!(c.esr_el1 & ESR_IL, 0, "IL must be set");
}

#[test]
fn el2_mrs_of_an_el3_register_enters_the_el2_handler_at_the_vector() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(1, 1, 6, 1, 1, 0)]); // MRS X1, SCR_EL3
    c.current_el = 2;
    c.spsel = true;
    c.vbar_el2 = UNDEF_VBAR;
    c.x[1] = 0x5E47_1E1;
    step(&mut c, &mut m).unwrap();
    assert_eq!(
        c.pc,
        UNDEF_VBAR + SYNC_SAME_EL_SPX,
        "handler entered at vector + 4?"
    );
    assert_eq!(
        c.x[1], 0x5E47_1E1,
        "Xt must not be written by a refused MRS"
    );
    assert_eq!(c.esr_el2 >> 26, 0, "EC must be 0 (unknown reason)");
}

// Neighbouring case: an access that IS permitted must still read the register
// and advance PC by 4, so the fix cannot over-correct. Issue #117.
#[test]
fn el2_mrs_of_an_el2_register_still_reads_and_advances_pc() {
    let (mut c, mut m) = cpu_with_code(&[encode_mrs(1, 1, 4, 4, 0, 1)]); // MRS X1, ELR_EL2
    c.current_el = 2;
    c.vbar_el2 = UNDEF_VBAR;
    c.elr_el2 = 0xABCD_0000;
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[1], 0xABCD_0000);
    assert_eq!(c.pc, CODE_BASE + 4);
}

// ── FEAT_SSBS (#361) ───────────────────────────────────────────────────────────
//
// PSTATE.SSBS was not modelled: MSR SSBS,#imm fell into the "unknown PSTATE
// field" arm, the SSBS register read 0, and SPSR had no bit 12 to save or
// restore. Entry to ELx must also load SSBS from the target SCTLR_ELx.DSSBS
// (bit 44), which only exists once SSBS is a real PSTATE bit (#361).

const SSBS_BIT: u64 = 1 << 12;
const DSSBS: u64 = 1 << 44;
const MSR_SSBS_IMM0: u32 = 0xD503_403F;
const MSR_SSBS_IMM1: u32 = 0xD503_413F;
const MRS_SSBS_X0: u32 = 0xD53B_42C0;
const MSR_SSBS_X1: u32 = 0xD51B_42C1;

#[test]
fn msr_ssbs_immediate_sets_pstate_ssbs_and_mrs_reads_it_back() {
    let (mut c, mut m) = cpu_with_code(&[MSR_SSBS_IMM1, MRS_SSBS_X0, MSR_SSBS_IMM0, MRS_SSBS_X0]);
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], SSBS_BIT, "MSR SSBS,#1 then MRS must give 1<<12");
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0, "MSR SSBS,#0 then MRS must give 0");
}

#[test]
fn msr_ssbs_register_takes_only_bit_12_of_xt() {
    let prog = [MSR_SSBS_X1, MRS_SSBS_X0];
    let (mut c, mut m) = cpu_with_code(&prog);
    c.x[1] = SSBS_BIT;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], SSBS_BIT);

    let (mut c, mut m) = cpu_with_code(&prog);
    c.x[1] = !SSBS_BIT;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0, "bits other than 12 must not set SSBS");

    let (mut c, mut m) = cpu_with_code(&prog);
    c.x[1] = u64::MAX;
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], SSBS_BIT, "MRS must return only bit 12");
}

/// SVC from EL0 into EL1 with the given PSTATE.SSBS and SCTLR_EL1.DSSBS.
fn svc_el0_to_el1(ssbs: bool, dssbs: bool) -> crate::aarch64::arch_state::Aarch64ArchState {
    use crate::aarch64::exception::exception_entry;
    let (mut c, _m) = cpu_with_code(&[NOP]);
    c.current_el = 0;
    c.vbar_el1 = 0x10_0000;
    c.ssbs = ssbs;
    c.sctlr_el1 = if dssbs { DSSBS } else { 0 };
    exception_entry(&mut c, 1, 0x15 << 26, 0);
    c
}

#[test]
fn exception_entry_saves_ssbs_and_clears_it_when_dssbs_is_clear() {
    let c = svc_el0_to_el1(true, false);
    assert_eq!((c.spsr_el1 >> 12) & 1, 1, "SPSR_EL1<12> records old SSBS");
    assert!(!c.ssbs, "SSBS = SCTLR_EL1.DSSBS = 0 in the handler");
}

#[test]
fn exception_entry_loads_ssbs_from_dssbs_when_dssbs_is_set() {
    let c = svc_el0_to_el1(false, true);
    assert_eq!((c.spsr_el1 >> 12) & 1, 0, "SPSR_EL1<12> records old SSBS");
    assert!(c.ssbs, "SSBS = SCTLR_EL1.DSSBS = 1 in the handler");
}

#[test]
fn eret_restores_ssbs_from_spsr() {
    use crate::aarch64::exception::exception_return;
    for ssbs in [false, true] {
        let mut c = svc_el0_to_el1(ssbs, !ssbs);
        c.ssbs = !ssbs; // handler state differs from the saved one
        exception_return(&mut c);
        assert_eq!(c.current_el, 0);
        assert_eq!(c.ssbs, ssbs, "ERET must restore PSTATE.SSBS from SPSR<12>");
    }
}

#[test]
fn exception_entry_to_el2_uses_sctlr_el2_dssbs_only() {
    use crate::aarch64::exception::exception_entry;
    for (el2_dssbs, el1_dssbs) in [(true, false), (false, true)] {
        let (mut c, _m) = cpu_with_code(&[NOP]);
        c.current_el = 1;
        c.vbar_el2 = 0x20_0000;
        c.ssbs = !el2_dssbs;
        c.sctlr_el2 = if el2_dssbs { DSSBS } else { 0 };
        c.sctlr_el1 = if el1_dssbs { DSSBS } else { 0 };
        exception_entry(&mut c, 2, 0x16 << 26, 0);
        assert_eq!(c.current_el, 2);
        assert_eq!(
            (c.spsr_el2 >> 12) & 1,
            u32::from(!el2_dssbs),
            "SPSR_EL2<12> records old SSBS"
        );
        assert_eq!(c.ssbs, el2_dssbs, "SSBS must follow SCTLR_EL2.DSSBS only");
    }
}

#[test]
fn arch_state_exposes_ssbs_in_checkpoint_attrs() {
    use helm_core::{ArchState, AttrRegistry, AttrValue};
    let mut c = crate::aarch64::arch_state::Aarch64ArchState::new();
    c.ssbs = true;
    let mut r = AttrRegistry::default();
    c.register_attrs(&mut r);
    assert_eq!(r.get("ssbs"), Some(&AttrValue::U64(1)));
}

// Reset must clear SSBS (neighbour: it is not left from a previous run).
#[test]
fn reset_clears_ssbs() {
    use helm_core::ArchState;
    let mut c = crate::aarch64::arch_state::Aarch64ArchState::new();
    c.ssbs = true;
    c.reset(0);
    assert!(!c.ssbs);
}

// Named acceptance test for #361: write, read back, and SPSR save.
#[test]
fn ssbs_write_reads_back_and_is_saved_in_spsr() {
    let (mut c, mut m) = cpu_with_code(&[MSR_SSBS_IMM1, MRS_SSBS_X0]);
    step(&mut c, &mut m).unwrap();
    step(&mut c, &mut m).unwrap();
    assert_eq!(c.x[0], SSBS_BIT);
    use crate::aarch64::exception::exception_entry;
    c.vbar_el1 = 0x10_0000;
    exception_entry(&mut c, 1, 0x15 << 26, 0);
    assert_eq!((c.spsr_el1 >> 12) & 1, 1);
}
