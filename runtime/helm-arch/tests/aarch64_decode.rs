//! AArch64 decoder tests.
//!
//! Each test encodes a known instruction and verifies the decoder produces
//! the correct `Opcode` and operand fields.

use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::insn::Opcode;

fn dec(raw: u32) -> helm_arch::aarch64::insn::Instruction {
    decode(raw, 0x1000).unwrap_or_else(|_| panic!("decode failed for {raw:#010x}"))
}

// ── Data processing immediate ──────────────────────────────────────────────────

#[test]
fn decode_movz() {
    // MOVZ X0, #0x1234
    let i = dec(0xD2824680);
    assert_eq!(i.opcode, Opcode::Movz);
    assert_eq!(i.rd, 0);
}

#[test]
fn decode_movk() {
    // MOVK X0, #0x5678, LSL#16
    let i = dec(0xF2AACF00);
    assert_eq!(i.opcode, Opcode::Movk);
    assert_eq!(i.rd, 0);
}

#[test]
fn decode_add_imm() {
    // ADD X1, X0, #4
    let i = dec(0x91001001);
    assert_eq!(i.opcode, Opcode::AddImm);
    assert_eq!(i.rd, 1);
    assert_eq!(i.rn, 0);
    assert_eq!(i.imm, 4);
}

#[test]
fn decode_sub_imm() {
    // SUB SP, SP, #0x10
    let i = dec(0xD10043FF);
    assert_eq!(i.opcode, Opcode::SubImm);
    assert_eq!(i.rd, 31); // SP
    assert_eq!(i.rn, 31);
    assert_eq!(i.imm, 0x10);
}

#[test]
fn decode_adr() {
    // ADR X0, #0
    let i = dec(0x10000000);
    assert_eq!(i.opcode, Opcode::Adr);
    assert_eq!(i.rd, 0);
}

#[test]
fn decode_adrp() {
    // ADRP X0, #0
    let i = dec(0x90000000);
    assert_eq!(i.opcode, Opcode::Adrp);
    assert_eq!(i.rd, 0);
}

#[test]
fn decode_and_imm() {
    // AND X0, X1, #0xFF
    let i = dec(0x92401C20);
    assert_eq!(i.opcode, Opcode::AndImm);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 1);
}

#[test]
fn decode_sbfm_asr() {
    // ASR X0, X1, #3 → SBFM X0, X1, #3, #63
    let i = dec(0x9343FC20);
    assert_eq!(i.opcode, Opcode::Sbfm);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 1);
}

// ── Branches ───────────────────────────────────────────────────────────────────

#[test]
fn decode_b() {
    // B #0 (branch to self)
    let i = dec(0x14000000);
    assert_eq!(i.opcode, Opcode::B);
    assert_eq!(i.imm, 0);
}

#[test]
fn decode_bl() {
    // BL #4
    let i = dec(0x94000001);
    assert_eq!(i.opcode, Opcode::Bl);
    assert_eq!(i.imm, 4);
}

#[test]
fn decode_b_cond() {
    // B.EQ #8
    let i = dec(0x54000040);
    assert_eq!(i.opcode, Opcode::BCond);
    assert_eq!(i.cond, 0); // EQ
    assert_eq!(i.imm, 8);
}

#[test]
fn decode_cbz() {
    // CBZ X0, #0
    let i = dec(0xB4000000);
    assert_eq!(i.opcode, Opcode::Cbz);
    assert_eq!(i.rd, 0);
}

#[test]
fn decode_ret() {
    // RET (X30)
    let i = dec(0xD65F03C0);
    assert_eq!(i.opcode, Opcode::Ret);
    assert_eq!(i.rn, 30);
}

#[test]
fn decode_svc() {
    // SVC #0
    let i = dec(0xD4000001);
    assert_eq!(i.opcode, Opcode::Svc);
}

#[test]
fn decode_esb() {
    let i = dec(0xD503221F);
    assert_eq!(i.opcode, Opcode::Esb);
}

#[test]
fn decode_sb() {
    let i = dec(0xD50330FF);
    assert_eq!(i.opcode, Opcode::Sb);
}

#[test]
fn decode_xaflag() {
    let i = dec(0xD500403F);
    assert_eq!(i.opcode, Opcode::Xaflag);
}

#[test]
fn decode_axflag() {
    let i = dec(0xD500405F);
    assert_eq!(i.opcode, Opcode::Axflag);
}

// ── Load/Store ─────────────────────────────────────────────────────────────────

#[test]
fn decode_ldr_imm() {
    // LDR X0, [X1, #8]
    let i = dec(0xF9400420);
    assert_eq!(i.opcode, Opcode::Ldr);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 1);
    assert_eq!(i.imm, 8);
}

#[test]
fn decode_str_imm() {
    // STR X0, [SP, #0]
    let i = dec(0xF90003E0);
    assert_eq!(i.opcode, Opcode::Str);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 31);
}

#[test]
fn decode_ldp() {
    // LDP X0, X1, [SP]
    let i = dec(0xA94007E0);
    assert_eq!(i.opcode, Opcode::Ldp);
    assert_eq!(i.rd, 0);
    assert_eq!(i.pair_second, 1);
}

#[test]
fn decode_stp_pre_index() {
    // STP X29, X30, [SP, #-16]!
    let i = dec(0xA9BF7BFD);
    assert_eq!(i.opcode, Opcode::Stp);
    assert!(i.pre_index);
    assert_eq!(i.rd, 29);
    assert_eq!(i.pair_second, 30);
}

#[test]
fn decode_ldr_literal() {
    // LDR X0, label (imm19 = 1 → offset = 4)
    let i = dec(0x18000020);
    assert_eq!(i.opcode, Opcode::LdrLit);
    assert_eq!(i.imm, 4);
}

#[test]
fn decode_ldr_reg_offset() {
    // LDR X3, [X19, X2, LSL #3]
    let i = dec(0xF8627A63);
    assert_eq!(i.opcode, Opcode::Ldr);
    assert_eq!(i.rd, 3);
    assert_eq!(i.rn, 19);
    assert_eq!(i.rm, 2);
}

#[test]
fn decode_prfm() {
    // PRFM PLDL1KEEP, [X0]
    let i = dec(0xF9800000);
    assert_eq!(i.opcode, Opcode::Prfm);
}

#[test]
fn decode_prfm_literal() {
    // PRFM literal
    let i = dec(0xD8000020);
    assert_eq!(i.opcode, Opcode::Prfm);
}

#[test]
fn decode_prfm_reg_offset() {
    // PRFM PSTL1KEEP, [X22, X0]
    let i = dec(0xF8A06AD0);
    assert_eq!(i.opcode, Opcode::Prfm);
}

// ── SIMD / FP load/store ───────────────────────────────────────────────────────

#[test]
fn decode_str_q0() {
    // STR Q0, [X0] (128-bit SIMD store, unsigned offset)
    let i = dec(0x3D800000);
    assert_eq!(i.opcode, Opcode::StrSimd);
}

#[test]
fn decode_ldr_q() {
    // LDR Q0, [X0, #16]
    let i = dec(0x3DC00400);
    assert_eq!(i.opcode, Opcode::LdrSimd);
}

#[test]
fn decode_stp_q() {
    // STP Q0, Q1, [SP]
    let i = dec(0xAD0007E0);
    assert_eq!(i.opcode, Opcode::StpSimd);
}

// ── Data processing register ───────────────────────────────────────────────────

#[test]
fn decode_add_reg() {
    // ADD X0, X1, X2
    let i = dec(0x8B020020);
    assert_eq!(i.opcode, Opcode::AddReg);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 1);
    assert_eq!(i.rm, 2);
}

#[test]
fn decode_madd() {
    // MADD X0, X1, X2, X3 → MUL X0, X1, X2 when Ra=XZR
    let i = dec(0x9B020C20);
    assert_eq!(i.opcode, Opcode::Madd);
    assert_eq!(i.rd, 0);
    assert_eq!(i.rn, 1);
    assert_eq!(i.rm, 2);
}

#[test]
fn decode_udiv() {
    // UDIV X0, X1, X2
    let i = dec(0x9AC20820);
    assert_eq!(i.opcode, Opcode::Udiv);
}

#[test]
fn decode_csel() {
    // CSEL X0, X1, X2, EQ
    let i = dec(0x9A820020);
    assert_eq!(i.opcode, Opcode::Csel);
    assert_eq!(i.cond, 0); // EQ
}

// ── SIMD ───────────────────────────────────────────────────────────────────────

#[test]
fn decode_dup_16b() {
    // DUP V0.16B, W1
    let i = dec(0x4E010C20);
    assert_eq!(i.opcode, Opcode::SimdDup);
}

// ── System ─────────────────────────────────────────────────────────────────────

#[test]
fn decode_nop() {
    let i = dec(0xD503201F);
    assert_eq!(i.opcode, Opcode::Nop);
}

#[test]
fn decode_mrs_tpidr() {
    // MRS X0, TPIDR_EL0
    let i = dec(0xD53BD040);
    assert_eq!(i.opcode, Opcode::Mrs);
    assert_eq!(i.rd, 0);
}

// ── Undefined ──────────────────────────────────────────────────────────────────

#[test]
fn decode_undefined() {
    // An encoding that should not be valid
    assert!(decode(0x00000000, 0).is_err());
}

// ── Unallocated bitfield / EXTR encodings ──────────────────────────────────────
//
// The bitfield and EXTR arms of the data-processing-immediate decoder took
// immr/imms unchecked and ignored N, so encodings the Arm ARM leaves
// unallocated decoded as real instructions (a 32-bit UBFM with immr >= 32 shifted
// by an out-of-range amount). The logical-immediate arm next to them already
// rejected its own unallocated forms. Issue #37.

/// The decoded opcode; `decode` reports an `Undefined` opcode as an error.
fn opcode_of(raw: u32) -> Opcode {
    decode(raw, 0x1000).map_or(Opcode::Undefined, |i| i.opcode)
}

#[test]
fn ubfm_w_with_immr_32_is_undefined() {
    assert_eq!(opcode_of(0x5320_0000), Opcode::Undefined);
}

#[test]
fn ubfm_w_with_imms_32_is_undefined() {
    assert_eq!(opcode_of(0x5300_8000), Opcode::Undefined);
}

#[test]
fn ubfm_w_with_immr_31_still_decodes() {
    assert_eq!(opcode_of(0x531F_0000), Opcode::Ubfm);
}

#[test]
fn bitfield_with_n_not_equal_sf_is_undefined() {
    // 64-bit UBFM X0, X0, #0, #63 with N=0, and 32-bit UBFM with N=1.
    assert_eq!(opcode_of(0xD300_FC00), Opcode::Undefined);
    assert_eq!(opcode_of(0x5340_7C00), Opcode::Undefined);
}

#[test]
fn bitfield_with_n_equal_sf_still_decodes() {
    // 64-bit UBFM with N=1 (LSR X0, X0, #0) and 32-bit UBFM with N=0.
    assert_eq!(opcode_of(0xD340_FC00), Opcode::Ubfm);
    assert_eq!(opcode_of(0x5300_7C00), Opcode::Ubfm);
}

#[test]
fn extr_w_with_imms_32_is_undefined() {
    // EXTR W0, W1, W2, #32
    assert_eq!(opcode_of(0x1382_8020), Opcode::Undefined);
}

#[test]
fn extr_w_with_imms_4_still_decodes() {
    // EXTR W0, W1, W2, #4
    assert_eq!(opcode_of(0x1382_1020), Opcode::Extr);
}

#[test]
fn extr_with_n_not_equal_sf_or_nonzero_op21_or_o0_is_undefined() {
    assert_eq!(opcode_of(0x9380_1020), Opcode::Undefined); // sf=1, N=0
    assert_eq!(opcode_of(0x13C2_1020), Opcode::Undefined); // sf=0, N=1
    assert_eq!(opcode_of(0x3382_1020), Opcode::Undefined); // op21 != 0
    assert_eq!(opcode_of(0x13A2_1020), Opcode::Undefined); // o0 = 1
}

#[test]
fn extr_x_with_n_set_still_decodes() {
    // EXTR X0, X1, X2, #4
    assert_eq!(opcode_of(0x93C2_1020), Opcode::Extr);
}

// ── Data processing (register): unallocated encodings ────────────────────────
//
// The register-form decoder ignored fields the Arm ARM fixes (S, sf, o2/o3,
// imm6<5>, imm3, opcode2, op54, ...) and ran an unallocated encoding as its
// neighbour instead of raising an illegal instruction, so a guest that should
// have taken UNDEF got a silently wrong result. Issue #101.

#[test]
fn logical_shifted_w_with_imm6_bit5_set_is_undefined() {
    // AND W0, W1, W2, LSL #32 (sf=0, imm6<5>=1)
    assert_eq!(opcode_of(0x0A02_8020), Opcode::Undefined);
}

#[test]
fn logical_shifted_w_with_imm6_31_and_x_with_imm6_32_still_decode() {
    assert_eq!(opcode_of(0x0A02_7C20), Opcode::AndReg); // AND W0,W1,W2,LSL #31
    assert_eq!(opcode_of(0x8A02_8020), Opcode::AndReg); // AND X0,X1,X2,LSL #32
}

#[test]
fn addsub_shifted_with_reserved_shift_or_w_imm6_bit5_is_undefined() {
    assert_eq!(opcode_of(0x8BC2_0020), Opcode::Undefined); // ADD X, shift=11
    assert_eq!(opcode_of(0x0B02_8020), Opcode::Undefined); // ADD W, LSL #32
    assert_eq!(opcode_of(0x4B02_8020), Opcode::Undefined); // SUB W, LSL #32
}

#[test]
fn addsub_shifted_with_valid_shift_and_amount_still_decodes() {
    assert_eq!(opcode_of(0x8B82_0020), Opcode::AddReg); // ADD X0,X1,X2,ASR #0
    assert_eq!(opcode_of(0x0B02_7C20), Opcode::AddReg); // ADD W0,W1,W2,LSL #31
    assert_eq!(opcode_of(0x8B02_8020), Opcode::AddReg); // ADD X0,X1,X2,LSL #32
}

#[test]
fn addsub_extended_with_imm3_above_4_or_nonzero_opt_is_undefined() {
    assert_eq!(opcode_of(0x8B22_5420), Opcode::Undefined); // imm3 = 5
    assert_eq!(opcode_of(0x8B62_5020), Opcode::Undefined); // opt = 01
}

#[test]
fn addsub_extended_with_imm3_4_still_decodes() {
    assert_eq!(opcode_of(0x8B22_5020), Opcode::AddExt); // ADD X0,X1,W2,UXTW #4
}

#[test]
fn adc_sbc_with_nonzero_bits_15_10_outside_flagm_is_undefined() {
    assert_eq!(opcode_of(0x9A02_0420), Opcode::Undefined); // ADC, bit 10 set
    assert_eq!(opcode_of(0xDA02_0420), Opcode::Undefined); // SBC, bit 10 set
    assert_eq!(opcode_of(0xBA02_0430), Opcode::Undefined); // RMIF with o2=1
    assert_eq!(opcode_of(0x3A00_0C0D), Opcode::Undefined); // SETF with op=0011
}

#[test]
fn adc_sbc_and_flagm_encodings_still_decode() {
    assert_eq!(opcode_of(0x9A02_0020), Opcode::Adc);
    assert_eq!(opcode_of(0xFA02_0020), Opcode::Sbcs);
    // RMIF X1, #4, #0xF
    let i = dec(0xBA02_042F);
    assert_eq!(i.opcode, Opcode::Rmif);
    assert_eq!((i.rn, i.imm, i.imm2), (1, 4, 0xF));
    assert_eq!(opcode_of(0x3A00_082D), Opcode::Setf8); // SETF8 W1
    assert_eq!(opcode_of(0x3A00_482D), Opcode::Setf16); // SETF16 W1
}

#[test]
fn condsel_with_s_set_or_op2_above_1_is_undefined() {
    assert_eq!(opcode_of(0xBA82_0020), Opcode::Undefined); // S=1
    assert_eq!(opcode_of(0x9A82_0820), Opcode::Undefined); // op2 = 10
    assert_eq!(opcode_of(0x9A82_0C20), Opcode::Undefined); // op2 = 11
}

#[test]
fn condsel_with_s_clear_still_decodes() {
    assert_eq!(opcode_of(0x9A82_0020), Opcode::Csel);
    assert_eq!(opcode_of(0x9A82_0420), Opcode::Csinc);
}

#[test]
fn condcmp_with_s_clear_o2_or_o3_set_is_undefined() {
    assert_eq!(opcode_of(0xDA42_0020), Opcode::Undefined); // S=0
    assert_eq!(opcode_of(0xFA42_0420), Opcode::Undefined); // o2=1
    assert_eq!(opcode_of(0xFA42_0030), Opcode::Undefined); // o3=1
}

#[test]
fn condcmp_with_s_set_and_o2_o3_clear_still_decodes() {
    assert_eq!(opcode_of(0xFA42_0020), Opcode::Ccmp); // register
    assert_eq!(opcode_of(0xFA42_0820), Opcode::Ccmp); // immediate
    assert_eq!(opcode_of(0xBA42_0020), Opcode::Ccmn);
}

#[test]
fn rev_w_with_opcode_3_is_undefined() {
    assert_eq!(opcode_of(0x5AC0_0C20), Opcode::Undefined); // sf=0, opcode=000011
}

#[test]
fn rev_forms_that_are_allocated_still_decode() {
    assert_eq!(opcode_of(0x5AC0_0820), Opcode::Rev); // REV W0,W1
    assert_eq!(opcode_of(0xDAC0_0C20), Opcode::Rev); // REV X0,X1
    assert_eq!(opcode_of(0xDAC0_0820), Opcode::Rev32); // REV32 X0,X1
}

#[test]
fn dp_1src_with_s_set_or_unallocated_opcode2_is_undefined() {
    assert_eq!(opcode_of(0x7AC0_0820), Opcode::Undefined); // S=1
    assert_eq!(opcode_of(0x5AC2_0820), Opcode::Undefined); // opcode2 = 00010
    assert_eq!(opcode_of(0x5AC1_0020), Opcode::Undefined); // PACIA with sf=0
}

#[test]
fn dp_1src_clz_and_pac_still_decode() {
    assert_eq!(opcode_of(0x5AC0_1020), Opcode::Clz);
    assert_eq!(opcode_of(0xDAC1_0020), Opcode::PacReg); // PACIA X0, X1
}

#[test]
fn dp_2src_with_s_set_is_undefined() {
    assert_eq!(opcode_of(0xBAC2_0820), Opcode::Undefined); // UDIV with S=1
}

#[test]
fn dp_2src_crc32_with_wrong_sf_is_undefined() {
    assert_eq!(opcode_of(0x1AC2_4C20), Opcode::Undefined); // CRC32X, sf=0
    assert_eq!(opcode_of(0x1AC2_5C20), Opcode::Undefined); // CRC32CX, sf=0
    assert_eq!(opcode_of(0x9AC2_4820), Opcode::Undefined); // CRC32W, sf=1
    assert_eq!(opcode_of(0x9AC2_4020), Opcode::Undefined); // CRC32B, sf=1
    assert_eq!(opcode_of(0x9AC2_5820), Opcode::Undefined); // CRC32CW, sf=1
}

#[test]
fn dp_2src_crc32_with_right_sf_still_decodes() {
    assert_eq!(opcode_of(0x9AC2_4C20), Opcode::Crc32); // CRC32X
    assert_eq!(opcode_of(0x1AC2_4820), Opcode::Crc32); // CRC32W
    assert_eq!(opcode_of(0x9AC2_5C20), Opcode::Crc32c); // CRC32CX
    assert_eq!(opcode_of(0x1AC2_5820), Opcode::Crc32c); // CRC32CW
    assert_eq!(opcode_of(0x9AC2_0820), Opcode::Udiv);
}

#[test]
fn dp_3src_with_nonzero_op54_is_undefined() {
    assert_eq!(opcode_of(0xBB02_0C20), Opcode::Undefined); // bit 29
    assert_eq!(opcode_of(0xDB02_0C20), Opcode::Undefined); // bit 30
}

#[test]
fn dp_3src_long_forms_with_sf_clear_are_undefined() {
    assert_eq!(opcode_of(0x1B22_0C20), Opcode::Undefined); // SMADDL W
    assert_eq!(opcode_of(0x1BA2_0C20), Opcode::Undefined); // UMADDL W
    assert_eq!(opcode_of(0x1B42_7C20), Opcode::Undefined); // SMULH W
    assert_eq!(opcode_of(0x1BC2_7C20), Opcode::Undefined); // UMULH W
}

#[test]
fn dp_3src_mulh_with_o0_set_is_undefined() {
    assert_eq!(opcode_of(0x9B42_FC20), Opcode::Undefined); // SMULH, o0=1
    assert_eq!(opcode_of(0x9BC2_FC20), Opcode::Undefined); // UMULH, o0=1
}

#[test]
fn dp_3src_unallocated_op31_is_undefined() {
    assert_eq!(opcode_of(0x9B62_0C20), Opcode::Undefined); // op31 = 011
    assert_eq!(opcode_of(0x9B82_0C20), Opcode::Undefined); // op31 = 100
    assert_eq!(opcode_of(0x9BE2_0C20), Opcode::Undefined); // op31 = 111
}

#[test]
fn dp_3src_allocated_forms_still_decode() {
    assert_eq!(opcode_of(0x1B02_0C20), Opcode::Madd); // MADD W
    assert_eq!(opcode_of(0x9B02_8C20), Opcode::Msub);
    assert_eq!(opcode_of(0x9B22_0C20), Opcode::Smaddl);
    assert_eq!(opcode_of(0x9B22_8C20), Opcode::Smsubl);
    assert_eq!(opcode_of(0x9BA2_0C20), Opcode::Umaddl);
    assert_eq!(opcode_of(0x9B42_7C20), Opcode::Smulh);
    assert_eq!(opcode_of(0x9BC2_7C20), Opcode::Umulh);
}

// ── Load/store: unallocated encodings ────────────────────────────────────────
//
// The load/store decoder ignored size/opc combinations, the register-offset
// `option` field and the pair opc field that the Arm ARM leaves unallocated,
// and ran them as a neighbouring LDRSW/LDR/PRFM/LDP instead of raising an
// illegal instruction. Issue #179 (the load/store half of #101).
//
// Not covered, deliberately: exclusive (o2/o1/o0/size combinations), LSE
// atomics (o3=1) and AdvSIMD structure forms. Each needs a table lookup
// that was not re-verified; see the issue.

#[test]
fn ldrsw_with_opc_bit0_set_is_undefined() {
    assert_eq!(opcode_of(0xB9C0_0020), Opcode::Undefined); // unsigned offset
    assert_eq!(opcode_of(0xB8C0_0020), Opcode::Undefined); // unscaled
    assert_eq!(opcode_of(0xB8C0_0420), Opcode::Undefined); // post-index
    assert_eq!(opcode_of(0xB8E2_6820), Opcode::Undefined); // register offset
}

#[test]
fn ldrsw_and_word_ldr_str_still_decode() {
    assert_eq!(opcode_of(0xB980_0020), Opcode::Ldrsw); // opc=10
    assert_eq!(opcode_of(0xB880_0020), Opcode::Ldrsw); // LDURSW
    assert_eq!(opcode_of(0xB9400020), Opcode::Ldr);
    assert_eq!(opcode_of(0xB900_0020), Opcode::Str);
}

#[test]
fn doubleword_ldr_with_opc_11_is_undefined() {
    assert_eq!(opcode_of(0xF9C0_0020), Opcode::Undefined); // unsigned offset
    assert_eq!(opcode_of(0xF8C0_0020), Opcode::Undefined); // unscaled
    assert_eq!(opcode_of(0xF8C0_0C20), Opcode::Undefined); // pre-index
}

#[test]
fn doubleword_ldr_str_still_decode() {
    assert_eq!(opcode_of(0xF940_0020), Opcode::Ldr);
    assert_eq!(opcode_of(0xF900_0020), Opcode::Str);
    assert_eq!(opcode_of(0xF840_0020), Opcode::Ldur);
}

#[test]
fn prfm_pre_post_index_and_unprivileged_forms_are_undefined() {
    assert_eq!(opcode_of(0xF880_0C20), Opcode::Undefined); // pre-index
    assert_eq!(opcode_of(0xF880_0420), Opcode::Undefined); // post-index
    assert_eq!(opcode_of(0xF880_0820), Opcode::Undefined); // unprivileged
}

#[test]
fn prfm_forms_that_exist_still_decode() {
    assert_eq!(opcode_of(0xF980_0020), Opcode::Prfm); // unsigned offset
    assert_eq!(opcode_of(0xF880_0020), Opcode::Prfm); // PRFUM
    assert_eq!(opcode_of(0xF8A2_6820), Opcode::Prfm); // register offset
    assert_eq!(opcode_of(0xD800_0020), Opcode::Prfm); // literal
}

#[test]
fn register_offset_with_option_bit1_clear_is_undefined() {
    for option in [0b000u32, 0b001, 0b100, 0b101] {
        let ldr_x = 0xF862_0820 | (option << 13);
        assert_eq!(
            opcode_of(ldr_x),
            Opcode::Undefined,
            "LDR X option={option:03b}"
        );
        let ldr_d = 0xFC62_0820 | (option << 13);
        assert_eq!(
            opcode_of(ldr_d),
            Opcode::Undefined,
            "LDR D option={option:03b}"
        );
    }
    // PRFM register offset shares the option rule.
    assert_eq!(opcode_of(0xF8A2_0820), Opcode::Undefined);
}

#[test]
fn register_offset_with_option_bit1_set_still_decodes() {
    for option in [0b010u32, 0b011, 0b110, 0b111] {
        assert_eq!(opcode_of(0xF862_0820 | (option << 13)), Opcode::Ldr);
        assert_eq!(opcode_of(0xFC62_0820 | (option << 13)), Opcode::LdrSimd);
    }
}

#[test]
fn simd_literal_with_opc_11_is_undefined() {
    assert_eq!(opcode_of(0xDC00_0020), Opcode::Undefined);
    assert_eq!(opcode_of(0x1C00_0020), Opcode::LdrSimd); // S
    assert_eq!(opcode_of(0x5C00_0020), Opcode::LdrSimd); // D
    assert_eq!(opcode_of(0x9C00_0020), Opcode::LdrSimd); // Q
}

#[test]
fn pair_with_opc_11_is_undefined() {
    assert_eq!(opcode_of(0xE940_0440), Opcode::Undefined); // V=0
    assert_eq!(opcode_of(0xED40_0440), Opcode::Undefined); // V=1
    assert_eq!(opcode_of(0xA940_0440), Opcode::Ldp); // LDP X
    assert_eq!(opcode_of(0x2940_0440), Opcode::Ldp); // LDP W
    assert_eq!(opcode_of(0xAD40_0440), Opcode::LdpSimd); // LDP Q
}

#[test]
fn stpsw_does_not_exist_but_ldpsw_does() {
    assert_eq!(opcode_of(0x6900_0440), Opcode::Undefined); // opc=01, L=0, V=0
    assert_eq!(opcode_of(0x6940_0440), Opcode::Ldp); // LDPSW
    assert!(dec(0x6940_0440).signed_load);
    assert_eq!(opcode_of(0x6D00_0440), Opcode::StpSimd); // STP D (V=1) is real
}

#[test]
fn simd_scalar_with_opc_1x_is_only_allocated_for_the_128_bit_size() {
    assert_eq!(opcode_of(0x7DC0_0020), Opcode::Undefined); // H, opc=11
    assert_eq!(opcode_of(0xBD80_0020), Opcode::Undefined); // S, opc=10
    assert_eq!(opcode_of(0xFDC0_0020), Opcode::Undefined); // D, opc=11
    assert_eq!(opcode_of(0x3DC0_0020), Opcode::LdrSimd); // Q (size=00, opc=11)
    assert_eq!(opcode_of(0x3D80_0020), Opcode::StrSimd); // Q (opc=10)
    assert_eq!(opcode_of(0x7D40_0020), Opcode::LdrSimd); // H
    assert_eq!(opcode_of(0xFD40_0020), Opcode::LdrSimd); // D
}

// ── LSE atomics: LDAPR vs SWP (#288) ───────────────────────────────────────────
//
// #288: `decode_ldst_atomic` matched LDAPR on `o3 == 0`, but the Arm ARM puts
// LDAPR/LDAPRH/LDAPRB at o3 == 1, opc == 100. The `o3 == 1` arm then claimed
// everything as SWP, so a real LDAPR decoded (and executed) as a memory write,
// while LDSMAX with Rs == XZR decoded as LDAPR.

#[test]
fn ldapr_x_does_not_decode_as_swp() {
    // LDAPR X1, [X2]
    let i = dec(0xF8BF_C041);
    assert_eq!(i.opcode, Opcode::Ldapr);
    assert_eq!((i.rd, i.rn), (1, 2));
}

#[test]
fn ldapr_w_does_not_decode_as_swp() {
    // LDAPR W1, [X2]
    let i = dec(0xB8BF_C041);
    assert_eq!(i.opcode, Opcode::Ldapr);
    assert_eq!((i.rd, i.rn), (1, 2));
}

#[test]
fn ldaprb_does_not_decode_as_swp() {
    // LDAPRB W1, [X2]
    let i = dec(0x38BF_C041);
    assert_eq!(i.opcode, Opcode::Ldaprb);
    assert_eq!((i.rd, i.rn), (1, 2));
}

#[test]
fn ldaprh_does_not_decode_as_swp() {
    // LDAPRH W1, [X2]
    let i = dec(0x78BF_C041);
    assert_eq!(i.opcode, Opcode::Ldaprh);
    assert_eq!((i.rd, i.rn), (1, 2));
}

#[test]
fn ldsmax_xzr_is_not_mistaken_for_ldapr() {
    // LDSMAX XZR, X1, [X2]  (o3=0, opc=100, Rs=31, A=0, R=0)
    assert_eq!(dec(0xF83F_4041).opcode, Opcode::LdSmax);
    // LDSMAXA XZR, X1, [X2]
    assert_eq!(dec(0xF8BF_4041).opcode, Opcode::LdSmax);
}

#[test]
fn swp_and_ldadd_still_decode_after_ldapr_fix() {
    // SWP X3, X1, [X2]
    assert_eq!(dec(0xF823_8041).opcode, Opcode::Swp);
    // LDADD X0, X1, [X2]
    assert_eq!(dec(0xF820_0041).opcode, Opcode::Ldadd);
}

#[test]
fn unallocated_o3_set_atomic_is_undefined() {
    // o3=1, opc=001 is unallocated; it must not fall into SWP.
    assert_eq!(opcode_of(0xF821_9041), Opcode::Undefined);
}

// ── RCPC2 unscaled class: unallocated opc values (issue #358) ──────────────────
//
// The decoder ignored `opc` for bits[29:24]=011001, so encodings the Arm ARM
// leaves unallocated decoded as LDAPUR. Issue #358.

fn rcpc2_unscaled(size: u32, opc: u32) -> u32 {
    (size << 30) | (0b011001 << 24) | (opc << 22) | (2 << 5) | 1
}

#[test]
fn rcpc2_unscaled_unallocated_size_opc_combinations_are_undefined() {
    // size=11 opc=10/11 and size=10 opc=11.
    assert_eq!(opcode_of(rcpc2_unscaled(3, 0b10)), Opcode::Undefined);
    assert_eq!(opcode_of(rcpc2_unscaled(3, 0b11)), Opcode::Undefined);
    assert_eq!(opcode_of(rcpc2_unscaled(2, 0b11)), Opcode::Undefined);
    // Neighbours stay allocated.
    assert_eq!(opcode_of(rcpc2_unscaled(3, 0b01)), Opcode::Ldapur);
    assert_eq!(opcode_of(rcpc2_unscaled(3, 0b00)), Opcode::Stlur);
}

// #316: decode_ldst_exclusive sent every o2=1 encoding that was not exactly
// LDAR/STLR (Rs == Rt2 == 31, o0 == 1) to CAS, so LDLAR/STLLR (o0 == 0) became
// CAS and wrote memory. LDLAR/STLLR decode to Ldar/Stlr: acquire/release is
// stronger than LORegion ordering, and the LOR registers are not modelled.
#[test]
fn ldlar_and_stllr_do_not_decode_as_cas() {
    for (raw, want, size) in [
        (0xC8DF_7C41, Opcode::Ldar, 3), // LDLAR X1, [X2]
        (0xC89F_7C41, Opcode::Stlr, 3), // STLLR X1, [X2]
        (0x88DF_7C41, Opcode::Ldar, 2), // LDLAR W1, [X2]
        (0x08DF_7C41, Opcode::Ldar, 0), // LDLARB
        (0x089F_7C41, Opcode::Stlr, 0), // STLLRB
        (0x48DF_7C41, Opcode::Ldar, 1), // LDLARH
        (0x489F_7C41, Opcode::Stlr, 1), // STLLRH
    ] {
        let i = dec(raw);
        assert_ne!(i.opcode, Opcode::Cas, "{raw:#010x} must not be CAS");
        assert_eq!(i.opcode, want, "{raw:#010x}");
        assert_eq!(i.size, size, "{raw:#010x}");
        assert_eq!((i.rd, i.rn), (1, 2), "{raw:#010x}");
    }
}

// Neighbours: the CAS and LDAR/STLR encodings that were right must stay right,
// and the should-be-ones Rs field of LDAR must not push it into CAS.
#[test]
fn cas_and_ldar_still_decode_after_ldlar_fix() {
    assert_eq!(dec(0xC8A3_7C41).opcode, Opcode::Cas); // CAS X3, X1, [X2]
    assert_eq!(dec(0xC8DF_FC41).opcode, Opcode::Ldar); // LDAR X1, [X2]
    assert_eq!(dec(0xC89F_FC41).opcode, Opcode::Stlr); // STLR X1, [X2]
    assert_eq!(
        dec(0xC8C3_FC41).opcode,
        Opcode::Ldar,
        "LDAR with Rs != 31 is not CAS"
    );
    assert_eq!(
        dec(0xC8C0_FC41).opcode,
        Opcode::Ldar,
        "LDAR with Rs = 0 is not CAS"
    );
}

// CAS requires Rt2 == 31; an o2=1,o1=1 encoding with Rt2 != 31 is unallocated.
#[test]
fn cas_with_rt2_not_31_is_undefined() {
    let raw = (0xC8A3_7C41 & !(31 << 10)) | (5 << 10);
    match decode(raw, 0x1000) {
        Ok(i) => assert_eq!(i.opcode, Opcode::Undefined),
        Err(_) => {}
    }
}

// CASP is the o2=0, o1=1, size=0x corner of the load/store-exclusive class.
// The old decoder keyed only on (o1, L, o0), so CASP{,A,L,AL} came out as
// STXP/STLXP/LDXP/LDAXP and the real exclusive-pair semantics ran on a
// compare-and-swap, corrupting any LSE spinlock or lock-free queue (#367).
#[test]
fn casp_does_not_decode_as_a_store_exclusive_pair() {
    // CASP X0, X1, X2, X3, [X4]
    let i = dec(0x4820_7C82);
    assert_eq!(i.opcode, Opcode::Casp);
    assert!(i.sf && !i.acquire && !i.release);
    assert_eq!((i.rm, i.rd, i.rn), (0, 2, 4));
    // CASPAL W0, W1, W2, W3, [X4]
    let i = dec(0x0860_FC82);
    assert_eq!(i.opcode, Opcode::Casp);
    assert!(!i.sf && i.acquire && i.release);
    assert_eq!((i.rm, i.rd, i.rn), (0, 2, 4));
    // CASPA / CASPL pick up only their own ordering bit.
    let i = dec(0x4860_7C82);
    assert!(i.opcode == Opcode::Casp && i.acquire && !i.release);
    let i = dec(0x4820_FC82);
    assert!(i.opcode == Opcode::Casp && !i.acquire && i.release);

    // Neighbours that were right must stay right: size=1x is still the
    // exclusive-pair family.
    assert_eq!(dec(0xC87F_0480).opcode, Opcode::Ldxp); // LDXP X0, X1, [X4]
    assert_eq!(dec(0xC825_0480).opcode, Opcode::Stxp); // STXP W5, X0, X1, [X4]
    assert_eq!(dec(0xC87F_8480).opcode, Opcode::Ldaxp);
    assert_eq!(dec(0xC825_8480).opcode, Opcode::Stlxp);

    // Odd Rs, odd Rt, and Rt2 != 31 are unallocated for CASP.
    assert_eq!(opcode_of(0x4821_7C82), Opcode::Undefined); // Rs = 1
    assert_eq!(opcode_of(0x4820_7C83), Opcode::Undefined); // Rt = 3
    assert_eq!(opcode_of(0x4820_7882), Opcode::Undefined); // Rt2 = 30
}

// #317: the executor had arms for WFE/SEV/SEVL/YIELD but the decoder sent all
// four to the generic SYS path, so their traps (SCR_EL3.TWE, HCR_EL2.TWE) were
// dead code. Neighbours must keep their opcodes so the fix does not over-reach.
#[test]
fn wfe_sev_sevl_and_yield_decode_to_their_opcodes() {
    assert_eq!(dec(0xD503_205F).opcode, Opcode::Wfe);
    assert_eq!(dec(0xD503_209F).opcode, Opcode::Sev);
    assert_eq!(dec(0xD503_20BF).opcode, Opcode::Sevl);
    assert_eq!(dec(0xD503_203F).opcode, Opcode::Yield);
    // Neighbours are unchanged.
    assert_eq!(dec(0xD503_201F).opcode, Opcode::Nop);
    assert_eq!(dec(0xD503_207F).opcode, Opcode::Wfi);
    assert_eq!(dec(0xD503_221F).opcode, Opcode::Esb);
    assert_eq!(dec(0xD503_30FF).opcode, Opcode::Sb);
}
