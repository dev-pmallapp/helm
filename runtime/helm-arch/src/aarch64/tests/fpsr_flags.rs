//! FPSR cumulative exception flags, issue #181 (second slice of #39).
//!
//! No floating-point instruction set FPSR: `a.fpsr` was written only by
//! `MSR FPSR` and by the saturating integer ops' QC bit. The arithmetic ran on
//! host `f32`/`f64` operators, which report exceptions only through the host's
//! FP environment (MXCSR on x86), which Rust gives no ordered access to and
//! which would leak host state into the guest (design rule 8). So
//! `fetestexcept` in a guest always saw no exception.
//!
//! Every expected flag below comes from the Arm pseudocode, not from helm:
//! - `FPProcessNaN(s)`: a signalling NaN operand raises Invalid Operation (IOC);
//!   a quiet NaN raises nothing. An operation with no NaN operand whose result
//!   is the default NaN (inf - inf, 0 * inf, 0 / 0, sqrt of a negative, and
//!   `FPMulAdd`'s quiet-NaN addend with 0 * inf) raises IOC.
//! - `FPDiv`: a finite nonzero dividend over zero raises Divide by Zero (DZC).
//! - `FPRound`: tininess is detected **before rounding** (`biased_exp` comes
//!   from the unrounded exponent) and Underflow (UFC) is raised only when the
//!   result is also inexact (UFE is not implemented, so never trapped);
//!   Overflow (OFC) comes from the rounded exponent and always adds Inexact
//!   (IXC, `error = 1.0`); IXC whenever the rounding error is nonzero.
//! - `FPCompare`: IOC for a signalling NaN, or for any NaN when the compare
//!   signals NaNs (FCMPE, FCCMPE). FCCMP compares only when its condition holds.
//! - `FPToFixed`: IOC for a NaN or a value out of range (and then no IXC),
//!   otherwise IXC when rounding to an integer was inexact. `FPToFixedJS` the
//!   same, with infinity out of range.
//! - `FPRoundInt`: only FRINTX raises IXC.
//! - The flags are cumulative: an instruction only ORs bits in; `MSR FPSR`
//!   is the only thing that clears them.
use super::harness::*;

// Instruction encodings (assembled with llvm-mc). d0/s0/x0/w0 = result,
// d1/s1/x1 = first operand, d2/s2 = second, d3/s3 = addend.
const FADD_D: u32 = 0x1E62_2820;
const FSUB_D: u32 = 0x1E62_3820;
const FMUL_D: u32 = 0x1E62_0820;
const FDIV_D: u32 = 0x1E62_1820;
const FNMUL_D: u32 = 0x1E62_8820;
const FSQRT_D: u32 = 0x1E61_C020;
const FMADD_D: u32 = 0x1F42_0C20;
const FMAX_D: u32 = 0x1E62_4820;
const FMAXNM_D: u32 = 0x1E62_6820;
const FCMP_D: u32 = 0x1E62_2020;
const FCMPE_D: u32 = 0x1E62_2030;
const FCMP_D_ZERO: u32 = 0x1E60_2028;
const FCCMP_D_EQ: u32 = 0x1E62_0420;
const FCCMPE_D_EQ: u32 = 0x1E62_0430;
const FCVT_S_FROM_D: u32 = 0x1E62_4020;
const FCVT_D_FROM_S: u32 = 0x1E22_C020;
const FRINTX_D: u32 = 0x1E67_4020;
const FRINTN_D: u32 = 0x1E64_4020;
const FCVTZS_X_D: u32 = 0x9E78_0020;
const FCVTZU_W_D: u32 = 0x1E79_0020;
const FCVTNS_X_D: u32 = 0x9E60_0020;
const FCVTZS_X_D_FBITS4: u32 = 0x9E58_F020;
const SCVTF_D_X: u32 = 0x9E62_0020;
const UCVTF_S_X: u32 = 0x9E23_0020;
const SCVTF_S_X_FBITS8: u32 = 0x9E02_E020;
const FJCVTZS: u32 = 0x1E7E_0020;
const FABD_D: u32 = 0x7EE2_D420;
const FCVTZS_D_D: u32 = 0x5EE1_B820;
const SCVTF_D_D: u32 = 0x5E61_D820;
const FADD_S: u32 = 0x1E22_2820;
const FMUL_S: u32 = 0x1E22_0820;
const FDIV_S: u32 = 0x1E22_1820;
const FSQRT_S: u32 = 0x1E21_C020;
const FMADD_S: u32 = 0x1F02_0C20;
const MSR_FPSR_X5: u32 = 0xD51B_4425;
const MRS_X6_FPSR: u32 = 0xD53B_4426;

// FPSR cumulative exception bits.
const IOC: u32 = 1 << 0;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const NONE: u32 = 0;

// Double-precision operands.
const ONE: u64 = 0x3FF0_0000_0000_0000;
const TWO: u64 = 0x4000_0000_0000_0000;
const THREE: u64 = 0x4008_0000_0000_0000;
const FOUR: u64 = 0x4010_0000_0000_0000;
const HALF: u64 = 0x3FE0_0000_0000_0000;
const ONE_AND_HALF: u64 = 0x3FF8_0000_0000_0000;
const TWO_AND_HALF: u64 = 0x4004_0000_0000_0000;
const MINUS_ONE: u64 = 0xBFF0_0000_0000_0000;
const MINUS_HALF: u64 = 0xBFE0_0000_0000_0000;
/// 2^-60: far below half an ulp of 1.0.
const P2_M60: u64 = 0x3C30_0000_0000_0000;
/// 1 + 2^-52, one ulp above 1.0.
const ONE_ULP_UP: u64 = 0x3FF0_0000_0000_0001;
/// -(1 + 2^-51).
const MINUS_ONE_2ULP: u64 = 0xBFF0_0000_0000_0002;
/// 1 - 2^-53, the largest double below 1.0.
const BELOW_ONE: u64 = 0x3FEF_FFFF_FFFF_FFFF;
const MAX: u64 = 0x7FEF_FFFF_FFFF_FFFF;
const MINUS_MAX: u64 = 0xFFEF_FFFF_FFFF_FFFF;
/// 2^970: exactly half an ulp of MAX.
const P2_970: u64 = 0x7C90_0000_0000_0000;
/// 2^969: a quarter of an ulp of MAX.
const P2_969: u64 = 0x7C80_0000_0000_0000;
/// 2^-1022, the smallest normal.
const MIN_NORMAL: u64 = 0x0010_0000_0000_0000;
/// 2^-1022 - 2^-1074, the largest subnormal.
const MAX_SUBNORMAL: u64 = 0x000F_FFFF_FFFF_FFFF;
/// 2^-1023, a subnormal.
const HALF_MIN_NORMAL: u64 = 0x0008_0000_0000_0000;
/// 2^-1074, the smallest subnormal.
const MIN_SUBNORMAL: u64 = 0x1;
/// 2^-1073.
const TWO_MIN_SUBNORMAL: u64 = 0x2;
const PZERO: u64 = 0;
const NZERO: u64 = 0x8000_0000_0000_0000;
const PINF: u64 = 0x7FF0_0000_0000_0000;
const NINF: u64 = 0xFFF0_0000_0000_0000;
const QNAN: u64 = 0x7FF8_0000_0000_0001;
const SNAN: u64 = 0x7FF0_0000_0000_0003;
const DEFAULT_NAN: u64 = 0x7FF8_0000_0000_0000;
const P2_63: u64 = 0x43E0_0000_0000_0000;
const M2_63: u64 = 0xC3E0_0000_0000_0000;
const P2_32: u64 = 0x41F0_0000_0000_0000;
const P2_31: u64 = 0x41E0_0000_0000_0000;
/// 2^32 - 0.5.
const U32_MAX_AND_HALF: u64 = 0x41EF_FFFF_FFF0_0000;
const ONE_E300: u64 = 0x7E37_E43C_8800_759C;
/// 1 + 1/32.
const ONE_AND_32ND: u64 = 0x3FF0_8000_0000_0000;
/// 1 + 1/16.
const ONE_AND_16TH: u64 = 0x3FF1_0000_0000_0000;
/// 2^-130: an f32 subnormal, exact.
const P2_M130: u64 = 0x37D0_0000_0000_0000;
/// 2^-130 * (1 + 2^-52): not exact as an f32.
const P2_M130_PLUS: u64 = 0x37D0_0000_0000_0001;
/// 2^-126 * (1 - 2^-25): just below the f32 smallest normal.
const BELOW_F32_MIN_NORMAL: u64 = 0x380F_FFFF_F000_0000;

// Single-precision operands.
const ONE_S: u32 = 0x3F80_0000;
const TWO_S: u32 = 0x4000_0000;
const THREE_S: u32 = 0x4040_0000;
const FOUR_S: u32 = 0x4080_0000;
const MINUS_ONE_S: u32 = 0xBF80_0000;
/// 2^-30.
const P2_M30_S: u32 = 0x3080_0000;
/// 1 + 2^-23.
const ONE_ULP_UP_S: u32 = 0x3F80_0001;
/// -(1 + 2^-22).
const MINUS_ONE_2ULP_S: u32 = 0xBF80_0002;
/// 1 - 2^-24.
const BELOW_ONE_S: u32 = 0x3F7F_FFFF;
const MAX_S: u32 = 0x7F7F_FFFF;
const MIN_NORMAL_S: u32 = 0x0080_0000;
const PZERO_S: u32 = 0;
const SNAN_S: u32 = 0x7F80_0003;

/// Operands and state for one instruction.
#[derive(Default, Clone, Copy)]
struct In {
    v1: u64,
    v2: u64,
    v3: u64,
    x1: u64,
    fpsr: u32,
    nzcv: u32,
}

/// What the instruction left behind.
struct Out {
    v0: u64,
    x0: u64,
    fpsr: u32,
    nzcv: u32,
}

fn run(insn: u32, i: In) -> Out {
    let (mut c, mut mem) = cpu_with_code(&[insn]);
    c.v[0] = 0xDEAD_BEEF_DEAD_BEEF_DEAD_BEEF_DEAD_BEEF;
    c.v[1] = u128::from(i.v1);
    c.v[2] = u128::from(i.v2);
    c.v[3] = u128::from(i.v3);
    c.write_x(0, 0xDEAD_BEEF_DEAD_BEEF);
    c.write_x(1, i.x1);
    c.fpsr = i.fpsr;
    c.nzcv = i.nzcv;
    step(&mut c, &mut mem).unwrap();
    Out {
        v0: c.v[0] as u64,
        x0: c.read_x(0),
        fpsr: c.fpsr,
        nzcv: c.nzcv,
    }
}

/// A two-operand FP instruction on V1, V2 with FPSR clear: (V0, FPSR).
fn op2(insn: u32, n: u64, m: u64) -> (u64, u32) {
    let o = run(
        insn,
        In {
            v1: n,
            v2: m,
            ..In::default()
        },
    );
    (o.v0, o.fpsr)
}

/// A one-operand FP instruction on V1 with FPSR clear: (V0, FPSR).
fn op1(insn: u32, n: u64) -> (u64, u32) {
    op2(insn, n, 0)
}

/// A fused multiply-add V1 * V2 + V3 with FPSR clear: (V0, FPSR).
fn op3(insn: u32, n: u64, m: u64, a: u64) -> (u64, u32) {
    let o = run(
        insn,
        In {
            v1: n,
            v2: m,
            v3: a,
            ..In::default()
        },
    );
    (o.v0, o.fpsr)
}

/// A float-to-integer instruction on V1 with FPSR clear: (X0, FPSR).
fn to_int(insn: u32, n: u64) -> (u64, u32) {
    let o = run(
        insn,
        In {
            v1: n,
            ..In::default()
        },
    );
    (o.x0, o.fpsr)
}

/// An integer-to-float instruction on X1 with FPSR clear: (V0, FPSR).
fn from_int(insn: u32, x: u64) -> (u64, u32) {
    let o = run(
        insn,
        In {
            x1: x,
            ..In::default()
        },
    );
    (o.v0, o.fpsr)
}

/// Single-precision forms: the S value is in the low 32 bits.
fn op2_s(insn: u32, n: u32, m: u32) -> (u32, u32) {
    let (v, f) = op2(insn, u64::from(n), u64::from(m));
    (v as u32, f)
}

fn op3_s(insn: u32, n: u32, m: u32, a: u32) -> (u32, u32) {
    let (v, f) = op3(insn, u64::from(n), u64::from(m), u64::from(a));
    (v as u32, f)
}

#[track_caller]
fn flags(got: u32, want: u32, what: &str) {
    assert_eq!(got, want, "{what}: FPSR {got:#x}, want {want:#x}");
}

#[track_caller]
fn bits(got: u64, want: u64, what: &str) {
    assert_eq!(got, want, "{what}: result {got:#018x}, want {want:#018x}");
}

// ── Inexact: arithmetic ─────────────────────────────────────────────────────

#[test]
fn inexact_add_and_sub_set_ixc_and_exact_ones_leave_fpsr_clear() {
    flags(op2(FADD_D, ONE, TWO).1, NONE, "FADD 1 + 2 is exact");
    flags(op2(FADD_D, ONE, P2_M60).1, IXC, "FADD 1 + 2^-60 rounds");
    flags(op2(FSUB_D, ONE, P2_M60).1, IXC, "FSUB 1 - 2^-60 rounds");
    flags(op2(FSUB_D, THREE, ONE).1, NONE, "FSUB 3 - 1 is exact");
    flags(op2_s(FADD_S, ONE_S, P2_M30_S).1, IXC, "FADD S 1 + 2^-30");
    flags(op2_s(FADD_S, ONE_S, TWO_S).1, NONE, "FADD S 1 + 2");
}

#[test]
fn inexact_mul_div_and_sqrt_set_ixc_and_exact_ones_leave_fpsr_clear() {
    flags(op2(FMUL_D, ONE_AND_HALF, TWO).1, NONE, "FMUL 1.5 * 2");
    flags(
        op2(FMUL_D, ONE_ULP_UP, ONE_ULP_UP).1,
        IXC,
        "FMUL (1+2^-52)^2",
    );
    flags(
        op2(FNMUL_D, ONE_ULP_UP, ONE_ULP_UP).1,
        IXC,
        "FNMUL (1+2^-52)^2",
    );
    flags(op2(FNMUL_D, ONE_AND_HALF, TWO).1, NONE, "FNMUL 1.5 * 2");
    flags(op2(FDIV_D, ONE, FOUR).1, NONE, "FDIV 1 / 4");
    flags(op2(FDIV_D, ONE, THREE).1, IXC, "FDIV 1 / 3");
    flags(op1(FSQRT_D, FOUR).1, NONE, "FSQRT 4");
    flags(op1(FSQRT_D, TWO).1, IXC, "FSQRT 2");
    flags(
        op2_s(FMUL_S, ONE_ULP_UP_S, ONE_ULP_UP_S).1,
        IXC,
        "FMUL S (1+2^-23)^2",
    );
    flags(op2_s(FMUL_S, TWO_S, THREE_S).1, NONE, "FMUL S 2 * 3");
    flags(op2_s(FDIV_S, ONE_S, THREE_S).1, IXC, "FDIV S 1 / 3");
    flags(op2_s(FDIV_S, ONE_S, FOUR_S).1, NONE, "FDIV S 1 / 4");
    flags(op2_s(FSQRT_S, TWO_S, 0).1, IXC, "FSQRT S 2");
    flags(op2_s(FSQRT_S, FOUR_S, 0).1, NONE, "FSQRT S 4");
    flags(op2(FABD_D, ONE, P2_M60).1, IXC, "FABD 1, 2^-60");
    flags(op2(FABD_D, ONE, THREE).1, NONE, "FABD 1, 3");
}

#[test]
fn fused_multiply_add_is_inexact_only_when_the_single_rounding_is() {
    // (1+2^-52)^2 - (1+2^-51) = 2^-104 exactly: the product alone is not
    // representable, the fused result is, so FMADD is exact.
    let (r, f) = op3(FMADD_D, ONE_ULP_UP, ONE_ULP_UP, MINUS_ONE_2ULP);
    bits(r, 0x3970_0000_0000_0000, "FMADD exact 2^-104");
    flags(f, NONE, "FMADD with an exact fused result");
    // (1+2^-52)^2 - 1 = 2^-51 + 2^-104, a tie that rounds to 2^-51.
    let (r, f) = op3(FMADD_D, ONE_ULP_UP, ONE_ULP_UP, MINUS_ONE);
    bits(r, 0x3CC0_0000_0000_0000, "FMADD rounds to 2^-51");
    flags(f, IXC, "FMADD with an inexact fused result");
    let (r, f) = op3_s(FMADD_S, ONE_ULP_UP_S, ONE_ULP_UP_S, MINUS_ONE_2ULP_S);
    assert_eq!(r, 0x2880_0000, "FMADD S exact 2^-46");
    flags(f, NONE, "FMADD S with an exact fused result");
    let (r, f) = op3_s(FMADD_S, ONE_ULP_UP_S, ONE_ULP_UP_S, MINUS_ONE_S);
    assert_eq!(r, 0x3480_0000, "FMADD S rounds to 2^-22");
    flags(f, IXC, "FMADD S with an inexact fused result");
}

// ── Overflow ────────────────────────────────────────────────────────────────

#[test]
fn overflow_sets_ofc_and_ixc_and_a_result_that_fits_does_not() {
    let (r, f) = op2(FMUL_D, MAX, TWO);
    bits(r, PINF, "FMUL MAX * 2");
    flags(f, OFC | IXC, "FMUL MAX * 2 overflows");
    flags(op2(FMUL_D, MAX, ONE).1, NONE, "FMUL MAX * 1");
    // MAX + half an ulp is a tie; MAX's significand is odd, so it rounds up
    // to 2^1024: overflow after rounding.
    let (r, f) = op2(FADD_D, MAX, P2_970);
    bits(r, PINF, "FADD MAX + 2^970");
    flags(f, OFC | IXC, "FADD MAX + 2^970 rounds up and overflows");
    let (r, f) = op2(FADD_D, MAX, P2_969);
    bits(r, MAX, "FADD MAX + 2^969");
    flags(f, IXC, "FADD MAX + 2^969 rounds down: inexact, no overflow");
    flags(op2(FMUL_D, PINF, TWO).1, NONE, "FMUL inf * 2 is exact");
    let (r, f) = op2(FNMUL_D, MAX, TWO);
    bits(r, NINF, "FNMUL MAX * 2");
    flags(f, OFC | IXC, "FNMUL MAX * 2 overflows");
    let (r, f) = op2_s(FMUL_S, MAX_S, TWO_S);
    assert_eq!(r, 0x7F80_0000, "FMUL S MAX * 2");
    flags(f, OFC | IXC, "FMUL S MAX * 2 overflows");
}

#[test]
fn fused_multiply_add_does_not_overflow_when_only_the_product_would() {
    // MAX * 2 - MAX = MAX: one rounding, no intermediate overflow.
    let (r, f) = op3(FMADD_D, MAX, TWO, MINUS_MAX);
    bits(r, MAX, "FMADD MAX * 2 - MAX");
    flags(f, NONE, "FMADD MAX * 2 - MAX is exact");
    let (r, f) = op3(FMADD_D, MAX, TWO, ONE);
    bits(r, PINF, "FMADD MAX * 2 + 1");
    flags(f, OFC | IXC, "FMADD MAX * 2 + 1 overflows");
}

// ── Underflow: tininess before rounding, and only when inexact ─────────────

#[test]
fn underflow_is_detected_before_rounding_like_arm_not_after() {
    // (1 - 2^-53) * 2^-1022 = 2^-1022 - 2^-1075: a tie between the largest
    // subnormal (odd) and 2^-1022 (even), so it rounds up to the smallest
    // normal. Arm's FPRound takes the exponent before rounding, so this is
    // tiny and inexact: UFC. (Tininess after rounding, as x86 does, would
    // not raise it.)
    let (r, f) = op2(FMUL_D, BELOW_ONE, MIN_NORMAL);
    bits(r, MIN_NORMAL, "FMUL rounds up to the smallest normal");
    flags(f, UFC | IXC, "FMUL tiny before rounding");
    let (r, f) = op2_s(FMUL_S, BELOW_ONE_S, MIN_NORMAL_S);
    assert_eq!(r, MIN_NORMAL_S, "FMUL S rounds up to the smallest normal");
    flags(f, UFC | IXC, "FMUL S tiny before rounding");
    // 2^-126 * (1 - 2^-25) to single: tiny before rounding, rounds up.
    let (r, f) = op1(FCVT_S_FROM_D, BELOW_F32_MIN_NORMAL);
    assert_eq!(
        r as u32, MIN_NORMAL_S,
        "FCVT rounds up to the smallest normal"
    );
    flags(f, UFC | IXC, "FCVT tiny before rounding");
}

#[test]
fn an_exact_tiny_result_does_not_set_ufc() {
    let (r, f) = op2(FMUL_D, ONE, MIN_NORMAL);
    bits(r, MIN_NORMAL, "FMUL 1 * 2^-1022");
    flags(f, NONE, "FMUL to the smallest normal, exact");
    let (r, f) = op2(FMUL_D, HALF, MIN_NORMAL);
    bits(r, HALF_MIN_NORMAL, "FMUL 0.5 * 2^-1022");
    flags(f, NONE, "FMUL to a subnormal, exact");
    let (r, f) = op2(FSUB_D, MIN_NORMAL, MIN_SUBNORMAL);
    bits(r, MAX_SUBNORMAL, "FSUB to the largest subnormal");
    flags(f, NONE, "FSUB to a subnormal, exact");
    flags(
        op1(FCVT_S_FROM_D, P2_M130).1,
        NONE,
        "FCVT 2^-130 is an exact f32",
    );
    let (r, f) = op1(FSQRT_D, MIN_SUBNORMAL);
    bits(r, 0x1E60_0000_0000_0000, "FSQRT 2^-1074 = 2^-537");
    flags(f, NONE, "FSQRT of a subnormal, exact");
}

#[test]
fn an_inexact_tiny_result_sets_ufc_and_ixc() {
    // 2^-1075 is a tie between 0 (even) and 2^-1074: it rounds to +0.
    let (r, f) = op2(FMUL_D, HALF, MIN_SUBNORMAL);
    bits(r, PZERO, "FMUL 0.5 * 2^-1074");
    flags(f, UFC | IXC, "FMUL underflows to zero");
    let (r, f) = op2(FDIV_D, MIN_SUBNORMAL, TWO);
    bits(r, PZERO, "FDIV 2^-1074 / 2");
    flags(f, UFC | IXC, "FDIV underflows to zero");
    let (r, f) = op2(FDIV_D, MIN_NORMAL, THREE);
    bits(r, 0x0005_5555_5555_5555, "FDIV 2^-1022 / 3");
    flags(f, UFC | IXC, "FDIV to an inexact subnormal");
    let (r, f) = op1(FCVT_S_FROM_D, P2_M130_PLUS);
    assert_eq!(r as u32, 0x0008_0000, "FCVT 2^-130 (1+2^-52)");
    flags(f, UFC | IXC, "FCVT to an inexact f32 subnormal");
    // sqrt(2^-1073) = 2^-536.5: inexact, but the result is normal.
    flags(op1(FSQRT_D, TWO_MIN_SUBNORMAL).1, IXC, "FSQRT 2^-1073");
}

#[test]
fn underflow_is_still_detected_when_ixc_is_already_set() {
    // The IXC check may be skipped while FPSR.IXC is set; UFC must not be.
    let o = run(
        FMUL_D,
        In {
            v1: HALF,
            v2: MIN_SUBNORMAL,
            fpsr: IXC,
            ..In::default()
        },
    );
    flags(o.fpsr, UFC | IXC, "FMUL underflow with IXC already set");
    let o = run(
        FMUL_D,
        In {
            v1: MAX,
            v2: TWO,
            fpsr: IXC,
            ..In::default()
        },
    );
    flags(o.fpsr, OFC | IXC, "FMUL overflow with IXC already set");
}

// ── Divide by zero ──────────────────────────────────────────────────────────

#[test]
fn finite_over_zero_sets_dzc_and_the_other_zero_divisions_do_not() {
    let (r, f) = op2(FDIV_D, ONE, PZERO);
    bits(r, PINF, "FDIV 1 / +0");
    flags(f, DZC, "FDIV 1 / +0");
    let (r, f) = op2(FDIV_D, ONE, NZERO);
    bits(r, NINF, "FDIV 1 / -0");
    flags(f, DZC, "FDIV 1 / -0");
    let (r, f) = op2(FDIV_D, PZERO, PZERO);
    bits(r, DEFAULT_NAN, "FDIV 0 / 0");
    flags(f, IOC, "FDIV 0 / 0 is invalid, not divide by zero");
    flags(op2(FDIV_D, PINF, PZERO).1, NONE, "FDIV inf / 0 is exact");
    flags(op2_s(FDIV_S, ONE_S, PZERO_S).1, DZC, "FDIV S 1 / 0");
}

// ── Invalid operation ───────────────────────────────────────────────────────

#[test]
fn invalid_operations_and_signalling_nans_set_ioc_and_quiet_nans_do_not() {
    flags(op2(FSUB_D, PINF, PINF).1, IOC, "FSUB inf - inf");
    flags(op2(FADD_D, PINF, NINF).1, IOC, "FADD inf + -inf");
    flags(op2(FADD_D, PINF, PINF).1, NONE, "FADD inf + inf");
    flags(op2(FMUL_D, PZERO, PINF).1, IOC, "FMUL 0 * inf");
    flags(op2(FDIV_D, PINF, PINF).1, IOC, "FDIV inf / inf");
    flags(op2(FADD_D, SNAN, ONE).1, IOC, "FADD sNaN + 1");
    flags(op2(FADD_D, ONE, SNAN).1, IOC, "FADD 1 + sNaN");
    flags(op2(FADD_D, QNAN, ONE).1, NONE, "FADD qNaN + 1");
    flags(op2(FMUL_D, QNAN, PZERO).1, NONE, "FMUL qNaN * 0");
    flags(op1(FSQRT_D, MINUS_ONE).1, IOC, "FSQRT -1");
    let (r, f) = op1(FSQRT_D, NZERO);
    bits(r, NZERO, "FSQRT -0");
    flags(f, NONE, "FSQRT -0 is exact");
    flags(op1(FSQRT_D, SNAN).1, IOC, "FSQRT sNaN");
    flags(op1(FSQRT_D, QNAN).1, NONE, "FSQRT qNaN");
    flags(op2(FNMUL_D, PZERO, PINF).1, IOC, "FNMUL 0 * inf");
    flags(op2(FABD_D, SNAN, ONE).1, IOC, "FABD sNaN, 1");
}

#[test]
fn fused_multiply_add_invalid_cases_set_ioc() {
    // FPMulAdd: 0 * inf is invalid even with a quiet-NaN addend.
    flags(
        op3(FMADD_D, PZERO, PINF, QNAN).1,
        IOC,
        "FMADD 0 * inf + qNaN",
    );
    flags(op3(FMADD_D, ONE, ONE, QNAN).1, NONE, "FMADD 1 * 1 + qNaN");
    flags(op3(FMADD_D, PZERO, PINF, ONE).1, IOC, "FMADD 0 * inf + 1");
    flags(op3(FMADD_D, PINF, ONE, NINF).1, IOC, "FMADD inf * 1 - inf");
    flags(op3(FMADD_D, SNAN, ONE, ONE).1, IOC, "FMADD sNaN * 1 + 1");
    flags(op3(FMADD_D, ONE, ONE, SNAN).1, IOC, "FMADD 1 * 1 + sNaN");
}

#[test]
fn fmax_and_fmaxnm_set_ioc_only_for_a_signalling_nan() {
    flags(op2(FMAX_D, SNAN, ONE).1, IOC, "FMAX sNaN, 1");
    flags(op2(FMAX_D, QNAN, ONE).1, NONE, "FMAX qNaN, 1");
    flags(op2(FMAX_D, ONE, TWO).1, NONE, "FMAX 1, 2");
    flags(op2(FMAXNM_D, SNAN, ONE).1, IOC, "FMAXNM sNaN, 1");
    let (r, f) = op2(FMAXNM_D, QNAN, ONE);
    bits(r, ONE, "FMAXNM qNaN, 1");
    flags(f, NONE, "FMAXNM qNaN, 1");
}

// ── Compares ────────────────────────────────────────────────────────────────

#[test]
fn fcmp_signals_only_a_signalling_nan_and_fcmpe_any_nan() {
    flags(op2(FCMP_D, QNAN, ONE).1, NONE, "FCMP qNaN, 1");
    flags(op2(FCMP_D, SNAN, ONE).1, IOC, "FCMP sNaN, 1");
    flags(op2(FCMP_D, ONE, SNAN).1, IOC, "FCMP 1, sNaN");
    flags(op2(FCMP_D, ONE, TWO).1, NONE, "FCMP 1, 2");
    flags(op2(FCMPE_D, QNAN, ONE).1, IOC, "FCMPE qNaN, 1");
    flags(op2(FCMPE_D, ONE, TWO).1, NONE, "FCMPE 1, 2");
    flags(op1(FCMP_D_ZERO, SNAN).1, IOC, "FCMP sNaN, #0.0");
    flags(op1(FCMP_D_ZERO, QNAN).1, NONE, "FCMP qNaN, #0.0");
}

#[test]
fn fccmp_signals_like_fcmp_only_when_its_condition_holds() {
    const Z: u32 = 0x4000_0000;
    let cc = |insn: u32, n: u64, nzcv: u32| {
        run(
            insn,
            In {
                v1: n,
                v2: ONE,
                nzcv,
                ..In::default()
            },
        )
    };
    let o = cc(FCCMP_D_EQ, SNAN, Z);
    flags(o.fpsr, IOC, "FCCMP EQ (true) sNaN, 1");
    // Unordered: C and V set.
    assert_eq!(o.nzcv, 0x3000_0000, "FCCMP EQ (true) sNaN, 1: NZCV");
    flags(
        cc(FCCMP_D_EQ, QNAN, Z).fpsr,
        NONE,
        "FCCMP EQ (true) qNaN, 1",
    );
    flags(
        cc(FCCMP_D_EQ, SNAN, 0).fpsr,
        NONE,
        "FCCMP EQ (false) sNaN: no compare",
    );
    flags(
        cc(FCCMPE_D_EQ, QNAN, Z).fpsr,
        IOC,
        "FCCMPE EQ (true) qNaN, 1",
    );
    flags(
        cc(FCCMPE_D_EQ, QNAN, 0).fpsr,
        NONE,
        "FCCMPE EQ (false) qNaN",
    );
}

// ── Precision conversions ───────────────────────────────────────────────────

#[test]
fn fcvt_double_to_single_sets_ixc_ofc_and_ioc_by_the_value() {
    flags(op1(FCVT_S_FROM_D, ONE).1, NONE, "FCVT 1.0");
    flags(op1(FCVT_S_FROM_D, ONE_ULP_UP).1, IXC, "FCVT 1 + 2^-52");
    let (r, f) = op1(FCVT_S_FROM_D, MAX);
    assert_eq!(r as u32, 0x7F80_0000, "FCVT MAX");
    flags(f, OFC | IXC, "FCVT MAX overflows");
    flags(op1(FCVT_S_FROM_D, PINF).1, NONE, "FCVT inf");
    flags(op1(FCVT_S_FROM_D, SNAN).1, IOC, "FCVT sNaN");
    flags(op1(FCVT_S_FROM_D, QNAN).1, NONE, "FCVT qNaN");
    flags(
        op1(FCVT_D_FROM_S, u64::from(SNAN_S)).1,
        IOC,
        "FCVT S->D sNaN",
    );
    flags(
        op1(FCVT_D_FROM_S, u64::from(ONE_S)).1,
        NONE,
        "FCVT S->D 1.0",
    );
}

#[test]
fn only_frintx_sets_ixc_when_rounding_changes_the_value() {
    let (r, f) = op1(FRINTX_D, ONE_AND_HALF);
    bits(r, TWO, "FRINTX 1.5");
    flags(f, IXC, "FRINTX 1.5");
    flags(op1(FRINTX_D, TWO).1, NONE, "FRINTX 2.0");
    let (r, f) = op1(FRINTN_D, ONE_AND_HALF);
    bits(r, TWO, "FRINTN 1.5");
    flags(f, NONE, "FRINTN never raises Inexact");
    flags(op1(FRINTN_D, SNAN).1, IOC, "FRINTN sNaN");
    flags(op1(FRINTX_D, QNAN).1, NONE, "FRINTX qNaN");
}

// ── Float to integer ────────────────────────────────────────────────────────

#[test]
fn fcvtzs_sets_ioc_for_nan_and_out_of_range_and_ixc_for_a_fraction() {
    let (r, f) = to_int(FCVTZS_X_D, ONE_AND_HALF);
    assert_eq!(r, 1, "FCVTZS 1.5");
    flags(f, IXC, "FCVTZS 1.5");
    flags(to_int(FCVTZS_X_D, TWO).1, NONE, "FCVTZS 2.0");
    let (r, f) = to_int(FCVTZS_X_D, QNAN);
    assert_eq!(r, 0, "FCVTZS NaN");
    flags(f, IOC, "FCVTZS qNaN");
    let (r, f) = to_int(FCVTZS_X_D, P2_63);
    assert_eq!(r, i64::MAX as u64, "FCVTZS 2^63 saturates");
    flags(f, IOC, "FCVTZS 2^63 is out of range (no IXC)");
    let (r, f) = to_int(FCVTZS_X_D, M2_63);
    assert_eq!(r, i64::MIN as u64, "FCVTZS -2^63");
    flags(f, NONE, "FCVTZS -2^63 is in range");
    flags(to_int(FCVTZS_X_D, ONE_E300).1, IOC, "FCVTZS 1e300");
    flags(to_int(FCVTZS_X_D, PINF).1, IOC, "FCVTZS inf");
}

#[test]
fn fcvtzu_sets_ioc_below_zero_but_ixc_for_a_negative_fraction() {
    let (r, f) = to_int(FCVTZU_W_D, MINUS_ONE);
    assert_eq!(r, 0, "FCVTZU -1");
    flags(f, IOC, "FCVTZU -1 is out of range");
    let (r, f) = to_int(FCVTZU_W_D, MINUS_HALF);
    assert_eq!(r, 0, "FCVTZU -0.5");
    flags(f, IXC, "FCVTZU -0.5 truncates to 0, in range");
    let (r, f) = to_int(FCVTZU_W_D, P2_32);
    assert_eq!(r, 0xFFFF_FFFF, "FCVTZU W 2^32 saturates");
    flags(f, IOC, "FCVTZU W 2^32");
    let (r, f) = to_int(FCVTZU_W_D, U32_MAX_AND_HALF);
    assert_eq!(r, 0xFFFF_FFFF, "FCVTZU W 2^32 - 0.5");
    flags(f, IXC, "FCVTZU W 2^32 - 0.5 truncates in range");
}

#[test]
fn rounding_and_fixed_point_conversions_set_the_same_flags() {
    let (r, f) = to_int(FCVTNS_X_D, TWO_AND_HALF);
    assert_eq!(r, 2, "FCVTNS 2.5 ties to even");
    flags(f, IXC, "FCVTNS 2.5");
    flags(to_int(FCVTNS_X_D, TWO).1, NONE, "FCVTNS 2.0");
    flags(to_int(FCVTNS_X_D, QNAN).1, IOC, "FCVTNS NaN");
    // 1 + 1/32 scaled by 2^4 is 16.5: truncated to 16.
    let (r, f) = to_int(FCVTZS_X_D_FBITS4, ONE_AND_32ND);
    assert_eq!(r, 16, "FCVTZS #4 of 1.03125");
    flags(f, IXC, "FCVTZS #4 of 1.03125");
    let (r, f) = to_int(FCVTZS_X_D_FBITS4, ONE_AND_16TH);
    assert_eq!(r, 17, "FCVTZS #4 of 1.0625");
    flags(f, NONE, "FCVTZS #4 of 1.0625");
    let (r, f) = op1(FCVTZS_D_D, ONE_AND_HALF);
    assert_eq!(r, 1, "scalar FCVTZS 1.5");
    flags(f, IXC, "scalar FCVTZS 1.5");
    flags(op1(FCVTZS_D_D, SNAN).1, IOC, "scalar FCVTZS sNaN");
    flags(op1(FCVTZS_D_D, TWO).1, NONE, "scalar FCVTZS 2.0");
}

#[test]
fn fjcvtzs_sets_ioc_for_nan_infinity_and_range_and_ixc_for_a_fraction() {
    let (r, f) = to_int(FJCVTZS, ONE_AND_HALF);
    assert_eq!(r, 1, "FJCVTZS 1.5");
    flags(f, IXC, "FJCVTZS 1.5");
    flags(to_int(FJCVTZS, MINUS_ONE).1, NONE, "FJCVTZS -1.0");
    flags(to_int(FJCVTZS, QNAN).1, IOC, "FJCVTZS NaN");
    flags(to_int(FJCVTZS, PINF).1, IOC, "FJCVTZS inf");
    flags(to_int(FJCVTZS, P2_31).1, IOC, "FJCVTZS 2^31");
}

// ── Integer to float ────────────────────────────────────────────────────────

#[test]
fn integer_to_float_sets_ixc_only_when_the_integer_does_not_fit() {
    flags(
        from_int(SCVTF_D_X, (1 << 53) + 1).1,
        IXC,
        "SCVTF D 2^53 + 1",
    );
    flags(from_int(SCVTF_D_X, 1 << 53).1, NONE, "SCVTF D 2^53");
    flags(
        from_int(UCVTF_S_X, (1 << 24) + 1).1,
        IXC,
        "UCVTF S 2^24 + 1",
    );
    flags(from_int(UCVTF_S_X, 1 << 24).1, NONE, "UCVTF S 2^24");
    flags(
        from_int(SCVTF_S_X_FBITS8, (1 << 24) + 1).1,
        IXC,
        "SCVTF S #8 of 2^24 + 1",
    );
    let (r, f) = from_int(SCVTF_S_X_FBITS8, 256);
    assert_eq!(r as u32, ONE_S, "SCVTF S #8 of 256");
    flags(f, NONE, "SCVTF S #8 of 256");
    flags(
        op1(SCVTF_D_D, (1 << 53) + 1).1,
        IXC,
        "scalar SCVTF 2^53 + 1",
    );
    flags(op1(SCVTF_D_D, 1 << 53).1, NONE, "scalar SCVTF 2^53");
}

// ── Cumulative ──────────────────────────────────────────────────────────────

#[test]
fn flags_accumulate_across_instructions_and_only_msr_fpsr_clears_them() {
    let (mut c, mut mem) = cpu_with_code(&[
        FDIV_D,      // 1 / 3: IXC
        FDIV_D,      // 1 / 0: DZC
        FADD_D,      // 1 + 2: exact, clears nothing
        MSR_FPSR_X5, // FPSR = X5 = 0
        MRS_X6_FPSR,
    ]);
    c.v[1] = u128::from(ONE);
    c.v[2] = u128::from(THREE);
    step(&mut c, &mut mem).unwrap();
    flags(c.fpsr, IXC, "after FDIV 1 / 3");
    c.v[2] = u128::from(PZERO);
    step(&mut c, &mut mem).unwrap();
    flags(c.fpsr, IXC | DZC, "after FDIV 1 / 0");
    c.v[2] = u128::from(TWO);
    step(&mut c, &mut mem).unwrap();
    flags(c.fpsr, IXC | DZC, "an exact FADD keeps the flags");
    c.write_x(5, 0);
    step(&mut c, &mut mem).unwrap();
    flags(c.fpsr, NONE, "MSR FPSR clears them");
    step(&mut c, &mut mem).unwrap();
    assert_eq!(c.read_x(6), 0, "MRS FPSR reads them back clear");
}

// ── FDIV by infinity is exact (#187) ────────────────────────────────────────

/// FDIV D on V1 / V2 under an explicit FPCR with FPSR clear: (V0, FPSR).
fn fdiv_d_fpcr(fpcr: u32, n: u64, m: u64) -> (u64, u32) {
    let (mut c, mut mem) = cpu_with_code(&[FDIV_D]);
    c.v[1] = u128::from(n);
    c.v[2] = u128::from(m);
    c.fpcr = fpcr;
    c.fpsr = 0;
    step(&mut c, &mut mem).unwrap();
    (c.v[0] as u64, c.fpsr)
}

// #187: a zero result looked possibly tiny, so `div` ran the rounding-error
// closure, and `err_div_d(n, inf, 0.0)` dropped the 0 * inf term and reported a
// nonzero error: x / inf wrongly raised UFC|IXC. The quotient is exact.
#[test]
fn fdiv_finite_by_infinity_is_an_exact_signed_zero_and_raises_nothing() {
    for (rmode, name) in [
        (0u32, "RN"),
        (1 << 22, "RP"),
        (2 << 22, "RM"),
        (3 << 22, "RZ"),
    ] {
        let fpcr = rmode;
        let (r, f) = fdiv_d_fpcr(fpcr, ONE, PINF);
        bits(r, PZERO, &format!("{name} 1 / +inf"));
        flags(f, NONE, &format!("{name} 1 / +inf"));
        let (r, f) = fdiv_d_fpcr(fpcr, 0xC008_0000_0000_0000, NINF);
        bits(r, PZERO, &format!("{name} -3 / -inf"));
        flags(f, NONE, &format!("{name} -3 / -inf"));
        let (r, f) = fdiv_d_fpcr(fpcr, THREE, NINF);
        bits(r, NZERO, &format!("{name} 3 / -inf"));
        flags(f, NONE, &format!("{name} 3 / -inf"));
    }
}

#[test]
fn fdiv_s_finite_by_infinity_raises_nothing() {
    let (r, f) = op2_s(FDIV_S, ONE_S, 0x7F80_0000);
    assert_eq!(r, 0, "S 1 / +inf");
    flags(f, NONE, "S 1 / +inf");
    let (r, f) = op2_s(FDIV_S, ONE_S, 0xFF80_0000);
    assert_eq!(r, 0x8000_0000, "S 1 / -inf");
    flags(f, NONE, "S 1 / -inf");
}

// The neighbouring case that must keep raising: a genuinely tiny inexact
// quotient is still UFC|IXC, so the #187 fix cannot over-correct.
#[test]
fn fdiv_tiny_inexact_quotient_still_raises_underflow_and_inexact() {
    let (_, f) = op2(FDIV_D, MIN_NORMAL, THREE);
    flags(f, UFC | IXC, "FDIV MIN_POSITIVE / 3");
}
