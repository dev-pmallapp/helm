//! AdvSIMD / FP forms that Alpine userspace uses and the interpreter used to
//! refuse with IllegalInstruction (issue #49).
//!
//! Every expected value below is worked out from the Arm ARM pseudocode (not
//! from the implementation) in the comment beside it. Encodings were produced
//! with `llvm-mc -triple=aarch64 -mattr=+neon`; the ones that come straight
//! from Alpine binaries are listed in the #49 refusal scan.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
use helm_core::{AccessType, MemFault, MemInterface};

struct Mem;

impl MemInterface for Mem {
    fn read(&mut self, _a: u64, _s: usize, _t: AccessType) -> Result<u64, MemFault> {
        Ok(0)
    }
    fn write(&mut self, _a: u64, _s: usize, _v: u64, _t: AccessType) -> Result<(), MemFault> {
        Ok(())
    }
}

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

/// Build a vector from lanes of `eb` bits, lane 0 first.
fn pack(eb: u32, lanes: &[u128]) -> u128 {
    lanes
        .iter()
        .enumerate()
        .fold(0, |acc, (i, l)| acc | (l << (i as u32 * eb)))
}

fn state() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a
}

// ── Three different: widening multiply / add / subtract ─────────────────────

const V13: u128 = 0x11111111_22222222_80000000_FFFFFFFF; // s0..s3
const V6: u128 = 0x00000005_00000007_00000003_FFFFFFFF;

fn long_acc_state() -> Aarch64ArchState {
    let mut a = state();
    a.v[13] = V13;
    a.v[6] = V6;
    a.v[21] = (u64::MAX as u128) << 64 | 5; // d0 = 5, d1 = -1
    a
}

// Issue #49: the "three different" group (bit21=1, bits[11:10]=00) was a blanket
// SimdOther, so every widening multiply-accumulate raised IllegalInstruction.
// libzstd and libcrypto use UMLAL on 2S -> 2D.
#[test]
fn umlal_2d_accumulates_widened_products_instead_of_being_refused() {
    // UMLAL V21.2D, V13.2S, V6.2S: d[i] += zext(n.s[i]) * zext(m.s[i]).
    let mut a = long_acc_state();
    run(&mut a, 0x2ea681b5);
    // d0 = 5 + 0xFFFFFFFF*0xFFFFFFFF = 5 + 0xFFFFFFFE_00000001 = 0xFFFFFFFE_00000006
    // d1 = -1 + 0x80000000*3 = 0x1_80000000 - 1 = 0x1_7FFFFFFF
    assert_eq!(a.v[21], 0x1_7FFFFFFF_FFFFFFFE_00000006);
    // SMLAL: same bits with U=0, operands sign-extended.
    // d0 = 5 + (-1)(-1) = 6; d1 = -1 + (-2^31)(3) = -0x1_80000001 = 0xFFFFFFFE_7FFFFFFF
    let mut a = long_acc_state();
    run(&mut a, 0x0ea681b5);
    assert_eq!(a.v[21], 0xFFFFFFFE_7FFFFFFF_00000000_00000006);
}

// Issue #49: the `2` form takes the *upper* half of the narrow sources. Only the
// upper half differs between the two forms here, so a decode that ignored Q
// would give the lower-half answer.
#[test]
fn umlal2_reads_the_upper_half_of_the_sources() {
    let mut a = long_acc_state();
    run(&mut a, 0x6ea681b5); // umlal2 v21.2d, v13.4s, v6.4s
                             // d0 = 5 + 0x22222222*7 = 5 + 0xEEEEEEEE = 0xEEEEEEF3
                             // d1 = -1 + 0x11111111*5 = 0x55555555 - 1 = 0x55555554
    assert_eq!(a.v[21], 0x55555554_00000000_EEEEEEF3);
}

// Issue #49: UMLSL/SMLSL are the same row as UMLAL with opcode 1010: the product
// is subtracted. The neighbouring ADD (three-same, already worked) is checked
// so the new group cannot swallow it.
#[test]
fn umlsl_and_smlsl_subtract_the_widened_products() {
    let mut a = long_acc_state();
    run(&mut a, 0x2ea6a1b5); // umlsl v21.2d, v13.2s, v6.2s
                             // d0 = 5 - 0xFFFFFFFE_00000001 = 0x2_00000004 (mod 2^64)
                             // d1 = -1 - 0x1_80000000 = 0xFFFFFFFE_7FFFFFFF
    assert_eq!(a.v[21], 0xFFFFFFFE_7FFFFFFF_00000002_00000004);
    let mut a = long_acc_state();
    run(&mut a, 0x0ea6a1b5); // smlsl: d0 = 5 - 1 = 4; d1 = -1 + 0x1_80000000
    assert_eq!(a.v[21], 0x1_7FFFFFFF_00000000_00000004);
    // ADD V4.2D, V6.2D, V5.2D still adds whole 64-bit lanes.
    let mut a = state();
    a.v[6] = (7u128 << 64) | u64::MAX as u128;
    a.v[5] = (1u128 << 64) | 2;
    run(&mut a, 0x4ee584c4);
    assert_eq!(a.v[4], (8u128 << 64) | 1);
}

const N_S: u128 = 0x7FFFFFFF_00000002_FFFFFFFE_00000003; // s0=3 s1=-2 s2=2 s3=0x7FFFFFFF
const M_S: u128 = 0x80000000_00000004_00000002_FFFFFFFF; // s0=-1 s1=2 s2=4 s3=0x80000000
const N_H: u128 = 0x7FFF_8000_0001_FFFF_0005_0006_0007_0008; // h7..h0
const M_H: u128 = 0x0002_0003_FFFF_8000_0009_000A_000B_000C;

// Issue #49: UMULL/SMULL (vector) overwrite the destination; there is no
// accumulate. The destination is pre-filled so a stray accumulate shows up.
#[test]
fn umull_smull_vector_write_widened_products_instead_of_being_refused() {
    let mut a = state();
    a.v[6] = N_S;
    a.v[5] = M_S;
    a.v[4] = u128::MAX;
    run(&mut a, 0x2ea5c0c4); // umull v4.2d, v6.2s, v5.2s
                             // d0 = 3*0xFFFFFFFF = 0x2_FFFFFFFD; d1 = 0xFFFFFFFE*2 = 0x1_FFFFFFFC
    assert_eq!(a.v[4], 0x1_FFFFFFFC_00000002_FFFFFFFD);
    a.v[4] = u128::MAX;
    run(&mut a, 0x0ea5c0c4); // smull: d0 = 3*-1 = -3; d1 = -2*2 = -4
    assert_eq!(a.v[4], 0xFFFFFFFF_FFFFFFFC_FFFFFFFF_FFFFFFFD);
}

// Issue #49: the 2 forms at 4H -> 4S, where zero- and sign-extension differ.
#[test]
fn umull2_smull2_use_the_upper_halves_and_the_right_extension() {
    let mut a = state();
    a.v[6] = N_H;
    a.v[5] = M_H;
    run(&mut a, 0x6e65c0c4); // umull2 v4.4s, v6.8h, v5.8h
                             // upper h4..h7 of n = FFFF,0001,8000,7FFF; of m = 8000,FFFF,0003,0002
                             // 0xFFFF*0x8000 = 0x7FFF8000; 1*0xFFFF = 0xFFFF; 0x8000*3 = 0x18000; 0x7FFF*2 = 0xFFFE
    assert_eq!(a.v[4], pack(32, &[0x7FFF8000, 0xFFFF, 0x18000, 0xFFFE]));
    run(&mut a, 0x4e65c0c4); // smull2: (-1)(-32768) = 0x8000; (1)(-1) = -1; (-32768)(3); 0x7FFF*2
    assert_eq!(a.v[4], pack(32, &[0x8000, 0xFFFFFFFF, 0xFFFE8000, 0xFFFE]));
}

// Issue #49: UADDW/UADDW2 (widening add of the narrow operand into a wide one;
// the zlib/zstd checksum loops). The saddw rows show sign extension.
#[test]
fn uaddw_adds_a_zero_extended_narrow_operand_instead_of_being_refused() {
    let v27 = pack(32, &[0x80000000, 0xFFFFFFFF, 0xFFFFFFFE, 2]);
    let wide = (u64::MAX as u128) << 64 | 1 << 32; // d0 = 0x1_00000000, d1 = -1
    let mut a = state();
    a.v[29] = wide;
    a.v[27] = v27;
    run(&mut a, 0x2ebb13bd); // uaddw v29.2d, v29.2d, v27.2s
                             // d0 = 0x1_00000000 + 0x80000000 = 0x1_80000000; d1 = -1 + 0xFFFFFFFF = 0xFFFFFFFE
    assert_eq!(a.v[29], 0xFFFFFFFE_00000001_80000000);
    a.v[29] = wide;
    run(&mut a, 0x0ebb13bd); // saddw: d0 = 0x1_00000000 - 2^31 = 0x80000000; d1 = -1 + -1
    assert_eq!(a.v[29], 0xFFFFFFFF_FFFFFFFE_00000000_80000000);
    // The 2 forms read s2, s3 = 0xFFFFFFFE, 2.
    a.v[26] = wide;
    run(&mut a, 0x6ebb135a); // uaddw2 v26.2d, v26.2d, v27.4s
                             // d0 = 0x1_00000000 + 0xFFFFFFFE = 0x1_FFFFFFFE; d1 = -1 + 2 = 1
    assert_eq!(a.v[26], 0x1_00000001_FFFFFFFE);
    a.v[26] = wide;
    run(&mut a, 0x4ebb135a); // saddw2: d0 = 0x1_00000000 + (-2) = 0xFFFFFFFE; d1 = 1
    assert_eq!(a.v[26], 0x1_00000000_FFFFFFFE);
}

// Issue #49: UADDL/SADDL are the long (both operands narrow) siblings.
#[test]
fn uaddl_saddl_widen_both_operands() {
    let mut a = state();
    a.v[6] = N_S;
    a.v[5] = M_S;
    run(&mut a, 0x2ea500c4); // uaddl v4.2d, v6.2s, v5.2s
                             // d0 = 3 + 0xFFFFFFFF = 0x1_00000002; d1 = 0xFFFFFFFE + 2 = 0x1_00000000
    assert_eq!(a.v[4], 0x1_00000000_00000001_00000002);
    run(&mut a, 0x0ea500c4); // saddl: d0 = 3 + -1 = 2; d1 = -2 + 2 = 0
    assert_eq!(a.v[4], 2);
    // saddl2 v4.8h, v6.16b, v5.16b: upper bytes, sign-extended to 16 bits.
    a.v[6] = 0x80_7F_01_FF_10_20_30_40_00_FF_80_7F_05_04_03_02;
    a.v[5] = 0x01_01_02_FF_01_01_01_01_01_02_FF_80_01_01_01_01;
    run(&mut a, 0x4e2500c4);
    // bytes 8..15: 0x40+1, 0x30+1, 0x20+1, 0x10+1, -1+-1, 1+2, 0x7F+1 = 0x80 (+128), -128+1
    assert_eq!(
        a.v[4],
        pack(16, &[0x41, 0x31, 0x21, 0x11, 0xFFFE, 3, 0x80, 0xFF81])
    );
}

// Issue #49: USUBL/USUBL2 appear in libzstd (usubl v4.2d, v6.2s, v5.2s).
#[test]
fn usubl_and_ssubl_widen_before_subtracting() {
    let mut a = state();
    a.v[6] = N_S;
    a.v[5] = M_S;
    run(&mut a, 0x2ea520c4); // usubl v4.2d, v6.2s, v5.2s
                             // d0 = 3 - 0xFFFFFFFF = 0xFFFFFFFF_00000004 (mod 2^64); d1 = 0xFFFFFFFE - 2 = 0xFFFFFFFC
    assert_eq!(a.v[4], 0x00000000_FFFFFFFC_FFFFFFFF_00000004);
    run(&mut a, 0x0ea520c4); // ssubl: d0 = 3 - -1 = 4; d1 = -2 - 2 = -4
    assert_eq!(a.v[4], 0xFFFFFFFF_FFFFFFFC_00000000_00000004);
    run(&mut a, 0x6ea520c3); // usubl2 v3.2d, v6.4s, v5.4s: s2,s3 of n = 2, 0x7FFFFFFF; m = 4, 0x80000000
                             // d0 = 2 - 4 = -2; d1 = 0x7FFFFFFF - 0x80000000 = -1
    assert_eq!(a.v[3], 0xFFFFFFFF_FFFFFFFF_FFFFFFFF_FFFFFFFE);
}

// Issue #49: USUBW/SSUBW/USUBW2: wide minus extended narrow.
#[test]
fn usubw_ssubw_subtract_an_extended_narrow_operand() {
    let mut a = state();
    a.v[6] = N_S;
    a.v[5] = M_S;
    run(&mut a, 0x2ea530c4); // usubw v4.2d, v6.2d, v5.2s
                             // n as 2d: d0 = 0xFFFFFFFE_00000003, d1 = 0x7FFFFFFF_00000002
                             // d0 - 0xFFFFFFFF = 0xFFFFFFFD_00000004; d1 - 2 = 0x7FFFFFFF_00000000
    assert_eq!(a.v[4], 0x7FFFFFFF_00000000_FFFFFFFD_00000004);
    run(&mut a, 0x0ea530c4); // ssubw: d0 - (-1) = 0xFFFFFFFE_00000004
    assert_eq!(a.v[4], 0x7FFFFFFF_00000000_FFFFFFFE_00000004);
    a.v[6] = N_H;
    a.v[5] = M_H;
    run(&mut a, 0x6e6530c4); // usubw2 v4.4s, v6.4s, v5.8h: m.h4..h7 = 8000,FFFF,3,2
                             // n.s = 0x00070008, 0x00050006, 0x0001FFFF, 0x7FFF8000
    assert_eq!(a.v[4], pack(32, &[0x68008, 0x40007, 0x1FFFC, 0x7FFF7FFE]));
}

// ── Long multiply by element ────────────────────────────────────────────────

// Issue #49: the by-element group (bits[28:24]=01111, bit10=0) was entirely
// unimplemented. libzstd's umull v19.2d, v14.2s, v0.s[2] is the example.
#[test]
fn umull_by_element_multiplies_by_the_indexed_lane_instead_of_being_refused() {
    let mut a = state();
    a.v[14] = pack(32, &[0x80000000, 3, 0xFFFFFFFE, 9]);
    a.v[0] = pack(32, &[2, 0xFFFFFFFF, 6, 7]);
    a.v[19] = u128::MAX;
    run(&mut a, 0x2f80a9d3); // umull v19.2d, v14.2s, v0.s[2]  (m = 6)
                             // d0 = 0x80000000*6 = 0x3_00000000; d1 = 3*6 = 0x12
    assert_eq!(a.v[19], 0x12_00000003_00000000);
    run(&mut a, 0x0f80a9d3); // smull: d0 = -2^31*6 = 0xFFFFFFFD_00000000; d1 = 0x12
    assert_eq!(a.v[19], 0x12_FFFFFFFD_00000000);
    run(&mut a, 0x6fa0a1d3); // umull2 v19.2d, v14.4s, v0.s[1]  (m = 0xFFFFFFFF)
                             // d0 = 0xFFFFFFFE*0xFFFFFFFF = 0xFFFFFFFD_00000002; d1 = 9*0xFFFFFFFF = 0x8_FFFFFFF7
    assert_eq!(a.v[19], 0x8_FFFFFFF7_FFFFFFFD_00000002);
}

// Issue #49: halfword by-element (index is H:L:M, Rm limited to V0-V15) with the
// accumulate-subtract form seen in libzstd: umlsl2 v1.4s, v19.8h, v3.h[3].
#[test]
fn umlsl2_by_element_subtracts_using_the_h_l_m_index() {
    let mut a = state();
    a.v[19] = pack(16, &[3, 2, 0xFFFE, 1, 0x8000, 3, 0xFFFF, 0x7FFF]);
    a.v[3] = 0xFFFE << 48 | 1; // h3 = 0xFFFE
    let acc = pack(32, &[7, 0x64, 5, 0x10000]);
    a.v[1] = acc;
    run(&mut a, 0x6f736261); // umlsl2 v1.4s, v19.8h, v3.h[3]
                             // upper h = 8000,3,FFFF,7FFF; m = 0xFFFE; products 0x7FFF0000, 0x2FFFA,
                             // 0xFFFD0002, 0x7FFE0002 subtracted from 7, 0x64, 5, 0x10000 (mod 2^32)
    assert_eq!(
        a.v[1],
        pack(32, &[0x80010007, 0xFFFD006A, 0x30003, 0x8002FFFE])
    );
    a.v[1] = acc;
    run(&mut a, 0x4f736261); // smlsl2: m = 0xFFFE = -2, upper h = -32768, 3, -1, 32767
                             // products = 65536, -6, 2, -65534; acc - p = 7-65536, 0x64+6, 5-2, 0x10000+65534
    assert_eq!(a.v[1], pack(32, &[0xFFFF0007, 0x6A, 3, 0x1FFFE]));
}

// Issue #49: by-element accumulate for UMLAL/SMLAL, S and H element sizes.
#[test]
fn umlal_smlal_by_element_accumulate() {
    let mut a = state();
    a.v[28] = pack(32, &[2, 0xFFFFFFFF, 0, 0]);
    a.v[3] = pack(32, &[5, 0, 0, 0x80000000]);
    let acc = (2u128 << 64) | 1;
    a.v[10] = acc;
    run(&mut a, 0x2fa32b8a); // umlal v10.2d, v28.2s, v3.s[3]  (m = 0x80000000)
                             // d0 = 1 + 2*2^31 = 0x1_00000001; d1 = 2 + 0xFFFFFFFF*2^31 = 0x7FFFFFFF_80000002
    assert_eq!(a.v[10], 0x7FFFFFFF_80000002_00000001_00000001);
    a.v[10] = acc;
    run(&mut a, 0x0fa32b8a); // smlal: m = -2^31; d0 = 1 + 2*-2^31 = 0xFFFFFFFF_00000001; d1 = 2 + 2^31
    assert_eq!(a.v[10], 0x00000000_80000002_FFFFFFFF_00000001);
    a.v[28] = pack(16, &[0x8000, 2, 0xFFFF, 3]);
    a.v[15] = 0xFFFFu128 << 112 | 2;
    a.v[10] = pack(32, &[100, 200, 300, 400]);
    run(&mut a, 0x2f7f2b8a); // umlal v10.4s, v28.4h, v15.h[7]  (m = 0xFFFF)
                             // 0x8000*0xFFFF = 0x7FFF8000; 2*0xFFFF = 0x1FFFE; 0xFFFF^2 = 0xFFFE0001; 3*0xFFFF = 0x2FFFD
    assert_eq!(
        a.v[10],
        pack(32, &[0x7FFF8064, 0x200C6, 0xFFFE012D, 0x3018D])
    );
}

// ── Shift by immediate ──────────────────────────────────────────────────────

// Issue #49: UXTL/SXTL are SSHLL/USHLL with shift 0. The shift-by-immediate
// group had no USHLL/SSHLL entry, so these fell to the illegal arm.
#[test]
fn ushll_zero_extends_and_sshll_sign_extends_even_with_shift_zero() {
    let src = pack(32, &[0x80000001, 0x7FFFFFFF, 0x80000000, 1]);
    let mut a = state();
    a.v[29] = src;
    a.v[27] = src;
    run(&mut a, 0x2f20a7bd); // ushll v29.2d, v29.2s, #0
    assert_eq!(a.v[29], 0x7FFFFFFF_00000000_80000001);
    a.v[29] = src;
    run(&mut a, 0x0f20a7bd); // sshll: d0 = sext(0x80000001)
    assert_eq!(a.v[29], 0x7FFFFFFF_FFFFFFFF_80000001);
    run(&mut a, 0x6f20a77b); // ushll2 v27.2d, v27.4s, #0: s2, s3 = 0x80000000, 1
    assert_eq!(a.v[27], 0x1_00000000_80000000);
    a.v[31] = pack(16, &[0x8000, 0x7FFF, 0xFFFF, 1, 0x8001, 2, 0xFFFE, 3]);
    run(&mut a, 0x4f10a7ff); // sshll2 v31.4s, v31.8h, #0: h4..h7 sign-extended
    assert_eq!(a.v[31], pack(32, &[0xFFFF8001, 2, 0xFFFFFFFE, 3]));
}

// Issue #49: non-zero shifts of the same group; the shift is applied after the
// extension, so the high bits survive.
#[test]
fn ushll_sshll_apply_the_shift_after_extension() {
    let mut a = state();
    a.v[2] = pack(8, &[0x81, 0x7F, 0xFF, 1, 0x80, 0, 0x40, 0xC0, 0xAA, 0xAA]);
    run(&mut a, 0x2f0ba441); // ushll v1.8h, v2.8b, #3
                             // zext(b) << 3: 0x408, 0x3F8, 0x7F8, 8, 0x400, 0, 0x200, 0x600
    assert_eq!(
        a.v[1],
        pack(16, &[0x408, 0x3F8, 0x7F8, 8, 0x400, 0, 0x200, 0x600])
    );
    run(&mut a, 0x0f0ba441); // sshll #3: -127<<3 = 0xFC08, 0x3F8, -1<<3 = 0xFFF8, 8, 0xFC00, 0, 0x200, 0xFE00
    assert_eq!(
        a.v[1],
        pack(16, &[0xFC08, 0x3F8, 0xFFF8, 8, 0xFC00, 0, 0x200, 0xFE00])
    );
    a.v[2] = pack(32, &[0x80000001, 0x7FFFFFFF, 0xC0000000, 0x40000001]);
    run(&mut a, 0x6f3fa441); // ushll2 v1.2d, v2.4s, #31
                             // 0xC0000000<<31 = 0x6000_0000_0000_0000; 0x40000001<<31 = 0x2000_0000_8000_0000
    assert_eq!(a.v[1], 0x2000_0000_8000_0000_6000_0000_0000_0000);
    a.v[2] = pack(16, &[0x8001, 0x7FFF, 0xFFFF, 1, 0x1234]);
    run(&mut a, 0x0f1fa441); // sshll v1.4s, v2.4h, #15
                             // -32767<<15 = 0xC0008000; 0x7FFF<<15 = 0x3FFF8000; -1<<15 = 0xFFFF8000; 1<<15
    assert_eq!(
        a.v[1],
        pack(32, &[0xC0008000, 0x3FFF8000, 0xFFFF8000, 0x8000])
    );
    // Neighbour that already worked: SHL v1.2d, v2.2d, #5.
    a.v[2] = 0x1234;
    run(&mut a, 0x4f455441);
    assert_eq!(a.v[1], 0x1234 << 5);
}

// Issue #49: SRI (shift right and insert) had no decode entry; its sibling SLI
// did. The unshifted-in bits of Vd must be preserved.
#[test]
fn sri_inserts_the_shifted_bits_and_keeps_the_rest_of_the_destination() {
    let mut a = state();
    a.v[20] = pack(32, &[0xFFFFFFFF, 0, 0x12345678, 0x80000000]);
    a.v[21] = pack(32, &[0x80000000, 0xFFFFFFFF, 1, 0x7FFFFFFF]);
    run(&mut a, 0x6f2146b4); // sri v20.4s, v21.4s, #31: lane = (d & ~1) | (n >> 31)
    assert_eq!(a.v[20], pack(32, &[0xFFFFFFFF, 1, 0x12345678, 0x80000000]));
    a.v[19] = pack(8, &[0xFFu128, 0x00, 0xAA, 0x55].repeat(4));
    a.v[18] = pack(8, &[0x81u128, 0x80, 0xFF, 0x02].repeat(4));
    run(&mut a, 0x6f0f4653); // sri v19.16b, v18.16b, #1: (d & 0x80) | (n >> 1)
                             // [FF,00,AA,55] x [81,80,FF,02] -> [0x80|0x40, 0x40, 0x80|0x7F, 0x01]
    assert_eq!(a.v[19], pack(32, &[0x01FF40C0; 4]));
    // Shift == element size inserts nothing: Vd is unchanged.
    a.v[1] = pack(64, &[0xF0F0F0F0F0F0F0F0, 0x0F0F0F0F0F0F0F0F]);
    a.v[2] = u128::MAX;
    run(&mut a, 0x6f404441); // sri v1.2d, v2.2d, #64
    assert_eq!(a.v[1], pack(64, &[0xF0F0F0F0F0F0F0F0, 0x0F0F0F0F0F0F0F0F]));
    // Neighbour that already worked: SLI v20.4s, v21.4s, #31 keeps the low 31 bits.
    a.v[20] = 0x7FFFFFFF;
    a.v[21] = 1;
    run(&mut a, 0x6f3f56b4);
    assert_eq!(a.v[20], 0xFFFFFFFF);
}

// Issue #49: the scalar shift-by-immediate group (01 U 111110 immh ...) was never
// decoded: D-register USHR/SHL/SSHR/SRI (libcrypto's GHASH, libzstd).
#[test]
fn scalar_d_shifts_decode_and_zero_the_upper_bits() {
    let mut a = state();
    a.v[31] = u128::MAX << 64 | 0xFFFFFFFF_80000000;
    run(&mut a, 0x7f6007ff); // ushr d31, d31, #32
    assert_eq!(a.v[31], 0xFFFFFFFF);
    a.v[31] = u128::MAX << 64 | 0x8765432112345678;
    run(&mut a, 0x5f7457ff); // shl d31, d31, #52: low 12 bits 0x678 land at the top
    assert_eq!(a.v[31], 0x6780_0000_0000_0000);
    a.v[2] = u128::MAX << 64 | 0x8000000000000100;
    run(&mut a, 0x5f780441); // sshr d1, d2, #8: arithmetic
    assert_eq!(a.v[1], 0xFF80_0000_0000_0001);
    a.v[1] = u128::MAX << 64 | 0xF0F0F0F0F0F0F0F0;
    a.v[2] = 0x8000000000000001;
    run(&mut a, 0x7f784441); // sri d1, d2, #8: (d & 0xFF00..) | (n >> 8)
    assert_eq!(a.v[1], 0xF080_0000_0000_0000);
    // Neighbour that already worked: the vector form of USHR.
    a.v[2] = pack(64, &[0x8000000000000100, u64::MAX as u128]);
    run(&mut a, 0x6f780441); // ushr v1.2d, v2.2d, #8
    assert_eq!(a.v[1], pack(64, &[0x0080000000000001, 0x00FFFFFFFFFFFFFF]));
}

// ── FP ──────────────────────────────────────────────────────────────────────

// Issue #49: scalar FABD fell into the scalar-FP decoder's catch-all (the
// scalar three-same group with size bit 23 set). libm's pow/exp use it.
#[test]
fn fabd_scalar_returns_the_absolute_difference() {
    let mut a = state();
    a.v[30] = u128::MAX << 64 | 1.0f64.to_bits() as u128;
    a.v[31] = 4.0f64.to_bits() as u128;
    run(&mut a, 0x7effd7df); // fabd d31, d30, d31
                             // |1.0 - 4.0| = 3.0 (the difference is negative, the result is not)
    assert_eq!(a.v[31], 3.0f64.to_bits() as u128);
    a.v[30] = (-3.5f64).to_bits() as u128;
    a.v[31] = 2.0f64.to_bits() as u128;
    run(&mut a, 0x7effd7df);
    assert_eq!(a.v[31], 5.5f64.to_bits() as u128); // |-3.5 - 2.0|
                                                   // A NaN operand yields a NaN with the sign cleared (FABD is abs of FPSub).
    a.v[30] = 0xFFF8_0000_0000_0001;
    a.v[31] = 1.0f64.to_bits() as u128;
    run(&mut a, 0x7effd7df);
    let r = a.v[31] as u64;
    assert!(f64::from_bits(r).is_nan() && r >> 63 == 0, "got {r:#x}");
    // Single precision, upper bits zeroed.
    a.v[1] = u128::MAX;
    a.v[2] = 1.5f32.to_bits() as u128;
    a.v[3] = 4.0f32.to_bits() as u128;
    run(&mut a, 0x7ea3d441); // fabd s1, s2, s3
    assert_eq!(a.v[1], 2.5f32.to_bits() as u128);
}

// Issue #49: vector FNEG (two-reg misc, U=1 opcode 01111) was decoded as
// SimdOther. It flips the sign bit of every lane, NaNs and zeros included.
#[test]
fn fneg_vector_flips_the_sign_of_every_lane() {
    let mut a = state();
    a.v[30] = pack(64, &[1.0f64.to_bits() as u128, (-0.0f64).to_bits() as u128]);
    run(&mut a, 0x6ee0fbc1); // fneg v1.2d, v30.2d
                             // 1.0 -> -1.0 (0xBFF0...); -0.0 -> +0.0 (bit pattern 0)
    assert_eq!(a.v[1], pack(64, &[0xBFF0_0000_0000_0000, 0]));
    a.v[2] = pack(32, &[0x3F800000, 0xC0200000, 0x7FC00001, 0]);
    run(&mut a, 0x6ea0f841); // fneg v1.4s, v2.4s
                             // sign bit only: 1.0f -> -1.0f, -2.5f -> 2.5f, NaN keeps its payload, +0 -> -0
    assert_eq!(
        a.v[1],
        pack(32, &[0xBF800000, 0x40200000, 0xFFC00001, 0x80000000])
    );
    a.v[1] = u128::MAX;
    run(&mut a, 0x2ea0f841); // fneg v1.2s, v2.2s: Q=0 zeroes the upper half
    assert_eq!(a.v[1], pack(32, &[0xBF800000, 0x40200000]));
    // Neighbour that already worked: scalar FNEG D1, D2.
    a.v[2] = 1.0f64.to_bits() as u128;
    run(&mut a, 0x1e614041);
    assert_eq!(a.v[1], (-1.0f64).to_bits() as u128);
}

// ── Misc integer ────────────────────────────────────────────────────────────

// Issue #49: CLZ/CNT were decoded but the executor listed them in the illegal arm.
#[test]
fn clz_counts_leading_zeros_per_lane_at_every_element_size() {
    let mut a = state();
    a.v[24] = pack(32, &[0, 1, 0x80000000, 0xFFFF]);
    run(&mut a, 0x6ea04b12); // clz v18.4s, v24.4s: 32, 31, 0, 16
    assert_eq!(a.v[18], pack(32, &[32, 31, 0, 16]));
    a.v[2] = pack(8, &[0u128, 1, 0x80, 0x0F].repeat(4));
    run(&mut a, 0x6e204841); // clz v1.16b, v2.16b: 8, 7, 0, 4
    assert_eq!(a.v[1], pack(32, &[0x04000708; 4]));
    a.v[2] = pack(16, &[0, 1, 0x8000, 0x00FF, 0, 1, 0x8000, 0x00FF]);
    run(&mut a, 0x6e604841); // clz v1.8h, v2.8h: 16, 15, 0, 8
    assert_eq!(a.v[1], pack(16, &[16, 15, 0, 8, 16, 15, 0, 8]));
    a.v[1] = u128::MAX;
    a.v[2] = pack(32, &[0, 0xFFFF]);
    run(&mut a, 0x2ea04841); // clz v1.2s, v2.2s: upper half zeroed
    assert_eq!(a.v[1], pack(32, &[32, 16]));
}

#[test]
fn cnt_counts_set_bits_per_byte_and_zeroes_the_upper_half_for_8b() {
    let mut a = state();
    let bytes = [0u128, 0xFF, 0x80, 0x0F, 0x01, 0x55, 0xAA, 0x7F, 0xFF, 0x01];
    a.v[2] = pack(8, &bytes);
    a.v[31] = pack(8, &bytes);
    run(&mut a, 0x4e205841); // cnt v1.16b, v2.16b: 0,8,1,4,1,4,4,7,8,1
    assert_eq!(a.v[1], pack(8, &[0, 8, 1, 4, 1, 4, 4, 7, 8, 1]));
    run(&mut a, 0x0e205bff); // cnt v31.8b, v31.8b: only the low 8 bytes, upper cleared
    assert_eq!(a.v[31], pack(8, &[0, 8, 1, 4, 1, 4, 4, 7]));
}

// Issue #49: ADDV was in the illegal arm. The sum wraps at the element size and
// the scalar result zeroes the rest of the register.
#[test]
fn addv_sums_all_lanes_into_a_zeroed_scalar_register() {
    let mut a = state();
    let b = [0xFFu128, 0x01, 0x80, 0x7F, 0x00, 0x02, 0xFE, 0x03];
    a.v[31] = u128::MAX << 64 | pack(8, &b);
    run(&mut a, 0x0e31bbff); // addv b31, v31.8b
                             // 0xFF+1+0x80+0x7F+0+2+0xFE+3 = 0x302 -> 0x02
    assert_eq!(a.v[31], 0x02);
    a.v[2] = pack(8, &b) | pack(8, &[0x10; 8]) << 64;
    a.v[1] = u128::MAX;
    run(&mut a, 0x4e31b841); // addv b1, v2.16b: 0x302 + 8*0x10 = 0x382 -> 0x82
    assert_eq!(a.v[1], 0x82);
    a.v[2] = pack(16, &[0xFFFF, 2, 3, 0x8000, 0x8000, 1, 1, 1]);
    run(&mut a, 0x4e71b841); // addv h1, v2.8h: 0x20007 -> 0x0007
    assert_eq!(a.v[1], 7);
    a.v[2] = pack(32, &[0xFFFFFFFF, 0x80000000, 0x80000000, 5]);
    run(&mut a, 0x4eb1b841); // addv s1, v2.4s: 0x2_00000004 -> 4
    assert_eq!(a.v[1], 4);
    // Neighbour that already worked: UMAXV B1, V2.8B.
    a.v[2] = pack(8, &[3, 9, 2, 0, 0, 0, 0, 0]);
    run(&mut a, 0x2e30a841);
    assert_eq!(a.v[1], 9);
}

// Issue #49: vector UMAX/UMIN/SMAX/SMIN were decoded but sat in the illegal arm.
#[test]
fn umax_umin_smax_smin_pick_per_lane_with_the_right_signedness() {
    let mut a = state();
    let n = pack(32, &[1, 0x80000000, 0xFFFFFFFF, 5]);
    let m = pack(32, &[2, 1, 0xFFFFFFFE, 5]);
    for (raw, want) in [
        (0x6ebf67de, [2u128, 0x80000000, 0xFFFFFFFF, 5]), // umax v30.4s, v30.4s, v31.4s
        (0x6ebf6fde, [1, 1, 0xFFFFFFFE, 5]),              // umin
        (0x4ebf67de, [2, 1, 0xFFFFFFFF, 5]),              // smax: 0x80000000 is negative, -1 > -2
        (0x4ebf6fde, [1, 0x80000000, 0xFFFFFFFE, 5]),     // smin
    ] {
        a.v[30] = n;
        a.v[31] = m;
        run(&mut a, raw);
        assert_eq!(a.v[30], pack(32, &want), "{raw:#010x}");
    }
    a.v[2] = pack(8, &[0x00u128, 0x7F, 0x80, 0xFF].repeat(4));
    a.v[3] = pack(8, &[0xFFu128, 0x80, 0x7F, 0x00].repeat(4));
    run(&mut a, 0x6e236441); // umax v1.16b: 0xFF, 0x80, 0x80, 0xFF
    assert_eq!(a.v[1], pack(32, &[0xFF8080FF; 4]));
    a.v[2] = pack(16, &[0x8000, 0x7FFF, 1, 0xFFFF].repeat(2));
    a.v[3] = pack(16, &[0x7FFF, 0x8000, 0xFFFF, 1].repeat(2));
    run(&mut a, 0x4e636441); // smax v1.8h: 0x7FFF, 0x7FFF, 1, 1
    assert_eq!(a.v[1], pack(16, &[0x7FFF, 0x7FFF, 1, 1].repeat(2)));
    a.v[1] = u128::MAX;
    a.v[2] = pack(8, &[0x00, 0x7F, 0x80, 0xFF].repeat(2));
    a.v[3] = pack(8, &[0xFF, 0x80, 0x7F, 0x00].repeat(2));
    run(&mut a, 0x2e236c41); // umin v1.8b: 0, 0x7F, 0x7F, 0; upper half zeroed
    assert_eq!(a.v[1], pack(8, &[0, 0x7F, 0x7F, 0].repeat(2)));
}

const QC: u32 = 1 << 27;

// Issue #49: scalar UQSUB (b/h/s/d) fell into the scalar-FP catch-all; D was
// the only size `decode_scalar_asimd_d` could see and it has no UQSUB either.
// Unsigned saturating subtract clamps at 0 and sets FPSR.QC when it clamps.
#[test]
fn uqsub_scalar_saturates_at_zero_and_sets_qc_only_when_it_clamps() {
    let mut a = state();
    a.v[28] = u128::MAX << 16 | 0x0005;
    a.v[29] = 0x0007;
    run(&mut a, 0x7e7d2f9c); // uqsub h28, h28, h29: 5 - 7 clamps to 0
    assert_eq!(a.v[28], 0);
    assert_eq!(a.fpsr & QC, QC);
    a.fpsr = 0;
    a.v[28] = 0xFFFF;
    a.v[29] = 1;
    run(&mut a, 0x7e7d2f9c); // 0xFFFF - 1 = 0xFFFE, no saturation, QC stays clear
    assert_eq!(a.v[28], 0xFFFE);
    assert_eq!(a.fpsr & QC, 0);
    a.v[2] = 0x10;
    a.v[3] = 0x20;
    run(&mut a, 0x7e232c41); // uqsub b1, b2, b3: 0x10 - 0x20 clamps
    assert_eq!(a.v[1], 0);
    assert_eq!(a.fpsr & QC, QC);
    a.fpsr = 0;
    a.v[2] = 0x80000000;
    a.v[3] = 1;
    run(&mut a, 0x7ea32c41); // uqsub s1, s2, s3 = 0x7FFFFFFF
    assert_eq!(a.v[1], 0x7FFFFFFF);
    a.v[2] = 5;
    a.v[3] = 9;
    run(&mut a, 0x7ee32c41); // uqsub d1, d2, d3: clamps to 0
    assert_eq!(a.v[1], 0);
    assert_eq!(a.fpsr & QC, QC);
    // Neighbour that already worked: SUB D1, D2, D3 wraps and never sets QC.
    a.fpsr = 0;
    run(&mut a, 0x7ee38441);
    assert_eq!(a.v[1], 5u128.wrapping_sub(9) & u64::MAX as u128);
    assert_eq!(a.fpsr & QC, 0);
}
