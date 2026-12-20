//! AdvSIMD permute / table / copy-element / by-element group matching.
//!
//! Issue #45: `decode_simd_fp` matched AdvSIMD groups on too few bits, so TBL,
//! ZIP/UZP/TRN, DUP (element), INS (element), vector-by-element and the SHA-3
//! group ran as unrelated instructions with a silently wrong result. Expected
//! values match QEMU.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
use helm_arch::aarch64::insn::Opcode;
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

fn setup() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a
}

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).expect("execute");
}

fn run_err(a: &mut Aarch64ArchState, raw: u32) -> bool {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).is_err()
}

fn opcode(raw: u32) -> Opcode {
    decode(raw, 0x1000).expect("decode").opcode
}

/// Build a vector from little-endian bytes.
fn vb(b: &[u8]) -> u128 {
    let mut a = [0u8; 16];
    a[..b.len()].copy_from_slice(b);
    u128::from_le_bytes(a)
}

/// Vector from 32-bit lanes (lane 0 first).
fn v32(l: [u32; 4]) -> u128 {
    l.iter()
        .enumerate()
        .fold(0, |acc, (i, &x)| acc | ((x as u128) << (32 * i)))
}

/// Vector from 64-bit lanes.
fn v64(l: [u64; 2]) -> u128 {
    (l[0] as u128) | ((l[1] as u128) << 64)
}

/// Bytes 0x10, 0x11, ... 0x1F.
fn n_bytes() -> u128 {
    vb(&(0x10..0x20).collect::<Vec<u8>>())
}
/// Bytes 0x20, 0x21, ... 0x2F.
fn m_bytes() -> u128 {
    vb(&(0x20..0x30).collect::<Vec<u8>>())
}

const FILL: u128 = 0xAAAA_BBBB_CCCC_DDDD_EEEE_FFFF_1111_2222;

// Issue #45: TBL matched the SIMD copy group (bit21 == 0) and ran as DUP general.
#[test]
fn tbl_one_register_looks_up_bytes_and_zeroes_out_of_range_indices() {
    let mut a = setup();
    a.v[29] = n_bytes();
    a.v[30] = vb(&[0, 15, 16, 255, 3, 3, 1, 2, 4, 5, 6, 7, 8, 9, 10, 11]);
    run(&mut a, 0x4e1e03bd); // tbl v29.16b, {v29.16b}, v30.16b
    assert_eq!(
        a.v[29],
        vb(&[
            0x10, 0x1f, 0, 0, 0x13, 0x13, 0x11, 0x12, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a,
            0x1b
        ])
    );
}

// Issue #45: a multi-register TBL table was never read; the instruction ran as DUP.
#[test]
fn tbl_two_register_table_indexes_across_both_registers() {
    let mut a = setup();
    a.v[2] = n_bytes();
    a.v[3] = m_bytes();
    a.v[4] = vb(&[
        0, 16, 31, 32, 17, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
    ]);
    a.v[1] = FILL;
    run(&mut a, 0x4e042041); // tbl v1.16b, {v2.16b, v3.16b}, v4.16b
    assert_eq!(a.v[1], vb(&[0x10, 0x20, 0x2f, 0, 0x21]));
}

// Issue #45: TBL with Q=0 must write only 8 bytes and clear the upper half.
#[test]
fn tbl_q0_clears_upper_half() {
    let mut a = setup();
    a.v[2] = n_bytes();
    a.v[4] = vb(&[1, 0, 2, 0, 3, 0, 4, 0, 5, 5, 5, 5, 5, 5, 5, 5]);
    a.v[1] = FILL;
    run(&mut a, 0x0e040041); // tbl v1.8b, {v2.16b}, v4.8b
    assert_eq!(
        a.v[1],
        vb(&[0x11, 0x10, 0x12, 0x10, 0x13, 0x10, 0x14, 0x10])
    );
}

// Issue #45: TBX decoded as DUP; out-of-range indices must keep the old byte, not write 0.
#[test]
fn tbx_keeps_destination_byte_for_out_of_range_index() {
    let mut a = setup();
    a.v[2] = n_bytes();
    a.v[4] = vb(&[
        0, 99, 2, 16, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
    ]);
    a.v[1] = vb(&[
        0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
        0xAF,
    ]);
    run(&mut a, 0x4e041041); // tbx v1.16b, {v2.16b}, v4.16b
    assert_eq!(
        a.v[1],
        vb(&[
            0x10, 0xA1, 0x12, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD,
            0xAE, 0xAF
        ])
    );
}

// Issue #45: ZIP1 matched the SIMD copy group and ran as another instruction.
#[test]
fn zip1_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e023820); // zip1 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x10, 0x20, 0x11, 0x21, 0x12, 0x22, 0x13, 0x23, 0x14, 0x24, 0x15, 0x25, 0x16, 0x26,
            0x17, 0x27
        ])
    );
}

// Issue #45: ZIP2 matched the SIMD copy group and ran as another instruction.
#[test]
fn zip2_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e027820); // zip2 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x18, 0x28, 0x19, 0x29, 0x1a, 0x2a, 0x1b, 0x2b, 0x1c, 0x2c, 0x1d, 0x2d, 0x1e, 0x2e,
            0x1f, 0x2f
        ])
    );
}

// Issue #45: UZP1 matched the SIMD copy group and ran as another instruction.
#[test]
fn uzp1_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e021820); // uzp1 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x10, 0x12, 0x14, 0x16, 0x18, 0x1a, 0x1c, 0x1e, 0x20, 0x22, 0x24, 0x26, 0x28, 0x2a,
            0x2c, 0x2e
        ])
    );
}

// Issue #45: UZP2 matched the SIMD copy group and ran as another instruction.
#[test]
fn uzp2_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e025820); // uzp2 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x11, 0x13, 0x15, 0x17, 0x19, 0x1b, 0x1d, 0x1f, 0x21, 0x23, 0x25, 0x27, 0x29, 0x2b,
            0x2d, 0x2f
        ])
    );
}

// Issue #45: TRN1 matched the SIMD copy group and ran as another instruction.
#[test]
fn trn1_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e022820); // trn1 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x10, 0x20, 0x12, 0x22, 0x14, 0x24, 0x16, 0x26, 0x18, 0x28, 0x1a, 0x2a, 0x1c, 0x2c,
            0x1e, 0x2e
        ])
    );
}

// Issue #45: TRN2 matched the SIMD copy group and ran as another instruction.
#[test]
fn trn2_16b_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e026820); // trn2 v0.16b, v1.16b, v2.16b
    assert_eq!(
        a.v[0],
        vb(&[
            0x11, 0x21, 0x13, 0x23, 0x15, 0x25, 0x17, 0x27, 0x19, 0x29, 0x1b, 0x2b, 0x1d, 0x2d,
            0x1f, 0x2f
        ])
    );
}

// Issue #45: ZIP1 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn zip1_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e823820); // zip1 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x13121110, 0x23222120, 0x17161514, 0x27262524])
    );
}

// Issue #45: ZIP2 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn zip2_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e827820); // zip2 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x1b1a1918, 0x2b2a2928, 0x1f1e1d1c, 0x2f2e2d2c])
    );
}

// Issue #45: UZP1 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn uzp1_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e821820); // uzp1 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x13121110, 0x1b1a1918, 0x23222120, 0x2b2a2928])
    );
}

// Issue #45: UZP2 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn uzp2_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e825820); // uzp2 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x17161514, 0x1f1e1d1c, 0x27262524, 0x2f2e2d2c])
    );
}

// Issue #45: TRN1 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn trn1_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e822820); // trn1 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x13121110, 0x23222120, 0x1b1a1918, 0x2b2a2928])
    );
}

// Issue #45: TRN2 .4s matched the SIMD copy group and ran as another instruction.
#[test]
fn trn2_4s_matches_arm_pseudocode() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x4e826820); // trn2 v0.4s, v1.4s, v2.4s
    assert_eq!(
        a.v[0],
        v32([0x17161514, 0x27262524, 0x1f1e1d1c, 0x2f2e2d2c])
    );
}

// Issue #45: ZIP1 .2d was decoded as UMOV/INS/SMOV and left the destination unchanged or wrote a GPR.
#[test]
fn zip1_2d_from_the_issue_matches_qemu() {
    let mut a = setup();
    a.v[4] = v64([1, 2]);
    a.v[5] = v64([3, 4]);
    run(&mut a, 0x4ec53890); // zip1 v16.2d, v4.2d, v5.2d
    assert_eq!(a.v[16], v64([1, 3]));
}

// Issue #45: UZP1 .2d was decoded as UMOV/INS/SMOV and left the destination unchanged or wrote a GPR.
#[test]
fn uzp1_2d_from_the_issue_matches_qemu() {
    let mut a = setup();
    a.v[27] = v64([1, 2]);
    a.v[30] = v64([3, 4]);
    run(&mut a, 0x4ede1b7e); // uzp1 v30.2d, v27.2d, v30.2d
    assert_eq!(a.v[30], v64([1, 3]));
}

// Issue #45: TRN1 .2d was decoded as UMOV/INS/SMOV and left the destination unchanged or wrote a GPR.
#[test]
fn trn1_2d_from_the_issue_matches_qemu() {
    let mut a = setup();
    a.v[11] = v64([1, 2]);
    a.v[13] = v64([3, 4]);
    run(&mut a, 0x4ecd296d); // trn1 v13.2d, v11.2d, v13.2d
    assert_eq!(a.v[13], v64([1, 3]));
}

// Issue #45: ZIP1 with Q=0 must write only the low 64 bits.
#[test]
fn zip1_q0_clears_upper_half() {
    let mut a = setup();
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    a.v[0] = FILL;
    run(&mut a, 0x0e023820); // zip1 v0.8b, v1.8b, v2.8b
    assert_eq!(
        a.v[0],
        vb(&[0x10, 0x20, 0x11, 0x21, 0x12, 0x22, 0x13, 0x23])
    );
}

// Issue #45: DUP (element) shared SimdDup with DUP (general) and read x29.
#[test]
fn dup_element_2d_replicates_the_element_not_a_general_register() {
    let mut a = setup();
    a.x[29] = 0x1234;
    a.v[29] = v64([0xAAAA, 0xBBBB]);
    run(&mut a, 0x4e0807bc); // dup v28.2d, v29.d[0]
    assert_eq!(a.v[28], v64([0xAAAA, 0xAAAA]));
    a.v[1] = v64([5, 6]);
    run(&mut a, 0x4e180420); // dup v0.2d, v1.d[1]
    assert_eq!(a.v[0], v64([6, 6]));
}

// Issue #45: DUP (element) ignored the lane index and read a general register.
#[test]
fn dup_element_4s_and_16b_select_the_indexed_lane() {
    let mut a = setup();
    a.v[1] = v32([1, 2, 3, 4]);
    run(&mut a, 0x4e140420); // dup v0.4s, v1.s[2]
    assert_eq!(a.v[0], v32([3, 3, 3, 3]));
    a.v[1] = n_bytes();
    run(&mut a, 0x4e0b0420); // dup v0.16b, v1.b[5]
    assert_eq!(a.v[0], vb(&[0x15; 16]));
}

// Issue #45: INS (element) had no opcode and ran as INS from a general register.
#[test]
fn ins_element_copies_one_lane_and_keeps_the_others() {
    let mut a = setup();
    a.v[2] = v32([10, 20, 30, 40]);
    a.v[1] = v32([1, 2, 3, 4]);
    a.x[2] = 0x99;
    run(&mut a, 0x6e1c2441); // mov v1.s[3], v2.s[1]
    assert_eq!(a.v[1], v32([1, 2, 3, 20]));
}

// Issue #45: vector-by-element shared bits[28:23] with shift-by-immediate (bit 10 not tested) and ran as USHR.
#[test]
fn mla_by_element_is_not_executed_as_a_shift() {
    let mut a = setup();
    assert!(run_err(&mut a, 0x6f69006f)); // mla v15.8h, v3.8h, v9.h[2]
}

// Issue #45: bit 31 was never tested, so SHA-3 (0xCE......) matched the SIMD copy group and ran as SMOV.
#[test]
fn eor3_and_bcax_are_not_executed_as_simd_moves() {
    let mut a = setup();
    assert!(run_err(&mut a, 0xce012ad6)); // eor3 v22.16b, v22.16b, v1.16b, v10.16b
    assert!(run_err(&mut a, 0xce212ad6)); // bcax
}

// Issue #45: the regrouped decoder must not disturb adjacent AdvSIMD groups.
#[test]
fn neighbours_keep_their_decodings() {
    let mut a = setup();
    assert_eq!(opcode(0x4e040c20), Opcode::SimdDup); // dup v0.4s, w1
    assert_eq!(opcode(0x4e0c1c20), Opcode::SimdIns); // mov v0.s[1], w1
    assert_eq!(opcode(0x0e143c20), Opcode::SimdUmov);
    assert_eq!(opcode(0x4e0e2c20), Opcode::SimdSmov);
    assert_eq!(opcode(0x6e021820), Opcode::SimdExt);
    assert_eq!(opcode(0x4f000400), Opcode::SimdMovi);
    assert_eq!(opcode(0x6f3d0420), Opcode::SimdUshr);
    assert_eq!(opcode(0x4ea28420), Opcode::SimdAdd);
    assert_eq!(opcode(0x4e829420), Opcode::Sdot);
}

// Issue #45: the regrouped decoder must not disturb the results of adjacent AdvSIMD groups.
#[test]
fn neighbours_still_execute_correctly() {
    let mut a = setup();
    a.x[1] = 0x1_2345_6789;
    run(&mut a, 0x4e040c20); // dup v0.4s, w1
    assert_eq!(a.v[0], v32([0x2345_6789; 4]));
    a.v[0] = v32([1, 2, 3, 4]);
    run(&mut a, 0x4e0c1c20); // mov v0.s[1], w1
    assert_eq!(a.v[0], v32([1, 0x2345_6789, 3, 4]));
    a.v[1] = v32([0, 0, 0x8000_0001, 0]);
    run(&mut a, 0x0e143c20); // umov w0, v1.s[2]
    assert_eq!(a.x[0], 0x8000_0001);
    a.v[1] = vb(&[0, 0, 0, 0, 0, 0, 0, 0x80]);
    run(&mut a, 0x4e0e2c20); // smov x0, v1.h[3]
    assert_eq!(a.x[0], 0xFFFF_FFFF_FFFF_8000);
    a.v[1] = n_bytes();
    a.v[2] = m_bytes();
    run(&mut a, 0x6e021820); // ext v0.16b, v1.16b, v2.16b, #3
    assert_eq!(
        a.v[0],
        vb(&[
            0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20,
            0x21, 0x22
        ])
    );
    run(&mut a, 0x4f000400); // movi v0.4s, #0
    assert_eq!(a.v[0], 0);
    a.v[1] = v32([8, 16, 24, 32]);
    run(&mut a, 0x6f3d0420); // ushr v0.4s, v1.4s, #3
    assert_eq!(a.v[0], v32([1, 2, 3, 4]));
    a.v[1] = v32([1, 2, 3, 4]);
    a.v[2] = v32([10, 20, 30, 40]);
    run(&mut a, 0x4ea28420); // add v0.4s, v1.4s, v2.4s
    assert_eq!(a.v[0], v32([11, 22, 33, 44]));
}

// Issue #50: the element size of SMOV/UMOV is the lowest set bit of imm5, but the
// executors tested the higher bits first, so a high lane index (which sets a higher
// imm5 bit) selected a wider element: `h[3]` read 32 bits, `b[12]` read 64 bits.
#[test]
fn smov_and_umov_take_the_element_size_from_the_lowest_imm5_bit() {
    let mut a = setup();
    // Bytes 0..16 are 0x80, 0x81, ..., 0x8f.
    a.v[16] = u128::from_le_bytes(core::array::from_fn(|i| 0x80 + i as u8));
    a.v[15] = a.v[16];
    run(&mut a, 0x0e0e2e13); // smov w19, v16.h[3]
    assert_eq!(a.x[19], 0x0000_0000_ffff_8786);
    run(&mut a, 0x0e193dfe); // umov w30, v15.b[12]
    assert_eq!(a.x[30], 0x8c);
    // Neighbours: the widest valid lane forms still read their own size.
    run(&mut a, 0x4e183e00); // umov x0, v16.d[1]
    assert_eq!(a.x[0], 0x8f8e_8d8c_8b8a_8988);
    run(&mut a, 0x0e1c3e01); // umov w1, v16.s[3]
    assert_eq!(a.x[1], 0x8f8e_8d8c);
}

// Issue #50: SMOV to a W register sign-extended into bits 63:32; a W write must
// leave them zero. SMOV to an X register must still sign-extend to 64 bits.
#[test]
fn smov_to_w_register_zeroes_the_upper_half() {
    let mut a = setup();
    a.v[8] = 0xb5;
    run(&mut a, 0x0e012d0e); // smov w14, v8.b[0]
    assert_eq!(a.x[14], 0x0000_0000_ffff_ffb5);
    run(&mut a, 0x4e012d0e); // smov x14, v8.b[0]
    assert_eq!(a.x[14], 0xffff_ffff_ffff_ffb5);
}

// Issue #45: once three-same-extra was matched on its own, FCADD/FCMLA were
// decoded without checking `size`: size 00 is reserved and D lanes need Q=1.
// The valid forms must still decode.
#[test]
fn fcadd_and_fcmla_reject_reserved_sizes() {
    assert_eq!(opcode(0x2e00e4a8), Opcode::SimdOther); // FCADD, size 00
    assert_eq!(opcode(0x2e00c41c), Opcode::SimdOther); // FCMLA, size 00
    assert_eq!(opcode(0x2ec0e629), Opcode::SimdOther); // FCADD .2d with Q=0
    assert_eq!(opcode(0x6ec2e420), Opcode::Fcadd); // fcadd v0.2d, v1.2d, v2.2d, #90
    assert_eq!(opcode(0x6e82c420), Opcode::Fcmla); // fcmla v0.4s, v1.4s, v2.4s, #0
}

// Issue #45: DUP (element) of a D lane with Q=0 is reserved; it must not decode
// as a DUP. The Q=1 form still does.
#[test]
fn dup_element_of_a_d_lane_needs_q1() {
    assert_eq!(opcode(0x0e180414), Opcode::SimdOther);
    assert_eq!(opcode(0x4e180414), Opcode::SimdDupElem); // dup v20.2d, v0.d[1]
}
