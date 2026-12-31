//! The floating-point rows of the AdvSIMD vector three-same group on .2S, .4S
//! and .2D (issue #397).
//!
//! Every one of them was decoded to `SimdOther` and raised an illegal
//! instruction. Expected values are derived from the Arm ARM pseudocode
//! (`FPAdd`, `FPMul`, `FPMulX`, `FPDiv`, `FPMulAdd`, `FPMax`/`FPMin`/
//! `FPMaxNum`/`FPMinNum`, `FPCompareEQ`/`GE`/`GT`, `FPRecipStepFused`,
//! `FPRSqrtStepFused`), never from the simulator. Encodings were checked with
//! `llvm-mc -triple=aarch64 -show-encoding`. Unless a name says otherwise the
//! form is `<op> v0, v1, v2`.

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
const DZC: u32 = 1 << 1;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

// FPCR.
const RN: u32 = 0;
const RP: u32 = 0b01 << 22;
const RZ: u32 = 0b11 << 22;
const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;

// `.4s` encodings. `.2d` sets sz (bit 22); `.2s` clears Q (bit 30).
const FMAXNM: u32 = 0x4E22_C420;
const FMINNM: u32 = 0x4EA2_C420;
const FMLA: u32 = 0x4E22_CC20;
const FMLS: u32 = 0x4EA2_CC20;
const FADD: u32 = 0x4E22_D420;
const FSUB: u32 = 0x4EA2_D420;
const FMULX: u32 = 0x4E22_DC20;
const FCMEQ: u32 = 0x4E22_E420;
const FMAX: u32 = 0x4E22_F420;
const FMIN: u32 = 0x4EA2_F420;
const FRECPS: u32 = 0x4E22_FC20;
const FRSQRTS: u32 = 0x4EA2_FC20;
const FMAXNMP: u32 = 0x6E22_C420;
const FMINNMP: u32 = 0x6EA2_C420;
const FADDP: u32 = 0x6E22_D420;
const FABD: u32 = 0x6EA2_D420;
const FMUL: u32 = 0x6E22_DC20;
const FCMGE: u32 = 0x6E22_E420;
const FCMGT: u32 = 0x6EA2_E420;
const FACGE: u32 = 0x6E22_EC20;
const FACGT: u32 = 0x6EA2_EC20;
const FMAXP: u32 = 0x6E22_F420;
const FMINP: u32 = 0x6EA2_F420;
const FDIV: u32 = 0x6E22_FC20;

const SZ: u32 = 1 << 22;
const Q: u32 = 1 << 30;

/// What Vd holds before an instruction that must overwrite all of it.
const JUNK: u128 = 0xA5A5_A5A5_5A5A_5A5A_DEAD_BEEF_CAFE_F00D;

/// All ones in an S / D lane: a true compare.
const T32: u32 = u32::MAX;
const T64: u64 = u64::MAX;

const INF: u32 = 0x7F80_0000;
const NINF: u32 = 0xFF80_0000;
const DNAN: u32 = 0x7FC0_0000;
const QNAN: u32 = 0x7FC0_1234;
const SNAN: u32 = 0x7F80_0001;
/// The smallest positive subnormal.
const SUB: u32 = 0x0000_0001;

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

fn one(x: f32) -> u32 {
    x.to_bits()
}

/// Run `raw` with V0 = `d`, V1 = `n`, V2 = `m`. Returns (V0, FPSR).
fn exec(raw: u32, d: u128, n: u128, m: u128, fpcr: u32) -> (u128, u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = d;
    a.v[1] = n;
    a.v[2] = m;
    run(&mut a, raw);
    (a.v[0], a.fpsr)
}

#[track_caller]
fn check_d(raw: u32, d: u128, n: u128, m: u128, fpcr: u32, want: u128, flags: u32) {
    let (got, fpsr) = exec(raw, d, n, m, fpcr);
    assert_eq!(
        (got, fpsr),
        (want, flags),
        "{raw:#010x} n={n:#034x} m={m:#034x} FPCR {fpcr:#x}: got V0={got:#034x} \
         FPSR={fpsr:#x}, want {want:#034x} FPSR={flags:#x}"
    );
}

#[track_caller]
fn check(raw: u32, n: u128, m: u128, fpcr: u32, want: u128, flags: u32) {
    check_d(raw, JUNK, n, m, fpcr, want, flags);
}

// ── Every row, .4S and .2D, on exact values ─────────────────────────────────

const NS: [f32; 4] = [6.0, -2.0, 1.5, 8.0];
const MS: [f32; 4] = [2.0, 4.0, 1.5, -0.5];
const ND: [f64; 2] = [6.0, -2.0];
const MD: [f64; 2] = [2.0, 4.0];

/// One row per test, so that each refused row shows up by name.
macro_rules! arithmetic_row {
    ($name:ident, $op:ident, $s:expr, $d:expr) => {
        /// Was decoded to `SimdOther` and raised an illegal instruction.
        #[test]
        fn $name() {
            check($op, fs(NS), fs(MS), RN, fs($s), 0);
            check($op | SZ, fd(ND), fd(MD), RN, fd($d), 0);
        }
    };
}

arithmetic_row!(fadd_adds_each_lane, FADD, [8.0, 2.0, 3.0, 7.5], [8.0, 2.0]);
// 1.5 - 1.5 is +0 under round to nearest.
arithmetic_row!(
    fsub_subtracts_each_lane,
    FSUB,
    [4.0, -6.0, 0.0, 8.5],
    [4.0, -6.0]
);
arithmetic_row!(
    fmul_multiplies_each_lane,
    FMUL,
    [12.0, -8.0, 2.25, -4.0],
    [12.0, -8.0]
);
arithmetic_row!(
    fmulx_multiplies_ordinary_values,
    FMULX,
    [12.0, -8.0, 2.25, -4.0],
    [12.0, -8.0]
);
arithmetic_row!(
    fdiv_divides_each_lane,
    FDIV,
    [3.0, -0.5, 1.0, -16.0],
    [3.0, -0.5]
);
arithmetic_row!(
    fmax_takes_the_larger_of_each_lane,
    FMAX,
    [6.0, 4.0, 1.5, 8.0],
    [6.0, 4.0]
);
arithmetic_row!(
    fmin_takes_the_smaller_of_each_lane,
    FMIN,
    [2.0, -2.0, 1.5, -0.5],
    [2.0, -2.0]
);
arithmetic_row!(
    fmaxnm_takes_the_larger_of_each_lane,
    FMAXNM,
    [6.0, 4.0, 1.5, 8.0],
    [6.0, 4.0]
);
arithmetic_row!(
    fminnm_takes_the_smaller_of_each_lane,
    FMINNM,
    [2.0, -2.0, 1.5, -0.5],
    [2.0, -2.0]
);
arithmetic_row!(
    fabd_takes_the_absolute_difference,
    FABD,
    [4.0, 6.0, 0.0, 8.5],
    [4.0, 6.0]
);
// 2 - n*m.
arithmetic_row!(
    frecps_is_two_minus_the_product,
    FRECPS,
    [-10.0, 10.0, -0.25, 6.0],
    [-10.0, 10.0]
);
// (3 - n*m) / 2.
arithmetic_row!(
    frsqrts_is_three_minus_the_product_halved,
    FRSQRTS,
    [-4.5, 5.5, 0.375, 3.5],
    [-4.5, 5.5]
);

/// FMLA adds the product to Vd, FMLS subtracts it. Was refused as `SimdOther`.
#[test]
fn fmla_and_fmls_accumulate_into_vd() {
    let (ds, dd) = (fs([100.0, 10.0, 0.25, -1.0]), fd([100.0, 10.0]));
    let want = fs([112.0, 2.0, 2.5, -5.0]);
    check_d(FMLA, ds, fs(NS), fs(MS), RN, want, 0);
    check_d(FMLA | SZ, dd, fd(ND), fd(MD), RN, fd([112.0, 2.0]), 0);
    let want = fs([88.0, 18.0, -2.0, 3.0]);
    check_d(FMLS, ds, fs(NS), fs(MS), RN, want, 0);
    check_d(FMLS | SZ, dd, fd(ND), fd(MD), RN, fd([88.0, 18.0]), 0);
}

/// The compares write all ones or zero per lane. Were refused as `SimdOther`.
#[test]
fn compares_write_all_ones_or_zero_per_lane() {
    let (n, m) = (fs(NS), fs(MS));
    check(FCMEQ, n, m, RN, s4([0, 0, T32, 0]), 0);
    check(FCMGE, n, m, RN, s4([T32, 0, T32, T32]), 0);
    check(FCMGT, n, m, RN, s4([T32, 0, 0, T32]), 0);
    check(FACGE, n, m, RN, s4([T32, 0, T32, T32]), 0);
    check(FACGT, n, m, RN, s4([T32, 0, 0, T32]), 0);
    // Lane 0 equal, lane 1 less (in value and in magnitude).
    let (n, m) = (fd([1.5, -2.0]), fd([1.5, 4.0]));
    check(FCMEQ | SZ, n, m, RN, d2([T64, 0]), 0);
    check(FCMGE | SZ, n, m, RN, d2([T64, 0]), 0);
    check(FCMGT | SZ, n, m, RN, d2([0, 0]), 0);
    check(FACGE | SZ, n, m, RN, d2([T64, 0]), 0);
    check(FACGT | SZ, n, m, RN, d2([0, 0]), 0);
    let (n, m) = (fd(ND), fd(MD));
    check(FCMGT | SZ, n, m, RN, d2([T64, 0]), 0);
    check(FACGT | SZ, n, m, RN, d2([T64, 0]), 0);
}

/// The low half of a pairwise result comes from Vn's pairs, the high half
/// from Vm's. Was refused as `SimdOther`.
#[test]
fn pairwise_ops_take_vn_pairs_then_vm_pairs() {
    let (n, m) = (fs([6.0, -2.0, 1.5, 8.0]), fs([2.0, 4.0, 16.0, -0.5]));
    check(FADDP, n, m, RN, fs([4.0, 9.5, 6.0, 15.5]), 0);
    check(FMAXP, n, m, RN, fs([6.0, 8.0, 4.0, 16.0]), 0);
    check(FMINP, n, m, RN, fs([-2.0, 1.5, 2.0, -0.5]), 0);
    check(FMAXNMP, n, m, RN, fs([6.0, 8.0, 4.0, 16.0]), 0);
    check(FMINNMP, n, m, RN, fs([-2.0, 1.5, 2.0, -0.5]), 0);
    let (n, m) = (fd(ND), fd(MD));
    check(FADDP | SZ, n, m, RN, fd([4.0, 6.0]), 0);
    check(FMAXP | SZ, n, m, RN, fd([6.0, 4.0]), 0);
    check(FMINP | SZ, n, m, RN, fd([-2.0, 2.0]), 0);
    check(FMAXNMP | SZ, n, m, RN, fd([6.0, 4.0]), 0);
    check(FMINNMP | SZ, n, m, RN, fd([-2.0, 2.0]), 0);
}

/// `.2S` writes two lanes, zeroes bits 127:64, and neither reads nor raises
/// flags for the upper source lanes. Was refused as `SimdOther`.
#[test]
fn two_s_form_zeroes_the_upper_half_and_ignores_upper_source_lanes() {
    let n = s4([one(6.0), one(-2.0), SNAN, SNAN]);
    let m = s4([one(2.0), one(4.0), SNAN, SNAN]);
    let low = |a: f32, b: f32| s4([one(a), one(b), 0, 0]);
    check(FADD & !Q, n, m, RN, low(8.0, 2.0), 0);
    // Pairwise .2S: lane 0 from Vn's pair, lane 1 from Vm's.
    check(FADDP & !Q, n, m, RN, low(4.0, 6.0), 0);
    check(FCMGT & !Q, n, m, RN, s4([T32, 0, 0, 0]), 0);
    let d = s4([one(100.0), one(10.0), SNAN, SNAN]);
    check_d(FMLA & !Q, d, n, m, RN, low(112.0, 2.0), 0);
}

// ── NaNs, flags and FPCR ────────────────────────────────────────────────────

/// 1 + 2^-25 is inexact: RN keeps 1.0, RP steps up one ulp.
#[test]
fn fadd_raises_ixc_and_follows_the_rounding_mode() {
    let n = s4([one(1.0); 4]);
    let m = s4([0x3300_0000, 0, 0, 0]); // 2^-25
    check(FADD, n, m, RN, n, IXC);
    let want = s4([0x3F80_0001, one(1.0), one(1.0), one(1.0)]);
    check(FADD, n, m, RP, want, IXC);
}

/// A finite nonzero value over zero is an infinity with DZC.
#[test]
fn fdiv_by_zero_raises_dzc() {
    let want = s4([INF, one(1.0), one(1.0), one(1.0)]);
    let n = fs([1.0, 1.0, 1.0, 1.0]);
    let m = fs([0.0, 1.0, 1.0, 1.0]);
    check(FDIV, n, m, RN, want, DZC);
    let want = d2([0x7FF0_0000_0000_0000, 1.0f64.to_bits()]);
    check(FDIV | SZ, fd([1.0, 1.0]), fd([0.0, 1.0]), RN, want, DZC);
}

/// inf + -inf is the default NaN (sign clear, unlike the x86 one) with IOC.
#[test]
fn fadd_of_opposite_infinities_is_the_default_nan() {
    let n = s4([INF, 0, 0, 0]);
    let m = s4([NINF, 0, 0, 0]);
    check(FADD, n, m, RN, s4([DNAN, 0, 0, 0]), IOC);
}

/// A signalling NaN operand is quieted and raises IOC; a quiet one passes
/// through silently; FPCR.DN replaces both with the default NaN.
#[test]
fn fadd_quiets_signalling_nans_and_honours_dn() {
    let n = s4([SNAN, one(1.0), 0, 0]);
    let m = s4([one(1.0), QNAN, 0, 0]);
    check(FADD, n, m, RN, s4([SNAN | 0x0040_0000, QNAN, 0, 0]), IOC);
    check(FADD, n, m, DN, s4([DNAN, DNAN, 0, 0]), IOC);
    let n = s4([QNAN, 0, 0, 0]);
    check(FADD, n, 0, DN, s4([DNAN, 0, 0, 0]), 0);
}

/// Flags of different lanes accumulate: 1/3 is inexact (0x3EAAAAAB), 1/0 is a
/// divide by zero, 0/0 is invalid.
#[test]
fn flags_from_all_lanes_are_ored_together() {
    let n = fs([1.0, 1.0, 0.0, 4.0]);
    let m = fs([3.0, 0.0, 0.0, 2.0]);
    let want = s4([0x3EAA_AAAB, INF, DNAN, one(2.0)]);
    check(FDIV, n, m, RN, want, IOC | DZC | IXC);
}

/// `FPMulX`: zero times infinity is +-2.0 without IOC.
#[test]
fn fmulx_of_zero_and_infinity_is_two() {
    let n = s4([0, one(-0.0), INF, NINF]);
    let m = s4([INF, INF, one(-0.0), 0]);
    check(FMULX, n, m, RN, fs([2.0, -2.0, -2.0, -2.0]), 0);
    let inf = f64::INFINITY;
    let (n, m) = (fd([0.0, -inf]), fd([inf, -0.0]));
    check(FMULX | SZ, n, m, RN, fd([2.0, 2.0]), 0);
}

/// The neighbour of FMULX: FMUL of the same operands stays invalid.
#[test]
fn fmul_of_zero_and_infinity_is_the_default_nan() {
    let n = s4([0, one(-0.0), INF, NINF]);
    let m = s4([INF, INF, one(-0.0), 0]);
    check(FMUL, n, m, RN, s4([DNAN; 4]), IOC);
}

/// FMLA/FMLS round once. With n = m = 1 + 2^-12 the exact product is
/// 1 + 2^-11 + 2^-24; rounding it first would give 1 + 2^-11 and a zero sum.
/// D: the same with 2^-27, leaving 2^-54.
#[test]
fn fmla_and_fmls_round_only_once() {
    let n = s4([0x3F80_0800; 4]); // 1 + 2^-12
    let d = s4([0xBF80_1000; 4]); // -(1 + 2^-11)
    check_d(FMLA, d, n, n, RN, s4([0x3380_0000; 4]), 0);
    let d = s4([0x3F80_1000; 4]);
    check_d(FMLS, d, n, n, RN, s4([0xB380_0000; 4]), 0);
    let n = d2([0x3FF0_0000_0200_0000; 2]); // 1 + 2^-27
    let d = d2([0xBFF0_0000_0400_0000; 2]); // -(1 + 2^-26)
    check_d(FMLA | SZ, d, n, n, RN, d2([0x3C90_0000_0000_0000; 2]), 0);
}

/// Sources are read before Vd is written.
#[test]
fn destination_may_alias_the_sources() {
    let mut a = Aarch64ArchState::new();
    a.v[1] = fs([1.0, 2.0, 3.0, 4.0]);
    a.v[2] = fs([10.0, 20.0, 30.0, 40.0]);
    run(&mut a, 0x4E22_D421); // fadd v1.4s, v1.4s, v2.4s
    assert_eq!((a.v[1], a.fpsr), (fs([11.0, 22.0, 33.0, 44.0]), 0));

    a.v[0] = fs([2.0, 3.0, -1.0, 0.5]);
    run(&mut a, 0x4E20_CC00); // fmla v0.4s, v0.4s, v0.4s
    assert_eq!((a.v[0], a.fpsr), (fs([6.0, 12.0, 0.0, 0.75]), 0));

    a.v[0] = fs([1.0, 2.0, 3.0, 4.0]);
    a.v[1] = fs([5.0, 6.0, 7.0, 8.0]);
    run(&mut a, 0x6E20_D420); // faddp v0.4s, v1.4s, v0.4s
    assert_eq!((a.v[0], a.fpsr), (fs([11.0, 15.0, 3.0, 7.0]), 0));
}

/// FMAX propagates a quiet NaN; FMAXNM prefers the number.
#[test]
fn nm_forms_prefer_the_number_over_a_quiet_nan() {
    let n = s4([QNAN, one(1.0), QNAN, one(1.0)]);
    let m = s4([one(5.0), QNAN, one(5.0), QNAN]);
    check(FMAX, n, m, RN, s4([QNAN; 4]), 0);
    let want = s4([one(5.0), one(1.0), one(5.0), one(1.0)]);
    check(FMAXNM, n, m, RN, want, 0);
    check(FMINNM, n, m, RN, want, 0);
    // Pairwise: Vn's pairs give 1.0, Vm's give 5.0.
    let want = s4([one(1.0), one(1.0), one(5.0), one(5.0)]);
    check(FMAXNMP, n, m, RN, want, 0);
}

/// FCMEQ is quiet (IOC only for a signalling NaN); FCMGE, FCMGT, FACGE and
/// FACGT signal every NaN. An unordered lane is false.
#[test]
fn compares_with_nans_are_false_and_signal_by_kind() {
    let n = s4([QNAN, one(1.0), one(1.0), one(1.0)]);
    let m = fs([1.0, 1.0, 1.0, 1.0]);
    let want = s4([0, T32, T32, T32]);
    check(FCMEQ, n, m, RN, want, 0);
    check(FCMGE, n, m, RN, want, IOC);
    check(FCMGT, n, m, RN, 0, IOC);
    check(FACGE, n, m, RN, want, IOC);
    check(FACGT, n, m, RN, 0, IOC);
    let n = s4([SNAN, one(1.0), one(1.0), one(1.0)]);
    check(FCMEQ, n, m, RN, want, IOC);
}

/// FACGE/FACGT compare magnitudes, so the signs of negative operands do not
/// matter.
#[test]
fn absolute_compares_ignore_the_sign() {
    let n = fs([-3.0, -1.0, 2.0, -2.0]);
    let m = fs([-2.0, -4.0, -5.0, 2.0]);
    check(FACGT, n, m, RN, s4([T32, 0, 0, 0]), 0);
    check(FACGE, n, m, RN, s4([T32, 0, 0, T32]), 0);
    check(FCMGT, n, m, RN, s4([0, T32, T32, 0]), 0);
}

/// The step instructions define inf times zero (2.0 and 1.5), and otherwise
/// give an infinity of the sign of -n*m.
#[test]
fn recip_steps_handle_infinities_and_zero() {
    let n = s4([INF, one(-0.0), INF, NINF]);
    let m = s4([0, INF, one(2.0), one(3.0)]);
    check(FRECPS, n, m, RN, s4([one(2.0), one(2.0), NINF, INF]), 0);
    check(FRSQRTS, n, m, RN, s4([one(1.5), one(1.5), NINF, INF]), 0);
    let (n, m) = (fd([f64::INFINITY, 0.0]), fd([0.0, f64::INFINITY]));
    check(FRECPS | SZ, n, m, RN, fd([2.0, 2.0]), 0);
    check(FRSQRTS | SZ, n, m, RN, fd([1.5, 1.5]), 0);
}

/// `FPNeg(n)` happens before the NaN rules, so a NaN from Vn comes out with
/// its sign flipped.
#[test]
fn recip_steps_negate_a_nan_from_vn() {
    let n = s4([QNAN, one(1.0), 0, 0]);
    let m = s4([one(1.0), SNAN, 0, 0]);
    let quieted = SNAN | 0x0040_0000;
    let want = s4([QNAN | 0x8000_0000, quieted, one(2.0), one(2.0)]);
    check(FRECPS, n, m, RN, want, IOC);
    let want = s4([QNAN | 0x8000_0000, quieted, one(1.5), one(1.5)]);
    check(FRSQRTS, n, m, RN, want, IOC);
}

/// FRSQRTS halves after the fused sum without intermediate overflow or loss:
/// (3 + 2^128) / 2 rounds to 2^127, and 1.5 - 2^-299 rounds to 1.5 (RN) or to
/// the value below it (RZ).
#[test]
fn frsqrts_rounds_once_at_the_extremes() {
    let n = s4([0x5F80_0000; 4]); // 2^64
    let m = s4([0xDF80_0000; 4]); // -2^64
    check(FRSQRTS, n, m, RN, s4([0x7F00_0000; 4]), IXC);
    let tiny = s4([SUB; 4]);
    check(FRSQRTS, tiny, tiny, RN, s4([one(1.5); 4]), IXC);
    check(FRSQRTS, tiny, tiny, RZ, s4([0x3FBF_FFFF; 4]), IXC);
}

/// FPCR.FZ reads a subnormal operand as zero and raises IDC, in arithmetic,
/// compares, FMAX and the special cases of FMULX and FRECPS.
#[test]
fn flush_to_zero_flushes_subnormal_operands_with_idc() {
    let sub = s4([SUB; 4]);
    let ones = s4([one(1.0); 4]);
    check(FADD, sub, ones, FZ, ones, IDC);
    check(FCMEQ, sub, 0, FZ, s4([T32; 4]), IDC);
    check(FMAX, sub, s4([one(-1.0); 4]), FZ, 0, IDC);
    let inf = s4([INF; 4]);
    check(FMULX, sub, inf, FZ, s4([one(2.0); 4]), IDC);
    check(FRECPS, sub, inf, FZ, s4([one(2.0); 4]), IDC);
}

// ── Neighbours that stay refused ────────────────────────────────────────────

#[track_caller]
fn refused(raw: u32) {
    let mut a = Aarch64ArchState::new();
    let ok = decode(raw, 0).is_ok_and(|i| execute(&i, &mut a, &mut Mem, None).is_ok());
    assert!(!ok, "{raw:#010x} must be refused");
}

/// `sz` = 1 with Q = 0 (a `.1d` arrangement) is reserved.
#[test]
fn one_d_arrangement_stays_refused() {
    for op in [FADD, FMLA, FCMEQ, FADDP, FRSQRTS] {
        refused((op | SZ) & !Q);
    }
}

/// FEAT_FHM (#401), the FP16 group (#400) and unallocated rows stay refused.
#[test]
fn fhm_fp16_and_unallocated_rows_stay_refused() {
    refused(0x0E22_EC20); // fmlal v0.2s, v1.2h, v2.2h
    refused(0x0EA2_EC20); // fmlsl v0.2s, v1.2h, v2.2h
    refused(0x2E22_CC20); // fmlal2 v0.2s, v1.2h, v2.2h
    refused(0x2EA2_CC20); // fmlsl2 v0.2s, v1.2h, v2.2h
    refused(0x4E42_1420); // fadd v0.8h, v1.8h, v2.8h
    refused(FMULX | (1 << 23));
    refused(FCMEQ | (1 << 23));
    refused(FDIV | (1 << 23));
}
