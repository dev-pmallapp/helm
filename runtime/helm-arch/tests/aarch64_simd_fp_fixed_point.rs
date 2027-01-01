//! AdvSIMD floating-point fixed-point conversions, SCVTF/UCVTF/FCVTZS/FCVTZU
//! with `#fbits`, in the vector and scalar forms on S and D lanes (issue #409).
//!
//! The defect was possible because neither shift-by-immediate decode path knew
//! opcodes 11100 and 11111: the vector group fell through to `SimdOther`, and
//! the scalar path only looked at D registers (immh = 1xxx) and the integer
//! shifts. Only the general-register fixed-point forms had been implemented.
//!
//! Expected values are derived from the Arm ARM pseudocode (`FixedToFP`,
//! `FPToFixed`), never from the simulator. Encodings were checked with
//! `llvm-mc -triple=aarch64 -mattr=+fullfp16 -show-encoding`.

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
    let insn =
        decode(raw, a.pc).unwrap_or_else(|e| panic!("{raw:#010x} was refused by decode: {e:?}"));
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

// FPSR cumulative flags.
const IOC: u32 = 1 << 0;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

// FPCR.
const RN: u32 = 0;
const RP: u32 = 0b01 << 22;
const FZ: u32 = 1 << 24;

/// What Vd holds before an instruction that must overwrite all of it.
const JUNK: u128 = 0xA5A5_A5A5_5A5A_5A5A_DEAD_BEEF_CAFE_F00D;

/// Four S lanes, lane 0 first.
fn s4(x: [u32; 4]) -> u128 {
    x.iter()
        .rev()
        .fold(0, |acc, &l| (acc << 32) | u128::from(l))
}

/// Two D lanes, lane 0 first.
fn d2(x: [u64; 2]) -> u128 {
    (u128::from(x[1]) << 64) | u128::from(x[0])
}

fn fs(x: [f32; 4]) -> u128 {
    s4(x.map(f32::to_bits))
}

fn fd(x: [f64; 2]) -> u128 {
    d2(x.map(f64::to_bits))
}

/// Run `raw` (Rd = 0) with V`rn` = `n` and V0 = junk. Returns (V0, FPSR).
#[track_caller]
fn exec_rn(raw: u32, rn: usize, n: u128, fpcr: u32) -> (u128, u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = JUNK;
    a.v[rn] = n;
    run(&mut a, raw);
    (a.v[0], a.fpsr)
}

/// `<op> v0, v1, #fbits` or a scalar form of it.
#[track_caller]
fn check(raw: u32, n: u128, fpcr: u32, want: u128, flags: u32) {
    let (got, fpsr) = exec_rn(raw, 1, n, fpcr);
    assert_eq!(
        (got, fpsr),
        (want, flags),
        "{raw:#010x} n={n:#034x} FPCR {fpcr:#x}: got V0={got:#034x} FPSR={fpsr:#x}, \
         want {want:#034x} FPSR={flags:#x}"
    );
}

#[track_caller]
fn refused(raw: u32) {
    let mut a = Aarch64ArchState::new();
    let result = decode(raw, a.pc)
        .map_err(|e| format!("{e:?}"))
        .and_then(|insn| execute(&insn, &mut a, &mut Mem, None).map_err(|e| format!("{e:?}")));
    assert!(result.is_err(), "{raw:#010x} must stay refused");
}

// ── Vector ──────────────────────────────────────────────────────────────────

#[test]
fn vector_scvtf_4s_divides_signed_lanes_by_two_to_fbits() {
    // scvtf v0.4s, v1.4s, #3
    let n = s4([8, -16i32 as u32, 1, 7]);
    check(0x4F3D_E420, n, RN, fs([1.0, -2.0, 0.125, 0.875]), 0);
}

#[test]
fn vector_ucvtf_2d_treats_lanes_as_unsigned_and_raises_inexact() {
    // ucvtf v0.2d, v1.2d, #3: 2^64 - 8 rounds to 2^64.
    let n = d2([0xFFFF_FFFF_FFFF_FFF8, 24]);
    check(0x6F7D_E420, n, RN, fd([2f64.powi(61), 3.0]), IXC);
}

#[test]
fn vector_fcvtzs_4s_truncates_saturates_and_accumulates_lane_flags() {
    // fcvtzs v0.4s, v1.4s, #3
    let n = fs([1.0, -2.5, 0.0625, 3.0e9]);
    let want = s4([8, -20i32 as u32, 0, 0x7FFF_FFFF]);
    check(0x4F3D_FC20, n, RN, want, IOC | IXC);
}

#[test]
fn vector_fcvtzu_2d_saturates_negative_lanes_to_zero() {
    // fcvtzu v0.2d, v1.2d, #3
    check(0x6F7D_FC20, fd([-1.0, 1.5]), RN, d2([0, 12]), IOC);
}

#[test]
fn vector_scvtf_2s_zeroes_the_upper_half() {
    // scvtf v0.2s, v1.2s, #3
    let n = s4([8, -16i32 as u32, 0x0100_0001, 0x0100_0001]);
    check(0x0F3D_E420, n, RN, fs([1.0, -2.0, 0.0, 0.0]), 0);
}

#[test]
fn vector_ucvtf_4s_from_the_alpine_kernel_executes() {
    // ucvtf v0.4s, v20.4s, #8
    let n = s4([256, 128, 1, 0xFFFF_FF00]);
    let want = fs([1.0, 0.5, 1.0 / 256.0, 16_777_215.0]);
    assert_eq!(exec_rn(0x6F38_E680, 20, n, RN), (want, 0));
}

// ── Scalar ──────────────────────────────────────────────────────────────────

#[test]
fn scalar_scvtf_s_converts_lane_0_and_zeroes_the_rest() {
    // scvtf s0, s1, #3
    let n = s4([-16i32 as u32, 5, 6, 7]);
    check(0x5F3D_E420, n, RN, u128::from((-2.0f32).to_bits()), 0);
}

#[test]
fn scalar_ucvtf_d_converts_lane_0_and_zeroes_the_rest() {
    // ucvtf d0, d1, #3
    let n = d2([24, u64::MAX]);
    check(0x7F7D_E420, n, RN, u128::from(3.0f64.to_bits()), 0);
}

#[test]
fn scalar_fcvtzs_s_converts_lane_0_and_zeroes_the_rest() {
    // fcvtzs s0, s1, #3
    let n = fs([-2.5, 1.0, 1.0, 1.0]);
    check(0x5F3D_FC20, n, RN, u128::from(-20i32 as u32), 0);
}

#[test]
fn scalar_fcvtzu_d_converts_lane_0_and_zeroes_the_rest() {
    // fcvtzu d0, d1, #3
    check(0x7F7D_FC20, fd([1.5, 99.0]), RN, 12, 0);
}

#[test]
fn scalar_fcvtzs_d_from_the_alpine_kernel_executes() {
    // fcvtzs d16, d3, #10
    let mut a = Aarch64ArchState::new();
    a.v[16] = JUNK;
    a.v[3] = fd([-1.5, 7.0]);
    run(&mut a, 0x5F76_FC70);
    assert_eq!((a.v[16], a.fpsr), (u128::from(-1536i64 as u64), 0));
}

// ── fbits range ─────────────────────────────────────────────────────────────

#[test]
fn fcvtzs_4s_with_32_fraction_bits_scales_by_two_to_32() {
    // fcvtzs v0.4s, v1.4s, #32
    let n = fs([0.25, -0.5, 0.5, 2f32.powi(-32)]);
    let want = s4([0x4000_0000, 0x8000_0000, 0x7FFF_FFFF, 1]);
    check(0x4F20_FC20, n, RN, want, IOC);
}

#[test]
fn scvtf_d_with_64_fraction_bits_scales_by_two_to_minus_64() {
    // scvtf d0, d1, #64
    check(0x5F40_E420, 1 << 62, RN, u128::from(0.25f64.to_bits()), 0);
}

#[test]
fn one_fraction_bit_halves_and_doubles() {
    // scvtf v0.4s, v1.4s, #1
    let n = s4([3, -3i32 as u32, 0, 1]);
    check(0x4F3F_E420, n, RN, fs([1.5, -1.5, 0.0, 0.5]), 0);
    // fcvtzs d0, d1, #1
    check(0x5F7F_FC20, fd([2.75, 0.0]), RN, 5, IXC);
}

// ── FPCR and special values ─────────────────────────────────────────────────

#[test]
fn scvtf_rounds_as_fpcr_rmode_says() {
    // scvtf s0, s1, #1 of 2^24 + 1.
    let n = (1 << 24) + 1;
    let down = u128::from(8_388_608.0f32.to_bits());
    let up = u128::from(8_388_609.0f32.to_bits());
    check(0x5F3F_E420, n, RN, down, IXC);
    check(0x5F3F_E420, n, RP, up, IXC);
}

#[test]
fn fcvtzs_rounds_toward_zero_whatever_fpcr_rmode_says() {
    // fcvtzs s0, s1, #1: 1.75 * 2 = 3.5.
    check(0x5F3F_FC20, u128::from(1.75f32.to_bits()), RP, 3, IXC);
}

#[test]
fn fcvtzs_flushes_a_subnormal_input_under_fz() {
    // fcvtzs s0, s1, #3
    check(0x5F3D_FC20, 1, FZ, 0, IDC);
    check(0x5F3D_FC20, 1, RN, 0, IXC);
}

#[test]
fn fcvtzs_of_a_nan_gives_zero_and_invalid_operation() {
    // fcvtzs s0, s1, #3
    check(0x5F3D_FC20, 0x7FC0_1234, RN, 0, IOC);
}

// ── Must stay refused ───────────────────────────────────────────────────────

#[test]
fn half_precision_vector_forms_stay_refused() {
    refused(0x4F1D_E420); // scvtf v0.8h, v1.8h, #3
    refused(0x2F1D_FC20); // fcvtzu v0.4h, v1.4h, #3
}

#[test]
fn half_precision_scalar_forms_stay_refused() {
    refused(0x5F1D_E420); // scvtf h0, h1, #3
    refused(0x5F1D_FC20); // fcvtzs h0, h1, #3
}

#[test]
fn a_d_lane_with_q_0_is_reserved() {
    refused(0x2F7D_E420); // ucvtf v0.2d with Q cleared
    refused(0x0F7D_FC20); // fcvtzs v0.2d with Q cleared
}

#[test]
fn byte_sized_immh_is_reserved() {
    refused(0x4F0D_E420); // immh = 0001, vector
    refused(0x5F0D_FC20); // immh = 0001, scalar
}

// ── Neighbouring shift rows ─────────────────────────────────────────────────

#[test]
fn neighbouring_shift_by_immediate_rows_still_shift() {
    // sshr d0, d1, #3
    let n = d2([-16i64 as u64, 5]);
    check(0x5F7D_0420, n, RN, u128::from(-2i64 as u64), 0);
    // ushr v0.4s, v1.4s, #3
    let n = s4([8, 16, 0x8000_0000, 7]);
    check(0x6F3D_0420, n, RN, s4([1, 2, 0x1000_0000, 0]), 0);
}
