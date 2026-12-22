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
