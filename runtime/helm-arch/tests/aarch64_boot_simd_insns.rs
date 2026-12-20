//! AdvSIMD instructions that stopped the Alpine Linux boot (issue #49).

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

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).expect("execute");
}

fn opcode(raw: u32) -> Opcode {
    decode(raw, 0x1000).expect("decode").opcode
}

const SRC: u128 = 0x1f1e1d1c_1b1a1918_1716151413121110;

fn state() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a.v[3] = SRC;
    a.v[1] = SRC;
    a.v[19] = u128::MAX; // must be fully overwritten
    a
}

// Issue #49: the AdvSIMD scalar copy group (DUP element, scalar) had no decoder
// entry: bits 23:22 are part of the group, so `decode_scalar_asimd_d` (D-only)
// rejected it and it fell to the illegal arm. sha256_block_neon uses it.
#[test]
fn scalar_dup_element_d_lane_decodes_and_zeroes_upper_bits() {
    assert_eq!(opcode(0x5e180473), Opcode::SimdDupScalar); // mov d19, v3.d[1]
    let mut a = state();
    run(&mut a, 0x5e180473);
    assert_eq!(a.v[19], 0x1f1e1d1c_1b1a1918);
    run(&mut a, 0x5e080473); // mov d19, v3.d[0]
    assert_eq!(a.v[19], 0x1716151413121110);
}

// Issue #49: the other element sizes of the same scalar copy form.
#[test]
fn scalar_dup_element_b_h_s_lanes_zero_extend() {
    let mut a = state();
    a.v[7] = SRC;
    run(&mut a, 0x5e1f04e1); // mov b1, v7.b[15]
    assert_eq!(a.v[1], 0x1f);
    a.v[5] = u128::MAX;
    a.v[6] = SRC;
    run(&mut a, 0x5e1a04c5);
    assert_eq!(a.v[5], 0x1d1c);
    a.v[1] = SRC;
    run(&mut a, 0x5e0c0420); // mov s0, v1.s[1]
    assert_eq!(a.v[0], 0x17161514);
}

// Issue #49: the neighbouring encodings keep their decoding; reserved ones stay
// illegal (imm5[3:0] == 0, op = 1, imm4 != 0).
#[test]
fn scalar_dup_neighbours_keep_their_decoding() {
    assert_eq!(opcode(0x4e180414), Opcode::SimdDupElem); // dup v20.2d, v0.d[1]
    assert_eq!(opcode(0x5e000420), Opcode::SimdOther);
    assert_eq!(opcode(0x7e180473), Opcode::SimdOther);
    assert_eq!(opcode(0x5e180c73), Opcode::SimdOther);
}

fn sli_state() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a.v[4] = SRC;
    a.v[6] = 0xa5a5a5a5_a5a5a5a5_a5a5a5a5_a5a5a5a5;
    a
}

// Issue #49: SLI (vector shift left and insert) had no decoder entry: the
// shift-by-immediate match listed only SSHR/USHR/SHL/SHRN, so U=1 opcode 01010
// went to the illegal arm. sha256_block_neon (via crypto helpers) uses it.
#[test]
fn sli_vector_decodes_and_keeps_low_bits_of_destination() {
    assert_eq!(opcode(0x6f395486), Opcode::SimdSli); // sli v6.4s, v4.4s, #25
    let mut a = sli_state();
    run(&mut a, 0x6f395486);
    // per 32-bit lane: (vn << 25) | (vd & 0x1ffffff)
    let lane = |n: u32| (n << 25) | (0xa5a5a5a5u32 & 0x1ff_ffff);
    let want = (lane(0x13121110) as u128)
        | ((lane(0x17161514) as u128) << 32)
        | ((lane(0x1b1a1918) as u128) << 64)
        | ((lane(0x1f1e1d1c) as u128) << 96);
    assert_eq!(a.v[6], want);
}

// Issue #49: other element sizes, shift 0, and the Q=0 form zeroing bits 127:64.
#[test]
fn sli_other_sizes_and_q0() {
    let mut a = sli_state();
    run(&mut a, 0x6f085486); // sli v6.16b, v4.16b, #0
    assert_eq!(a.v[6], SRC);
    let mut a = sli_state();
    run(&mut a, 0x6f0f5486); // sli v6.16b, v4.16b, #7
    let lane = |n: u8| (n << 7) | (0xa5 & 0x7f);
    let mut want = 0u128;
    for i in 0..16 {
        want |= (lane((SRC >> (8 * i)) as u8) as u128) << (8 * i);
    }
    assert_eq!(a.v[6], want);
    let mut a = sli_state();
    run(&mut a, 0x6f7f5486); // sli v6.2d, v4.2d, #63
    let lane = |n: u64| (n << 63) | (0xa5a5a5a5_a5a5a5a5u64 & !(1 << 63));
    assert_eq!(
        a.v[6],
        (lane(SRC as u64) as u128) | ((lane((SRC >> 64) as u64) as u128) << 64)
    );
    let mut a = sli_state();
    run(&mut a, 0x2f385486); // sli v6.2s, v4.2s, #24
    assert_eq!(a.v[6] >> 64, 0);
    assert_eq!(a.v[6] as u32, (0x13121110u32 << 24) | 0x00a5a5a5);
}

// Issue #49: SHL (U=0) keeps its decoding; SLI of a D lane needs Q=1; immh=0 is
// not a shift.
#[test]
fn sli_neighbours_keep_their_decoding() {
    assert_eq!(opcode(0x4f395486), Opcode::SimdShl); // shl v6.4s, v4.4s, #25
    assert_eq!(opcode(0x2f485486), Opcode::SimdOther); // sli .1d, reserved
}

// Issue #49: only vector SLI is implemented. Scalar SLI (`sli d0, d1, #3`) shares
// the shift-by-immediate opcode but lives in the scalar group; it must still
// fault rather than run as the vector form.
#[test]
fn scalar_sli_still_faults_until_implemented() {
    assert_eq!(opcode(0x7f435420), Opcode::SimdOther);
}
