//! FPCR rounding mode and flush-to-zero, issue #182 (third slice of #39).
//!
//! Scalar FP arithmetic runs on host `f32`/`f64` operators, which always round
//! to nearest even and keep subnormals. `FPCR.RMode` was read only by
//! FRINTX/FRINTI, and `FPCR.FZ` by nothing, so a guest that set round toward
//! +inf, -inf or zero, or flush-to-zero, still got round-to-nearest results
//! with subnormals.
//!
//! Every expected value below comes from the Arm pseudocode, not from helm
//! (cross-checked with an exact rational model of `FPRoundBase`):
//! - `FPRoundBase`: RP rounds the magnitude up for a positive value, RM for a
//!   negative one, RZ never; RN is nearest, ties to even. On overflow RN gives
//!   infinity, RZ the largest finite value, RP infinity for a positive and
//!   -max for a negative value, RM the reverse; OFC and IXC either way. The
//!   overflow test is on the rounded exponent, so under RZ a value just below
//!   2^1024 rounds to max without OFC.
//! - `FPAdd`/`FPMulAdd`: an exact zero result from operands that are not both
//!   zeros of the same sign is -0 under RM and +0 otherwise.
//! - FNMUL is `FPNeg(FPMul(..))`: the product is rounded, then negated.
//! - `FPUnpack` with `FPCR.FZ = 1` reads a subnormal operand as a zero of the
//!   same sign and raises Input Denormal (IDC, FPSR bit 7).
//! - `FPRoundBase` with `FPCR.FZ = 1` flushes a result whose exact value is
//!   below the smallest normal (tininess before rounding) to a zero of the
//!   same sign, raising Underflow (UFC) but not Inexact, even when the tiny
//!   value is exactly representable.
use super::harness::*;

// Instruction encodings (assembled with llvm-mc). d0/s0/x0 = result,
// d1/s1/x1 = first operand, d2/s2 = second, d3/s3 = addend.
const FADD_D: u32 = 0x1E62_2820;
const FSUB_D: u32 = 0x1E62_3820;
const FMUL_D: u32 = 0x1E62_0820;
const FDIV_D: u32 = 0x1E62_1820;
const FNMUL_D: u32 = 0x1E62_8820;
const FSQRT_D: u32 = 0x1E61_C020;
const FMADD_D: u32 = 0x1F42_0C20;
const FMAX_D: u32 = 0x1E62_4820;
const FCMP_D: u32 = 0x1E62_2020;
const FCVT_S_FROM_D: u32 = 0x1E62_4020;
const FCVT_D_FROM_S: u32 = 0x1E22_C020;
const FRINTX_D: u32 = 0x1E67_4020;
const FCVTZS_X_D: u32 = 0x9E78_0020;
const SCVTF_D_X: u32 = 0x9E62_0020;
const UCVTF_S_X: u32 = 0x9E23_0020;
const SCVTF_S_X_FBITS8: u32 = 0x9E02_E020;
const SCVTF_D_D: u32 = 0x5E61_D820;
const FABD_D: u32 = 0x7EE2_D420;
const FADD_S: u32 = 0x1E22_2820;
const FMUL_S: u32 = 0x1E22_0820;
const FDIV_S: u32 = 0x1E22_1820;
const FSQRT_S: u32 = 0x1E21_C020;
const FMADD_S: u32 = 0x1F02_0C20;

// FPCR.RMode (bits 23:22) and FPCR.FZ (bit 24).
const RN: u32 = 0;
const RP: u32 = 1 << 22;
const RM: u32 = 2 << 22;
const RZ: u32 = 3 << 22;
const FZ: u32 = 1 << 24;
const MODES: [(u32, &str); 4] = [(RN, "RN"), (RP, "RP"), (RM, "RM"), (RZ, "RZ")];

// FPSR cumulative exception bits.
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;
const DZC: u32 = 1 << 1;
const NONE: u32 = 0;

// Double-precision operands.
const ONE: u64 = 0x3FF0_0000_0000_0000;
const TWO: u64 = 0x4000_0000_0000_0000;
const THREE: u64 = 0x4008_0000_0000_0000;
const FOUR: u64 = 0x4010_0000_0000_0000;
const TEN: u64 = 0x4024_0000_0000_0000;
const HALF: u64 = 0x3FE0_0000_0000_0000;
const MINUS_HALF: u64 = 0xBFE0_0000_0000_0000;
const ONE_AND_HALF: u64 = 0x3FF8_0000_0000_0000;
const MINUS_ONE: u64 = 0xBFF0_0000_0000_0000;
/// 1 + 2^-52.
const ONE_ULP_UP: u64 = 0x3FF0_0000_0000_0001;
/// 1 + 2^-51.
const ONE_2ULP_UP: u64 = 0x3FF0_0000_0000_0002;
/// 1 + 3 * 2^-52.
const ONE_3ULP_UP: u64 = 0x3FF0_0000_0000_0003;
/// 1 - 2^-53.
const BELOW_ONE: u64 = 0x3FEF_FFFF_FFFF_FFFF;
/// 3 * 2^-54: three quarters of an ulp of 1.0.
const THREE_QUARTER_ULP: u64 = 0x3CA8_0000_0000_0000;
const MINUS_THREE_QUARTER_ULP: u64 = 0xBCA8_0000_0000_0000;
/// 2^-60: far below half an ulp of 1.0.
const P2_M60: u64 = 0x3C30_0000_0000_0000;
/// The double nearest 0.1 (rounded up) and the one below it.
const TENTH_UP: u64 = 0x3FB9_9999_9999_999A;
const TENTH_DOWN: u64 = 0x3FB9_9999_9999_9999;
/// 0.1 * 3 is exactly halfway between these two doubles.
const P3_DOWN: u64 = 0x3FD3_3333_3333_3333;
const P3_UP: u64 = 0x3FD3_3333_3333_3334;
/// sqrt(2) rounded to nearest (above sqrt(2)) and the double below.
const SQRT2_UP: u64 = 0x3FF6_A09E_667F_3BCD;
const SQRT2_DOWN: u64 = 0x3FF6_A09E_667F_3BCC;
const MAX: u64 = 0x7FEF_FFFF_FFFF_FFFF;
const MINUS_MAX: u64 = 0xFFEF_FFFF_FFFF_FFFF;
/// 2^970, exactly half an ulp of MAX; 2^969, a quarter.
const P2_970: u64 = 0x7C90_0000_0000_0000;
const P2_969: u64 = 0x7C80_0000_0000_0000;
/// 2^1000.
const P2_1000: u64 = 0x7E70_0000_0000_0000;
const MIN_NORMAL: u64 = 0x0010_0000_0000_0000;
/// 1.5 * 2^-1022.
const MIN_NORMAL_AND_HALF: u64 = 0x0018_0000_0000_0000;
/// 2^-1023, a subnormal.
const HALF_MIN_NORMAL: u64 = 0x0008_0000_0000_0000;
const MINUS_HALF_MIN_NORMAL: u64 = 0x8008_0000_0000_0000;
const MIN_SUBNORMAL: u64 = 0x1;
const PZERO: u64 = 0;
const NZERO: u64 = 0x8000_0000_0000_0000;
const PINF: u64 = 0x7FF0_0000_0000_0000;
const NINF: u64 = 0xFFF0_0000_0000_0000;
/// 2^53 and 2^53 + 2.
const P2_53: u64 = 0x4340_0000_0000_0000;
const P2_53_PLUS_2: u64 = 0x4340_0000_0000_0001;
const M2_53: u64 = 0xC340_0000_0000_0000;
const M2_53_MINUS_2: u64 = 0xC340_0000_0000_0001;
/// 2^-130, a normal double whose S value is the subnormal 0x0008_0000.
const P2_M130: u64 = 0x37D0_0000_0000_0000;
/// 2^-149, the S smallest subnormal, as a double.
const P2_M149: u64 = 0x36A0_0000_0000_0000;

// Single-precision operands.
const ONE_S: u32 = 0x3F80_0000;
const TWO_S: u32 = 0x4000_0000;
const TEN_S: u32 = 0x4120_0000;
const MINUS_ONE_S: u32 = 0xBF80_0000;
const ONE_ULP_UP_S: u32 = 0x3F80_0001;
const ONE_2ULP_UP_S: u32 = 0x3F80_0002;
const ONE_3ULP_UP_S: u32 = 0x3F80_0003;
const TENTH_UP_S: u32 = 0x3DCC_CCCD;
const TENTH_DOWN_S: u32 = 0x3DCC_CCCC;
const MINUS_TENTH_UP_S: u32 = 0xBDCC_CCCD;
const MINUS_TENTH_DOWN_S: u32 = 0xBDCC_CCCC;
/// sqrt(2) in S rounded to nearest (below sqrt(2)) and the value above.
const SQRT2_DOWN_S: u32 = 0x3FB5_04F3;
const SQRT2_UP_S: u32 = 0x3FB5_04F4;
const MAX_S: u32 = 0x7F7F_FFFF;
const PINF_S: u32 = 0x7F80_0000;
const PZERO_S: u32 = 0;
const MIN_SUBNORMAL_S: u32 = 0x1;
/// 2^-130 as an S subnormal.
const P2_M130_S: u32 = 0x0008_0000;
/// 2^24 and 2^24 + 2 as S; (2^24 and 2^24 + 2) / 256.
const P2_24_S: u32 = 0x4B80_0000;
const P2_24_PLUS_2_S: u32 = 0x4B80_0001;
const P2_16_S: u32 = 0x4780_0000;
const P2_16_PLUS_S: u32 = 0x4780_0001;

/// Run one instruction with FPCR = `fpcr` and FPSR clear.
/// Returns (V0 low 64 bits, X0, FPSR, NZCV).
fn run(insn: u32, fpcr: u32, v: [u64; 3], x1: u64) -> (u64, u64, u32, u32) {
    let (mut c, mut mem) = cpu_with_code(&[insn]);
    c.v[0] = 0xDEAD_BEEF_DEAD_BEEF_DEAD_BEEF_DEAD_BEEF;
    c.v[1] = u128::from(v[0]);
    c.v[2] = u128::from(v[1]);
    c.v[3] = u128::from(v[2]);
    c.write_x(0, 0xDEAD_BEEF_DEAD_BEEF);
    c.write_x(1, x1);
    c.fpcr = fpcr;
    c.fpsr = 0;
    step(&mut c, &mut mem).unwrap();
    (c.v[0] as u64, c.read_x(0), c.fpsr, c.nzcv)
}

/// A two-operand FP instruction on V1, V2: (V0, FPSR).
fn op2(insn: u32, fpcr: u32, n: u64, m: u64) -> (u64, u32) {
    let (v0, _, fpsr, _) = run(insn, fpcr, [n, m, 0], 0);
    (v0, fpsr)
}

/// A fused multiply-add V1 * V2 + V3: (V0, FPSR).
fn op3(insn: u32, fpcr: u32, n: u64, m: u64, a: u64) -> (u64, u32) {
    let (v0, _, fpsr, _) = run(insn, fpcr, [n, m, a], 0);
    (v0, fpsr)
}

/// An integer-to-float instruction on X1: (V0, FPSR).
fn from_int(insn: u32, fpcr: u32, x: u64) -> (u64, u32) {
    let (v0, _, fpsr, _) = run(insn, fpcr, [0, 0, 0], x);
    (v0, fpsr)
}

/// Check one result per rounding mode, in the order RN, RP, RM, RZ.
#[track_caller]
fn each_mode(what: &str, want: [(u64, u32); 4], got: impl Fn(u32) -> (u64, u32)) {
    for ((fpcr, name), (bits, flags)) in MODES.into_iter().zip(want) {
        let (b, f) = got(fpcr);
        assert_eq!(
            (b, f),
            (bits, flags),
            "{what} under {name}: got ({b:#x}, FPSR {f:#x}), want ({bits:#x}, FPSR {flags:#x})"
        );
    }
}

// ── Rounding modes: inexact results that differ by mode ─────────────────────

#[test]
fn fadd_rounds_by_fpcr_rmode_not_always_to_nearest() {
    // 1 + 3/4 ulp: nearest and +inf round up, -inf and zero truncate.
    each_mode(
        "FADD 1 + 0.75 ulp",
        [(ONE_ULP_UP, IXC), (ONE_ULP_UP, IXC), (ONE, IXC), (ONE, IXC)],
        |m| op2(FADD_D, m, ONE, THREE_QUARTER_ULP),
    );
    // The negative mirror: +inf and zero truncate the magnitude.
    each_mode(
        "FADD -1 - 0.75 ulp",
        [
            (ONE_ULP_UP | NZERO, IXC),
            (MINUS_ONE, IXC),
            (ONE_ULP_UP | NZERO, IXC),
            (MINUS_ONE, IXC),
        ],
        |m| op2(FADD_D, m, MINUS_ONE, MINUS_THREE_QUARTER_ULP),
    );
}

#[test]
fn fadd_of_an_exact_sum_is_the_same_in_every_mode() {
    each_mode("FADD 1 + 2", [(THREE, NONE); 4], |m| {
        op2(FADD_D, m, ONE, TWO)
    });
}

#[test]
fn fsub_rounds_toward_minus_inf_and_zero_below_one() {
    // 1 - 2^-60 lies between 1 - 2^-53 and 1.
    each_mode(
        "FSUB 1 - 2^-60",
        [(ONE, IXC), (ONE, IXC), (BELOW_ONE, IXC), (BELOW_ONE, IXC)],
        |m| op2(FSUB_D, m, ONE, P2_M60),
    );
}

#[test]
fn an_exact_zero_sum_is_minus_zero_only_under_rm() {
    // x - x and (+0) + (-0) are +0 except under round toward -inf.
    let want = [(PZERO, NONE), (PZERO, NONE), (NZERO, NONE), (PZERO, NONE)];
    each_mode("FSUB 1 - 1", want, |m| op2(FSUB_D, m, ONE, ONE));
    each_mode("FADD +0 + -0", want, |m| op2(FADD_D, m, PZERO, NZERO));
    // Two zeros of the same sign keep it in every mode.
    each_mode("FADD +0 + +0", [(PZERO, NONE); 4], |m| {
        op2(FADD_D, m, PZERO, PZERO)
    });
    each_mode("FADD -0 + -0", [(NZERO, NONE); 4], |m| {
        op2(FADD_D, m, NZERO, NZERO)
    });
}

#[test]
fn fmul_rounds_by_fpcr_rmode_including_a_tie() {
    // (1 + 2^-52)^2 = 1 + 2^-51 + 2^-104: only +inf rounds up.
    each_mode(
        "FMUL (1 + ulp)^2",
        [
            (ONE_2ULP_UP, IXC),
            (ONE_3ULP_UP, IXC),
            (ONE_2ULP_UP, IXC),
            (ONE_2ULP_UP, IXC),
        ],
        |m| op2(FMUL_D, m, ONE_ULP_UP, ONE_ULP_UP),
    );
    // 0.1 * 3 is exactly halfway: nearest goes to the even neighbour (up).
    each_mode(
        "FMUL 0.1 * 3",
        [(P3_UP, IXC), (P3_UP, IXC), (P3_DOWN, IXC), (P3_DOWN, IXC)],
        |m| op2(FMUL_D, m, TENTH_UP, THREE),
    );
}

#[test]
fn fnmul_rounds_the_product_before_negating_it() {
    // FPNeg(FPMul): under RP the product rounds up, then the sign flips.
    each_mode(
        "FNMUL (1 + ulp)^2",
        [
            (ONE_2ULP_UP | NZERO, IXC),
            (ONE_3ULP_UP | NZERO, IXC),
            (ONE_2ULP_UP | NZERO, IXC),
            (ONE_2ULP_UP | NZERO, IXC),
        ],
        |m| op2(FNMUL_D, m, ONE_ULP_UP, ONE_ULP_UP),
    );
}

#[test]
fn fdiv_rounds_by_fpcr_rmode() {
    each_mode(
        "FDIV 1 / 10",
        [
            (TENTH_UP, IXC),
            (TENTH_UP, IXC),
            (TENTH_DOWN, IXC),
            (TENTH_DOWN, IXC),
        ],
        |m| op2(FDIV_D, m, ONE, TEN),
    );
    each_mode(
        "FDIV -1 / 10",
        [
            (TENTH_UP | NZERO, IXC),
            (TENTH_DOWN | NZERO, IXC),
            (TENTH_UP | NZERO, IXC),
            (TENTH_DOWN | NZERO, IXC),
        ],
        |m| op2(FDIV_D, m, MINUS_ONE, TEN),
    );
    each_mode("FDIV 3 / 2 (exact)", [(ONE_AND_HALF, NONE); 4], |m| {
        op2(FDIV_D, m, THREE, TWO)
    });
}

#[test]
fn fsqrt_rounds_by_fpcr_rmode() {
    each_mode(
        "FSQRT 2",
        [
            (SQRT2_UP, IXC),
            (SQRT2_UP, IXC),
            (SQRT2_DOWN, IXC),
            (SQRT2_DOWN, IXC),
        ],
        |m| op2(FSQRT_D, m, TWO, 0),
    );
    each_mode("FSQRT 4", [(TWO, NONE); 4], |m| op2(FSQRT_D, m, FOUR, 0));
}

#[test]
fn fmadd_rounds_its_single_rounding_by_fpcr_rmode() {
    each_mode(
        "FMADD 1 * 1 + 0.75 ulp",
        [(ONE_ULP_UP, IXC), (ONE_ULP_UP, IXC), (ONE, IXC), (ONE, IXC)],
        |m| op3(FMADD_D, m, ONE, ONE, THREE_QUARTER_ULP),
    );
    each_mode(
        "FMADD -1 * 1 - 0.75 ulp",
        [
            (ONE_ULP_UP | NZERO, IXC),
            (MINUS_ONE, IXC),
            (ONE_ULP_UP | NZERO, IXC),
            (MINUS_ONE, IXC),
        ],
        |m| op3(FMADD_D, m, MINUS_ONE, ONE, MINUS_THREE_QUARTER_ULP),
    );
}

#[test]
fn fmadd_exact_zero_is_minus_zero_only_under_rm() {
    each_mode(
        "FMADD 1 * 1 - 1",
        [(PZERO, NONE), (PZERO, NONE), (NZERO, NONE), (PZERO, NONE)],
        |m| op3(FMADD_D, m, ONE, ONE, MINUS_ONE),
    );
    // A +0 product plus a +0 addend stays +0 in every mode.
    each_mode("FMADD +0 * 1 + +0", [(PZERO, NONE); 4], |m| {
        op3(FMADD_D, m, PZERO, ONE, PZERO)
    });
}

#[test]
fn fabd_rounds_the_subtraction_by_fpcr_rmode() {
    // |1 - (-2^-60)| = 1 + 2^-60.
    each_mode(
        "FABD 1, -2^-60",
        [(ONE, IXC), (ONE_ULP_UP, IXC), (ONE, IXC), (ONE, IXC)],
        |m| op2(FABD_D, m, ONE, P2_M60 | NZERO),
    );
}

#[test]
fn single_precision_arithmetic_rounds_by_fpcr_rmode() {
    let s = |x: u32| u64::from(x);
    each_mode(
        "FDIV S 1 / 10",
        [
            (s(TENTH_UP_S), IXC),
            (s(TENTH_UP_S), IXC),
            (s(TENTH_DOWN_S), IXC),
            (s(TENTH_DOWN_S), IXC),
        ],
        |m| op2(FDIV_S, m, s(ONE_S), s(TEN_S)),
    );
    each_mode(
        "FDIV S -1 / 10",
        [
            (s(MINUS_TENTH_UP_S), IXC),
            (s(MINUS_TENTH_DOWN_S), IXC),
            (s(MINUS_TENTH_UP_S), IXC),
            (s(MINUS_TENTH_DOWN_S), IXC),
        ],
        |m| op2(FDIV_S, m, s(MINUS_ONE_S), s(TEN_S)),
    );
    let square = [
        (s(ONE_2ULP_UP_S), IXC),
        (s(ONE_3ULP_UP_S), IXC),
        (s(ONE_2ULP_UP_S), IXC),
        (s(ONE_2ULP_UP_S), IXC),
    ];
    each_mode("FMUL S (1 + ulp)^2", square, |m| {
        op2(FMUL_S, m, s(ONE_ULP_UP_S), s(ONE_ULP_UP_S))
    });
    each_mode("FMADD S (1 + ulp)^2 + 0", square, |m| {
        op3(FMADD_S, m, s(ONE_ULP_UP_S), s(ONE_ULP_UP_S), s(PZERO_S))
    });
    each_mode(
        "FSQRT S 2",
        [
            (s(SQRT2_DOWN_S), IXC),
            (s(SQRT2_UP_S), IXC),
            (s(SQRT2_DOWN_S), IXC),
            (s(SQRT2_DOWN_S), IXC),
        ],
        |m| op2(FSQRT_S, m, s(TWO_S), 0),
    );
    each_mode("FADD S 1 + 1", [(s(TWO_S), NONE); 4], |m| {
        op2(FADD_S, m, s(ONE_S), s(ONE_S))
    });
}

#[test]
fn fcvt_double_to_single_rounds_by_fpcr_rmode() {
    let s = |x: u32| u64::from(x);
    each_mode(
        "FCVT S, 0.1",
        [
            (s(TENTH_UP_S), IXC),
            (s(TENTH_UP_S), IXC),
            (s(TENTH_DOWN_S), IXC),
            (s(TENTH_DOWN_S), IXC),
        ],
        |m| op2(FCVT_S_FROM_D, m, TENTH_UP, 0),
    );
}

#[test]
fn scvtf_and_ucvtf_round_by_fpcr_rmode() {
    let s = |x: u32| u64::from(x);
    // 2^53 + 1 is halfway between 2^53 and 2^53 + 2; nearest picks 2^53.
    each_mode(
        "SCVTF D, 2^53 + 1",
        [
            (P2_53, IXC),
            (P2_53_PLUS_2, IXC),
            (P2_53, IXC),
            (P2_53, IXC),
        ],
        |m| from_int(SCVTF_D_X, m, (1 << 53) + 1),
    );
    each_mode(
        "SCVTF D, -(2^53 + 1)",
        [
            (M2_53, IXC),
            (M2_53, IXC),
            (M2_53_MINUS_2, IXC),
            (M2_53, IXC),
        ],
        |m| from_int(SCVTF_D_X, m, (-((1i64 << 53) + 1)) as u64),
    );
    each_mode(
        "UCVTF S, 2^24 + 1",
        [
            (s(P2_24_S), IXC),
            (s(P2_24_PLUS_2_S), IXC),
            (s(P2_24_S), IXC),
            (s(P2_24_S), IXC),
        ],
        |m| from_int(UCVTF_S_X, m, (1 << 24) + 1),
    );
    each_mode(
        "SCVTF S, (2^24 + 1), #8",
        [
            (s(P2_16_S), IXC),
            (s(P2_16_PLUS_S), IXC),
            (s(P2_16_S), IXC),
            (s(P2_16_S), IXC),
        ],
        |m| from_int(SCVTF_S_X_FBITS8, m, (1 << 24) + 1),
    );
    // The scalar AdvSIMD form takes the integer from a D register.
    each_mode(
        "SCVTF Dd, Dn, 2^53 + 1",
        [
            (P2_53, IXC),
            (P2_53_PLUS_2, IXC),
            (P2_53, IXC),
            (P2_53, IXC),
        ],
        |m| op2(SCVTF_D_D, m, (1 << 53) + 1, 0),
    );
    each_mode("SCVTF D, 3", [(THREE, NONE); 4], |m| {
        from_int(SCVTF_D_X, m, 3)
    });
}

// ── Overflow under directed rounding ────────────────────────────────────────

#[test]
fn overflow_gives_infinity_or_max_by_rounding_mode() {
    each_mode(
        "FADD MAX + MAX",
        [
            (PINF, OFC | IXC),
            (PINF, OFC | IXC),
            (MAX, OFC | IXC),
            (MAX, OFC | IXC),
        ],
        |m| op2(FADD_D, m, MAX, MAX),
    );
    each_mode(
        "FADD -MAX + -MAX",
        [
            (NINF, OFC | IXC),
            (MINUS_MAX, OFC | IXC),
            (NINF, OFC | IXC),
            (MINUS_MAX, OFC | IXC),
        ],
        |m| op2(FADD_D, m, MINUS_MAX, MINUS_MAX),
    );
    each_mode(
        "FMUL MAX * 2",
        [
            (PINF, OFC | IXC),
            (PINF, OFC | IXC),
            (MAX, OFC | IXC),
            (MAX, OFC | IXC),
        ],
        |m| op2(FMUL_D, m, MAX, TWO),
    );
    let s = |x: u32| u64::from(x);
    each_mode(
        "FMUL S MAX * 2",
        [
            (s(PINF_S), OFC | IXC),
            (s(PINF_S), OFC | IXC),
            (s(MAX_S), OFC | IXC),
            (s(MAX_S), OFC | IXC),
        ],
        |m| op2(FMUL_S, m, s(MAX_S), s(TWO_S)),
    );
}

#[test]
fn a_value_just_below_two_to_the_1024_is_not_an_overflow_under_rz() {
    // MAX + 2^970 = 2^1024 - 2^970: nearest ties to 2^1024 and overflows;
    // truncation gives MAX with no overflow.
    each_mode(
        "FADD MAX + 2^970",
        [(PINF, OFC | IXC), (PINF, OFC | IXC), (MAX, IXC), (MAX, IXC)],
        |m| op2(FADD_D, m, MAX, P2_970),
    );
    // MAX + 2^969 rounds to MAX under nearest, but up to infinity under RP.
    each_mode(
        "FADD MAX + 2^969",
        [(MAX, IXC), (PINF, OFC | IXC), (MAX, IXC), (MAX, IXC)],
        |m| op2(FADD_D, m, MAX, P2_969),
    );
}

// ── Subnormal results ───────────────────────────────────────────────────────

#[test]
fn subnormal_results_round_by_fpcr_rmode() {
    // 2^-1075 is halfway between 0 and the smallest subnormal.
    each_mode(
        "FMUL 2^-1074 * 0.5",
        [
            (PZERO, UFC | IXC),
            (MIN_SUBNORMAL, UFC | IXC),
            (PZERO, UFC | IXC),
            (PZERO, UFC | IXC),
        ],
        |m| op2(FMUL_D, m, MIN_SUBNORMAL, HALF),
    );
    each_mode(
        "FMUL 2^-1074 * -0.5",
        [
            (NZERO, UFC | IXC),
            (NZERO, UFC | IXC),
            (MIN_SUBNORMAL | NZERO, UFC | IXC),
            (NZERO, UFC | IXC),
        ],
        |m| op2(FMUL_D, m, MIN_SUBNORMAL, MINUS_HALF),
    );
    each_mode(
        "FMUL 2^-1074 * 1.5",
        [
            (2, UFC | IXC),
            (2, UFC | IXC),
            (1, UFC | IXC),
            (1, UFC | IXC),
        ],
        |m| op2(FMUL_D, m, MIN_SUBNORMAL, ONE_AND_HALF),
    );
}

// ── Flush-to-zero ───────────────────────────────────────────────────────────

#[test]
fn fz_flushes_a_subnormal_input_and_raises_idc() {
    // FZ = 1: 2^-1023 reads as +0, so 1 + 0 is exact.
    assert_eq!(op2(FADD_D, FZ, ONE, HALF_MIN_NORMAL), (ONE, IDC));
    // FZ = 0: 1 + 2^-1023 is inexact and raises no IDC.
    assert_eq!(op2(FADD_D, RN, ONE, HALF_MIN_NORMAL), (ONE, IXC));
    // A flushed input keeps its sign.
    assert_eq!(
        op2(FADD_D, FZ, MINUS_HALF_MIN_NORMAL, MINUS_HALF_MIN_NORMAL),
        (NZERO, IDC)
    );
    // 2^-1023 * 2^1000 is the exact 2^-23 without FZ and +0 with it.
    assert_eq!(op2(FMUL_D, FZ, HALF_MIN_NORMAL, P2_1000), (PZERO, IDC));
    assert_eq!(
        op2(FMUL_D, RN, HALF_MIN_NORMAL, P2_1000),
        (0x3E80_0000_0000_0000, NONE)
    );
    // 1 / (flushed 2^-1023) divides by zero.
    assert_eq!(op2(FDIV_D, FZ, ONE, HALF_MIN_NORMAL), (PINF, DZC | IDC));
    assert_eq!(
        op2(FDIV_D, RN, ONE, HALF_MIN_NORMAL),
        (0x7FE0_0000_0000_0000, NONE)
    );
    assert_eq!(op2(FSQRT_D, FZ, HALF_MIN_NORMAL, 0), (PZERO, IDC));
    assert_eq!(op3(FMADD_D, FZ, ONE, ONE, HALF_MIN_NORMAL), (ONE, IDC));
}

#[test]
fn fz_flushes_a_tiny_result_raising_ufc_not_ixc() {
    // 1.5 * 2^-1022 - 2^-1022 = 2^-1023 exactly: a subnormal without FZ, +0
    // with UFC under FZ even though it is exact.
    assert_eq!(
        op2(FSUB_D, RN, MIN_NORMAL_AND_HALF, MIN_NORMAL),
        (HALF_MIN_NORMAL, NONE)
    );
    assert_eq!(
        op2(FSUB_D, FZ, MIN_NORMAL_AND_HALF, MIN_NORMAL),
        (PZERO, UFC)
    );
    // 2^-1022 * (1 - 2^-53) is below the smallest normal before rounding:
    // nearest rounds it up to 2^-1022 (UFC|IXC); FZ flushes it (UFC only).
    assert_eq!(
        op2(FMUL_D, RN, MIN_NORMAL, BELOW_ONE),
        (MIN_NORMAL, UFC | IXC)
    );
    assert_eq!(op2(FMUL_D, FZ, MIN_NORMAL, BELOW_ONE), (PZERO, UFC));
    // A result of exactly the smallest normal is not flushed.
    assert_eq!(op2(FMUL_D, FZ, MIN_NORMAL, ONE), (MIN_NORMAL, NONE));
    // A negative tiny result flushes to -0, in a directed mode too.
    assert_eq!(
        op2(FSUB_D, FZ | RP, MIN_NORMAL, MIN_NORMAL_AND_HALF),
        (NZERO, UFC)
    );
}

#[test]
fn fz_applies_to_compares_max_conversions_and_rounding() {
    // FCMP: with FZ, 2^-1023 equals +0 (Z and C); without, it is greater (C).
    let (_, _, fpsr, nzcv) = run(FCMP_D, FZ, [HALF_MIN_NORMAL, PZERO, 0], 0);
    assert_eq!((nzcv, fpsr), (0x6000_0000, IDC));
    let (_, _, fpsr, nzcv) = run(FCMP_D, RN, [HALF_MIN_NORMAL, PZERO, 0], 0);
    assert_eq!((nzcv, fpsr), (0x2000_0000, NONE));
    // FMAX: both read as zeros, and of +0 and -0 the max is +0.
    assert_eq!(op2(FMAX_D, FZ, HALF_MIN_NORMAL, NZERO), (PZERO, IDC));
    assert_eq!(
        op2(FMAX_D, RN, HALF_MIN_NORMAL, NZERO),
        (HALF_MIN_NORMAL, NONE)
    );
    // FCVTZS: a flushed input converts exactly to 0.
    let (_, x0, fpsr, _) = run(FCVTZS_X_D, FZ, [HALF_MIN_NORMAL, 0, 0], 0);
    assert_eq!((x0, fpsr), (0, IDC));
    let (_, x0, fpsr, _) = run(FCVTZS_X_D, RN, [HALF_MIN_NORMAL, 0, 0], 0);
    assert_eq!((x0, fpsr), (0, IXC));
    // FRINTX: a flushed input is a zero, so it rounds exactly.
    assert_eq!(op2(FRINTX_D, FZ, HALF_MIN_NORMAL, 0), (PZERO, IDC));
    assert_eq!(op2(FRINTX_D, RN, HALF_MIN_NORMAL, 0), (PZERO, IXC));
    // FCVT D from S: the S smallest subnormal flushes; without FZ it is exact.
    let s = |x: u32| u64::from(x);
    assert_eq!(op2(FCVT_D_FROM_S, FZ, s(MIN_SUBNORMAL_S), 0), (PZERO, IDC));
    assert_eq!(
        op2(FCVT_D_FROM_S, RN, s(MIN_SUBNORMAL_S), 0),
        (P2_M149, NONE)
    );
    // FCVT S from D: an S-subnormal result flushes with UFC.
    assert_eq!(op2(FCVT_S_FROM_D, FZ, P2_M130, 0), (s(PZERO_S), UFC));
    assert_eq!(op2(FCVT_S_FROM_D, RN, P2_M130, 0), (s(P2_M130_S), NONE));
}
