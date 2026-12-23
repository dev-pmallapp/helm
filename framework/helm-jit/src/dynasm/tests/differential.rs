use super::*;

#[test]
fn jit_vs_interp_movz_x12_0x1b00() {
    assert_jit_matches_interpreter(
        0xd283600c,
        0x400560,
        &InitState::default(),
        "MOVZ X12, #0x1B00",
    );
}

#[test]
fn jit_vs_interp_adr_x0_plus_0() {
    assert_jit_matches_interpreter(0x10000000, 0x400120, &InitState::default(), "ADR X0, #0");
}

#[test]
fn jit_vs_interp_adrp_x0_page_base() {
    assert_jit_matches_interpreter(0x90000000, 0x400123, &InitState::default(), "ADRP X0, #0");
}

#[test]
fn jit_vs_interp_sub_ext_x0_x1_w2_sxtw() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 0xFFFF_FFFF;
    assert_jit_matches_interpreter(0xCB22C020, 0x400126, &init, "SUB X0, X1, W2, SXTW");
}

#[test]
fn jit_vs_interp_add_x0_x0_0xcf0() {
    let mut init = InitState::default();
    init.x[0] = 0x0040_0000;
    assert_jit_matches_interpreter(0x9133c000, 0x400564, &init, "ADD X0, X0, #0xCF0");
}

#[test]
fn jit_vs_interp_movz_w3_0() {
    let mut init = InitState::default();
    init.x[3] = 0xDEAD_BEEF_CAFE_BABE;
    assert_jit_matches_interpreter(0x52800003, 0x400568, &init, "MOVZ W3, #0");
}

#[test]
fn jit_vs_interp_mov_x29_sp() {
    let init = InitState::default();
    assert_jit_matches_interpreter(0x910003fd, 0x40056c, &init, "MOV X29, SP (ADD X29, SP, #0)");
}

#[test]
fn jit_vs_interp_movn_w0_neg1() {
    assert_jit_matches_interpreter(
        0x12800000,
        0x400570,
        &InitState::default(),
        "MOVN W0, #0 (MOV W0, #-1)",
    );
}

#[test]
fn jit_vs_interp_add_imm_0x91032ac0() {
    let mut init = InitState::default();
    init.x[22] = 0x1000;
    assert_jit_matches_interpreter(
        0x91032ac0,
        0x400574,
        &init,
        "ADD (0x91032AC0) with X22 preset",
    );
}

#[test]
fn jit_vs_interp_cmp_x0_0() {
    let mut init = InitState::default();
    init.x[0] = 42;
    assert_jit_matches_interpreter(
        0xF100001F,
        0x400578,
        &init,
        "CMP X0, #0 (SUBS XZR, X0, #0) with X0=42",
    );
}

#[test]
fn jit_vs_interp_cmp_x0_0_zero_result() {
    let init = InitState::default();
    assert_jit_matches_interpreter(
        0xF100001F,
        0x40057c,
        &init,
        "CMP X0, #0 (SUBS XZR, X0, #0) with X0=0 => Z=1",
    );
}

#[test]
fn jit_vs_interp_ccmp_imm_taken() {
    let mut init = InitState::default();
    init.x[0] = 2;
    init.nzcv = 0;
    assert_jit_matches_interpreter(0x7A42_1800, 0x40057e, &init, "CCMP W0, #2, #0, NE");
}

#[test]
fn jit_vs_interp_ccmp_imm_cond_false_uses_nzcv_literal() {
    let mut init = InitState::default();
    init.x[0] = 5;
    init.nzcv = 0x4000_0000; // Z=1, so NE is false.
    assert_jit_matches_interpreter(0x7A42_180A, 0x400582, &init, "CCMP W0, #2, #0xA, NE");
}

#[test]
fn jit_vs_interp_ccmp_reg_taken() {
    let mut init = InitState::default();
    init.x[0] = 10;
    init.x[2] = 10;
    init.nzcv = 0;
    assert_jit_matches_interpreter(0x7A42_1000, 0x400586, &init, "CCMP W0, W2, #0, NE");
}

#[test]
fn jit_vs_interp_subs_x0_x0_1_underflow() {
    let init = InitState::default();
    assert_jit_matches_interpreter(
        0xF1000400,
        0x400580,
        &init,
        "SUBS X0, X0, #1 with X0=0 => negative wrap",
    );
}

#[test]
fn jit_vs_interp_cmp_w1_5() {
    let mut init = InitState::default();
    init.x[1] = 10;
    assert_jit_matches_interpreter(
        0x7100143F,
        0x400584,
        &init,
        "CMP W1, #5 (32-bit SUBS) with W1=10",
    );
}

#[test]
fn jit_vs_interp_adds_x0_x1_1_max() {
    let mut init = InitState::default();
    init.x[1] = u64::MAX;
    assert_jit_matches_interpreter(
        0xB1000420,
        0x400588,
        &init,
        "ADDS X0, X1, #1 with X1=MAX => carry+zero",
    );
}

#[test]
fn jit_vs_interp_sub_x0_x0_0x10() {
    let mut init = InitState::default();
    init.x[0] = 0x100;
    assert_jit_matches_interpreter(0xD1004000, 0x40058c, &init, "SUB X0, X0, #0x10");
}

#[test]
fn jit_vs_interp_orr_w0_wzr_1() {
    assert_jit_matches_interpreter(
        0x320003E0,
        0x400590,
        &InitState::default(),
        "ORR W0, WZR, #1 (MOV W0, #1)",
    );
}

#[test]
fn jit_vs_interp_and_x0_x0_0xff() {
    let mut init = InitState::default();
    init.x[0] = 0xDEAD_BEEF_CAFE_BABE;
    assert_jit_matches_interpreter(0x92401C00, 0x400594, &init, "AND X0, X0, #0xFF");
}

#[test]
fn jit_vs_interp_movk_x0_0x1234_lsl16() {
    let mut init = InitState::default();
    init.x[0] = 0x0000_0000_0000_5678;
    assert_jit_matches_interpreter(0xF2A24680, 0x400598, &init, "MOVK X0, #0x1234, LSL#16");
}

#[test]
fn jit_vs_interp_add_x0_x1_x2() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 200;
    assert_jit_matches_interpreter(0x8B020020, 0x40059c, &init, "ADD X0, X1, X2");
}

#[test]
fn jit_vs_interp_subs_x0_x1_x2() {
    let mut init = InitState::default();
    init.x[1] = 50;
    init.x[2] = 50;
    assert_jit_matches_interpreter(
        0xEB020020,
        0x4005a0,
        &init,
        "SUBS X0, X1, X2 (equal operands => Z=1)",
    );
}

#[test]
fn jit_vs_interp_add_x0_x1_x2_lsl4() {
    let mut init = InitState::default();
    init.x[1] = 0x100;
    init.x[2] = 0x10;
    assert_jit_matches_interpreter(0x8B021020, 0x4005a4, &init, "ADD X0, X1, X2, LSL #4");
}

#[test]
fn jit_vs_interp_orr_x0_x1_x2_lsl4() {
    let mut init = InitState::default();
    init.x[1] = 0x100;
    init.x[2] = 0x10;
    assert_jit_matches_interpreter(0xAA021020, 0x4005a6, &init, "ORR X0, X1, X2, LSL #4");
}

#[test]
fn jit_vs_interp_ubfm_lsr_x0_x0_4() {
    let mut init = InitState::default();
    init.x[0] = 0xFF00;
    assert_jit_matches_interpreter(0xD344FC00, 0x4005a7, &init, "LSR X0, X0, #4");
}

// Regression coverage for the phase-1 postmortem (issue #669): the
// dynasm backend's W-register (sf=0) bitfield/divide codegen is a
// separate implementation from the stencil baseline tier's
// width-unsafe template reuse (see `needs_sf_reject` in
// `stencil/data/aarch64.rs`), but had no W-form differential coverage
// of its own -- garbage in the upper 32 bits of an operand register
// must never leak into a W-form result.

#[test]
fn jit_vs_interp_ubfm_lsr_w0_w0_4() {
    let mut init = InitState::default();
    init.x[0] = 0xFFFF_FFFF_0000_FF00;
    assert_jit_matches_interpreter(0x5304_7C00, 0x4005a7, &init, "LSR W0, W0, #4");
}

#[test]
fn jit_vs_interp_sbfm_asr_x0_x0_4() {
    let mut init = InitState::default();
    init.x[0] = 0x8000_0000_0000_00F0;
    assert_jit_matches_interpreter(0x9344_FC00, 0x4005a7, &init, "ASR X0, X0, #4");
}

#[test]
fn jit_vs_interp_sbfm_asr_w0_w0_4() {
    let mut init = InitState::default();
    init.x[0] = 0xFFFF_FFFF_8000_00F0;
    assert_jit_matches_interpreter(0x1304_7C00, 0x4005a7, &init, "ASR W0, W0, #4");
}

#[test]
fn jit_vs_interp_sdiv_w_form() {
    let mut init = InitState::default();
    init.x[1] = 0xFFFF_FFFF_0000_0064; // dividend = 100, garbage upper bits
    init.x[2] = 0xFFFF_FFFF_0000_0007; // divisor = 7, garbage upper bits
    assert_jit_matches_interpreter(0x1AC2_0C20, 0x6008, &init, "SDIV W0, W1, W2");
}

#[test]
fn jit_vs_interp_udiv_w_form() {
    let mut init = InitState::default();
    init.x[1] = 0xFFFF_FFFF_0000_00C8; // dividend = 200, garbage upper bits
    init.x[2] = 0xFFFF_FFFF_0000_0003; // divisor = 3, garbage upper bits
    assert_jit_matches_interpreter(0x1AC2_0820, 0x7008, &init, "UDIV W0, W1, W2");
}

#[test]
fn jit_vs_interp_eor_x0_all_ones() {
    let mut init = InitState::default();
    init.x[0] = 0xAAAA_BBBB_CCCC_DDDD;
    assert_jit_matches_interpreter(
        0xD2400000,
        0x4005a8,
        &init,
        "EOR X0, X0, #0xFFFFFFFFFFFFFFFF (bitwise NOT)",
    );
}

#[test]
fn jit_vs_interp_ands_x0_x1_0xff() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_0000_0000;
    assert_jit_matches_interpreter(
        0xF2401C20,
        0x4005ac,
        &init,
        "ANDS X0, X1, #0xFF with X1=0 => Z=1",
    );
}

#[test]
fn jit_vs_interp_ands_x0_x1_0xff_nonzero() {
    let mut init = InitState::default();
    init.x[1] = 0x80000000_0000_00AB;
    assert_jit_matches_interpreter(
        0xF2401C20,
        0x4005b0,
        &init,
        "ANDS X0, X1, #0xFF with X1=0xAB => Z=0",
    );
}

#[test]
fn jit_vs_interp_add_w0_w1_0x10() {
    let mut init = InitState::default();
    init.x[0] = 0xFFFF_FFFF_FFFF_FFFF;
    init.x[1] = 0xFFFF_FFFF_0000_0100;
    assert_jit_matches_interpreter(
        0x11004020,
        0x4005b4,
        &init,
        "ADD W0, W1, #0x10 (32-bit, verify zero-extension)",
    );
}

#[test]
fn jit_vs_interp_movz_x5_abcd_lsl48() {
    assert_jit_matches_interpreter(
        0xD2F579A5,
        0x4005b8,
        &InitState::default(),
        "MOVZ X5, #0xABCD, LSL #48",
    );
}

#[test]
fn jit_vs_interp_movn_x1_0() {
    assert_jit_matches_interpreter(
        0x92800001,
        0x4005bc,
        &InitState::default(),
        "MOVN X1, #0 (MOV X1, #-1)",
    );
}

#[test]
fn jit_vs_interp_subs_signed_overflow() {
    let mut init = InitState::default();
    init.x[0] = 0x8000_0000_0000_0000;
    assert_jit_matches_interpreter(
        0xF1000400,
        0x4005c0,
        &init,
        "SUBS X0, X0, #1 with X0=MIN_SIGNED => V=1",
    );
}

#[test]
fn jit_vs_interp_adds_signed_overflow() {
    let mut init = InitState::default();
    init.x[0] = 0x7FFF_FFFF_FFFF_FFFF;
    assert_jit_matches_interpreter(
        0xB1000400,
        0x4005c4,
        &init,
        "ADDS X0, X0, #1 with X0=MAX_SIGNED => V=1,N=1",
    );
}

#[test]
fn jit_vs_interp_sub_x0_x1_x2_lsr8() {
    let mut init = InitState::default();
    init.x[1] = 0x1000;
    init.x[2] = 0xFF00;
    assert_jit_matches_interpreter(0xCB422020, 0x4005c8, &init, "SUB X0, X1, X2, LSR #8");
}

#[test]
fn jit_vs_interp_subs_sweep() {
    let test_values: &[(u64, &str)] = &[
        (0, "zero"),
        (1, "one"),
        (0xFFFF_FFFF, "u32_max"),
        (0xFFFF_FFFF_FFFF_FFFF, "u64_max"),
        (0x8000_0000_0000_0000, "min_signed_64"),
        (0x7FFF_FFFF_FFFF_FFFF, "max_signed_64"),
        (100, "hundred"),
        (0xDEAD_BEEF, "deadbeef"),
    ];
    for &(val, name) in test_values {
        let mut init = InitState::default();
        init.x[0] = val;
        assert_jit_matches_interpreter(
            0xF1000000,
            0x500000,
            &init,
            &format!("SUBS X0, X0, #0 with X0={name}"),
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════
// Phase 4: Conditional select + SBFM JIT tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_vs_interp_csel_eq_taken() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 200;
    init.nzcv = 0x4000_0000; // Z=1 -> EQ is true
    assert_jit_matches_interpreter(0x9a820020, 0x1000, &init, "CSEL X0,X1,X2,EQ (taken)");
}

#[test]
fn jit_vs_interp_csel_eq_not_taken() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 200;
    init.nzcv = 0x0000_0000; // Z=0 -> EQ is false
    assert_jit_matches_interpreter(0x9a820020, 0x1000, &init, "CSEL X0,X1,X2,EQ (not taken)");
}

#[test]
fn jit_vs_interp_csinc_ne() {
    let mut init = InitState::default();
    init.x[1] = 10;
    init.x[2] = 20;
    init.nzcv = 0x0000_0000; // Z=0 -> NE is true
    assert_jit_matches_interpreter(0x9a821420, 0x1000, &init, "CSINC X0,X1,X2,NE (cond true)");
}

#[test]
fn jit_vs_interp_csinc_ne_false() {
    let mut init = InitState::default();
    init.x[1] = 10;
    init.x[2] = 20;
    init.nzcv = 0x4000_0000; // Z=1 -> NE is false
    assert_jit_matches_interpreter(0x9a821420, 0x1000, &init, "CSINC X0,X1,X2,NE (cond false)");
}

#[test]
fn jit_vs_interp_sxtb() {
    let mut init = InitState::default();
    init.x[1] = 0x80; // -128 as signed byte
    assert_jit_matches_interpreter(0x93401c20, 0x2000, &init, "SXTB X0, X1");
}

#[test]
fn jit_vs_interp_sxtw() {
    let mut init = InitState::default();
    init.x[1] = 0xFFFF_FFFF; // -1 as signed 32-bit
    assert_jit_matches_interpreter(0x93407c20, 0x2000, &init, "SXTW X0, W1");
}

#[test]
fn jit_vs_interp_asr() {
    let mut init = InitState::default();
    init.x[1] = 0x8000_0000_0000_0000; // large negative
    assert_jit_matches_interpreter(0x9343fc20, 0x3000, &init, "ASR X0, X1, #3");
}

// ═══════════════════════════════════════════════════════════════════════
// Phase 1: ANDS/MADD/MUL coverage tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_vs_interp_ands_reg() {
    let mut init = InitState::default();
    init.x[1] = 0xFF00_FF00;
    init.x[2] = 0x00FF_00FF;
    assert_jit_matches_interpreter(0xea020020, 0x1000, &init, "ANDS X0, X1, X2");
}

#[test]
fn jit_vs_interp_madd() {
    let mut init = InitState::default();
    init.x[1] = 7;
    init.x[2] = 8;
    init.x[3] = 100;
    assert_jit_matches_interpreter(0x9b020c20, 0x2000, &init, "MADD X0, X1, X2, X3");
}

#[test]
fn jit_vs_interp_mul() {
    let mut init = InitState::default();
    init.x[1] = 12;
    init.x[2] = 13;
    assert_jit_matches_interpreter(0x9b027c20, 0x3000, &init, "MUL X0, X1, X2");
}

// ═══════════════════════════════════════════════════════════════════════
// Batch: shifts, 1-source, logical-neg, div, extr
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_vs_interp_lsl_reg() {
    let mut init = InitState::default();
    init.x[1] = 0xFF;
    init.x[2] = 4;
    assert_jit_matches_interpreter(0x9ac22020, 0x1000, &init, "LSL X0, X1, X2");
}

#[test]
fn jit_vs_interp_clz() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_00FF_0000;
    assert_jit_matches_interpreter(0xdac01020, 0x2000, &init, "CLZ X0, X1");
}

#[test]
fn jit_vs_interp_rev() {
    let mut init = InitState::default();
    init.x[1] = 0x0102030405060708;
    assert_jit_matches_interpreter(0xdac00c20, 0x3000, &init, "REV X0, X1");
}

#[test]
fn jit_vs_interp_extr() {
    let mut init = InitState::default();
    init.x[1] = 0xAAAA_BBBB_CCCC_DDDD;
    init.x[2] = 0x1111_2222_3333_4444;
    assert_jit_matches_interpreter(0x93c22020, 0x4000, &init, "EXTR X0, X1, X2, #8");
}

#[test]
fn jit_vs_interp_orn() {
    let mut init = InitState::default();
    init.x[1] = 0xFF00_FF00;
    init.x[2] = 0x0F0F_0F0F;
    assert_jit_matches_interpreter(0xaa220020, 0x5000, &init, "ORN X0, X1, X2");
}

#[test]
fn jit_vs_interp_sdiv() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 7;
    assert_jit_matches_interpreter(0x9ac20c20, 0x6000, &init, "SDIV X0, X1, X2");
}

#[test]
fn jit_vs_interp_sdiv_by_zero() {
    let mut init = InitState::default();
    init.x[1] = 42;
    init.x[2] = 0;
    assert_jit_matches_interpreter(0x9ac20c20, 0x6004, &init, "SDIV X0, X1, 0");
}

#[test]
fn jit_vs_interp_udiv() {
    let mut init = InitState::default();
    init.x[1] = 200;
    init.x[2] = 3;
    assert_jit_matches_interpreter(0x9ac20820, 0x7000, &init, "UDIV X0, X1, X2");
}

// ═══════════════════════════════════════════════════════════════════════
// Batch: ADC/SBC, SMULH/UMULH
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_vs_interp_adc_with_carry() {
    let mut init = InitState::default();
    init.x[1] = u64::MAX;
    init.x[2] = 1;
    init.nzcv = 0x2000_0000; // C=1
    assert_jit_matches_interpreter(0x9a020020, 0x1000, &init, "ADC X0,X1,X2 (C=1)");
}

#[test]
fn jit_vs_interp_adc_no_carry() {
    let mut init = InitState::default();
    init.x[1] = 10;
    init.x[2] = 20;
    init.nzcv = 0x0000_0000; // C=0
    assert_jit_matches_interpreter(0x9a020020, 0x1000, &init, "ADC X0,X1,X2 (C=0)");
}

#[test]
fn jit_vs_interp_smulh() {
    let mut init = InitState::default();
    init.x[1] = 0x7FFF_FFFF_FFFF_FFFF;
    init.x[2] = 2;
    assert_jit_matches_interpreter(0x9b427c20, 0x2000, &init, "SMULH X0, X1, X2");
}
