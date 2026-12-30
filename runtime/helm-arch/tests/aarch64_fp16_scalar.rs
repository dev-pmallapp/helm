//! FEAT_FP16 scalar half precision (`ptype`/`ftype` 0b11): data processing,
//! compares, selects, moves, integer and fixed-point conversions, and the
//! scalar AdvSIMD FP16 forms (issue #399).
//!
//! Every expected value is derived from the Arm ARM pseudocode (`FPAdd`,
//! `FPMul`, `FPDiv`, `FPSqrt`, `FPMulAdd`, `FPRoundBase`, `FPUnpackBase`,
//! `FPToFixed`, `FixedToFP`, `FPRoundInt`, `VFPExpandImm`), in the comment
//! beside it where it is not obvious. Encodings were checked with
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
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;

// FPCR: RMode [23:22], FZ16 19, FZ 24, DN 25, AHP 26.
const RN: u32 = 0b00 << 22;
const RP: u32 = 0b01 << 22;
const RM: u32 = 0b10 << 22;
const RZ: u32 = 0b11 << 22;
const FZ16: u32 = 1 << 19;
const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;
const AHP: u32 = 1 << 26;

// PSTATE.NZCV in bits [31:28].
const LT: u32 = 0x8000_0000;
const GT: u32 = 0x2000_0000;
const EQ: u32 = 0x6000_0000;
const UN: u32 = 0x3000_0000;

const ONES: u128 = u128::MAX;

// Two-source `<op> h0,h1,h2`.
const FADD: u32 = 0x1EE2_2820;
const FSUB: u32 = 0x1EE2_3820;
const FMUL: u32 = 0x1EE2_0820;
const FDIV: u32 = 0x1EE2_1820;
const FMAX: u32 = 0x1EE2_4820;
const FMIN: u32 = 0x1EE2_5820;
const FMAXNM: u32 = 0x1EE2_6820;
const FMINNM: u32 = 0x1EE2_7820;
const FNMUL: u32 = 0x1EE2_8820;
// One-source `<op> h0,h1`.
const FMOV: u32 = 0x1EE0_4020;
const FABS: u32 = 0x1EE0_C020;
const FNEG: u32 = 0x1EE1_4020;
const FSQRT: u32 = 0x1EE1_C020;
const FRINTN: u32 = 0x1EE4_4020;
const FRINTP: u32 = 0x1EE4_C020;
const FRINTM: u32 = 0x1EE5_4020;
const FRINTZ: u32 = 0x1EE5_C020;
const FRINTA: u32 = 0x1EE6_4020;
const FRINTX: u32 = 0x1EE7_4020;
const FRINTI: u32 = 0x1EE7_C020;
// Three-source `<op> h0,h1,h2,h3`.
const FMADD: u32 = 0x1FC2_0C20;
const FMSUB: u32 = 0x1FC2_8C20;
const FNMADD: u32 = 0x1FE2_0C20;
const FNMSUB: u32 = 0x1FE2_8C20;

/// Run `raw` with H1..H3 = `src` (ones above bit 15) and V0 all ones. Returns
/// (all of V0, FPSR).
fn fp(raw: u32, src: [u16; 3], fpcr: u32) -> (u128, u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = ONES;
    for (i, &s) in src.iter().enumerate() {
        a.v[i + 1] = (ONES << 16) | u128::from(s);
    }
    run(&mut a, raw);
    (a.v[0], a.fpsr)
}

/// Assert that `raw` writes exactly `want` to V0 (bits [127:16] zero) and
/// leaves FPSR equal to `flags`.
#[track_caller]
fn check3(raw: u32, src: [u16; 3], fpcr: u32, want: u16, flags: u32) {
    let (got, fpsr) = fp(raw, src, fpcr);
    assert_eq!(
        (got, fpsr),
        (u128::from(want), flags),
        "{raw:#010x} {src:x?} FPCR {fpcr:#x}: got V0={got:#x} FPSR={fpsr:#x}, \
         want {want:#x} FPSR={flags:#x}"
    );
}

#[track_caller]
fn check(raw: u32, n: u16, m: u16, fpcr: u32, want: u16, flags: u32) {
    check3(raw, [n, m, 0], fpcr, want, flags);
}

#[track_caller]
fn check1(raw: u32, n: u16, fpcr: u32, want: u16, flags: u32) {
    check3(raw, [n, 0, 0], fpcr, want, flags);
}

/// Run `raw` (destination X0, preset to ones) with H1 = `h` under `fpcr`.
#[track_caller]
fn to_gpr(raw: u32, h: u16, fpcr: u32, want: u64, flags: u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.write_x(0, u64::MAX);
    a.v[1] = (ONES << 16) | u128::from(h);
    run(&mut a, raw);
    assert_eq!(
        (a.read_x(0), a.fpsr),
        (want, flags),
        "{raw:#010x} H1={h:#06x} FPCR {fpcr:#x}: got X0={:#x} FPSR={:#x}",
        a.read_x(0),
        a.fpsr
    );
}

/// Run `raw` (destination H0) with X1 = `x` under `fpcr`.
#[track_caller]
fn from_gpr(raw: u32, x: u64, fpcr: u32, want: u16, flags: u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = ONES;
    a.write_x(1, x);
    run(&mut a, raw);
    assert_eq!(
        (a.v[0], a.fpsr),
        (u128::from(want), flags),
        "{raw:#010x} X1={x:#x} FPCR {fpcr:#x}: got V0={:#x} FPSR={:#x}",
        a.v[0],
        a.fpsr
    );
}

/// Before #399 the two-source H encodings were refused (before #403 they ran
/// as single precision).
#[test]
fn fadd_fsub_fmul_fnmul_h_compute_half_precision_values() {
    check(FADD, 0x3C00, 0x4000, RN, 0x4200, 0); // 1 + 2 = 3
    check(FSUB, 0x4200, 0x3C00, RN, 0x4000, 0); // 3 - 1 = 2
    check(FMUL, 0x3E00, 0x4000, RN, 0x4200, 0); // 1.5 * 2 = 3
    check(FNMUL, 0x3E00, 0x4000, RN, 0xC200, 0); // -(1.5 * 2)
}

/// Before #399 `FDIV H` was refused, so neither RMode nor DZC applied to it.
#[test]
fn fdiv_h_rounds_per_rmode_and_raises_dzc() {
    // 1/3 = 0x3555 + 0.333 ulp: only RP rounds away from 0x3555; inexact.
    check(FDIV, 0x3C00, 0x4200, RN, 0x3555, IXC);
    check(FDIV, 0x3C00, 0x4200, RP, 0x3556, IXC);
    check(FDIV, 0x3C00, 0x4200, RM, 0x3555, IXC);
    check(FDIV, 0x3C00, 0x4200, RZ, 0x3555, IXC);
    // -1/3: now only RM grows the magnitude.
    check(FDIV, 0xBC00, 0x4200, RP, 0xB555, IXC);
    check(FDIV, 0xBC00, 0x4200, RM, 0xB556, IXC);
    check(FDIV, 0x3C00, 0x0000, RN, 0x7C00, DZC); // 1/+0 = +inf
    check(FDIV, 0xBC00, 0x0000, RN, 0xFC00, DZC); // -1/+0 = -inf
    check(FDIV, 0x0000, 0x0000, RN, 0x7E00, IOC); // 0/0 is invalid
}

/// Before #399 `FMAX`/`FMIN`/`FMAXNM`/`FMINNM H` were refused.
#[test]
fn fmax_fmin_h_order_signed_zeros_and_treat_quiet_nans_per_variant() {
    for (n, m) in [(0x8000, 0x0000), (0x0000, 0x8000)] {
        check(FMAX, n, m, RN, 0x0000, 0);
        check(FMIN, n, m, RN, 0x8000, 0);
    }
    // FMAX/FMIN propagate a quiet NaN, payload intact.
    check(FMAX, 0x7E05, 0x3C00, RN, 0x7E05, 0);
    check(FMIN, 0x3C00, 0x7E05, RN, 0x7E05, 0);
    // The NM forms take the number.
    check(FMAXNM, 0x7E05, 0x3C00, RN, 0x3C00, 0);
    check(FMINNM, 0x3C00, 0x7E05, RN, 0x3C00, 0);
    check(FMAXNM, 0x3C00, 0x4000, RN, 0x4000, 0);
    check(FMINNM, 0x3C00, 0x4000, RN, 0x3C00, 0);
}

/// Before #399 `FADD H` was refused; the sign of an exact zero sum depends on
/// RMode.
#[test]
fn fadd_h_exact_zero_sum_is_negative_only_under_round_to_minus_infinity() {
    check(FADD, 0x3C00, 0xBC00, RN, 0x0000, 0);
    check(FADD, 0x3C00, 0xBC00, RP, 0x0000, 0);
    check(FADD, 0x3C00, 0xBC00, RZ, 0x0000, 0);
    check(FADD, 0x3C00, 0xBC00, RM, 0x8000, 0);
}

/// Before #399 half arithmetic was refused, so it never overflowed at 65504.
#[test]
fn fmul_h_overflows_to_infinity_or_max_normal_per_rmode() {
    // 256 (0x5C00) squared = 65536 > 65504.
    check(FMUL, 0x5C00, 0x5C00, RN, 0x7C00, OFC | IXC);
    check(FMUL, 0x5C00, 0x5C00, RP, 0x7C00, OFC | IXC);
    check(FMUL, 0x5C00, 0x5C00, RM, 0x7BFF, OFC | IXC);
    check(FMUL, 0x5C00, 0x5C00, RZ, 0x7BFF, OFC | IXC);
    check(FMUL, 0xDC00, 0x5C00, RP, 0xFBFF, OFC | IXC);
    check(FMUL, 0xDC00, 0x5C00, RM, 0xFC00, OFC | IXC);
}

/// Before #399 half arithmetic was refused, so half subnormals and their
/// Underflow rule (tiny before rounding and inexact) did not exist.
#[test]
fn fmul_h_raises_ufc_only_for_an_inexact_tiny_result() {
    // 2^-14 * 0.5 = 2^-15, an exact subnormal.
    check(FMUL, 0x0400, 0x3800, RN, 0x0200, 0);
    // 1025 * 2^-24 * 0.5 = 512.5 subnormal units: tie to even 512.
    check(FMUL, 0x0401, 0x3800, RN, 0x0200, UFC | IXC);
    check(FMUL, 0x0401, 0x3800, RP, 0x0201, UFC | IXC);
    // 2047 * 2^-24 * 0.5 = 1023.5 units: rounds up to the minimum normal but
    // was tiny before rounding.
    check(FMUL, 0x07FF, 0x3800, RN, 0x0400, UFC | IXC);
}

/// Before #399 FPCR.FZ16 had no effect on any instruction.
#[test]
fn fz16_flushes_a_subnormal_half_input_without_setting_idc() {
    check(FADD, 0x0001, 0x0000, FZ16, 0x0000, 0);
    check(FADD, 0x0001, 0x0000, RN, 0x0001, 0);
    // -0 + -0 = -0: the flushed input keeps its sign.
    check(FADD, 0x8001, 0x8000, FZ16, 0x8000, 0);
    // FZ (bit 24) does not govern half precision.
    check(FADD, 0x0001, 0x0000, FZ, 0x0001, 0);
}

/// Before #399 FPCR.FZ16 had no effect: a tiny result must flush with UFC and
/// without IXC.
#[test]
fn fz16_flushes_a_tiny_half_result_to_signed_zero_with_ufc_only() {
    check(FMUL, 0x0400, 0x3800, FZ16, 0x0000, UFC);
    check(FMUL, 0x8400, 0x3800, FZ16, 0x8000, UFC);
    // Tiny before rounding, although it would round to the minimum normal.
    check(FMUL, 0x07FF, 0x3800, FZ16, 0x0000, UFC);
    // FZ alone leaves the half result subnormal.
    check(FMUL, 0x0400, 0x3800, FZ, 0x0200, 0);
}

/// Before #399 half arithmetic and int-to-half conversion were refused. AHP
/// must not turn exponent 31 into a number for them.
#[test]
fn ahp_is_ignored_by_half_arithmetic_and_integer_conversion() {
    check(FADD, 0x7C00, 0x3C00, AHP, 0x7C00, 0);
    // ucvtf h0,x1: 65536 overflows to infinity, not to an AHP number.
    from_gpr(0x9EE3_0020, 65536, AHP, 0x7C00, OFC | IXC);
}

/// Before #399 half NaN operands and invalid operations were never processed.
#[test]
fn half_nans_are_quieted_or_defaulted_and_invalid_operations_raise_ioc() {
    check(FADD, 0x7C01, 0x3C00, RN, 0x7E01, IOC);
    check(FADD, 0x3C00, 0xFC01, RN, 0xFE01, IOC);
    check(FADD, 0x7C01, 0x3C00, DN, 0x7E00, IOC);
    check(FADD, 0x7E05, 0x3C00, RN, 0x7E05, 0);
    check(FADD, 0x7E05, 0x3C00, DN, 0x7E00, 0);
    check(FSUB, 0x7C00, 0x7C00, RN, 0x7E00, IOC); // inf - inf
    check(FMUL, 0x0000, 0x7C00, RN, 0x7E00, IOC); // 0 * inf
}

/// Before #399 `FMOV`/`FABS`/`FNEG H` were refused. They copy bits, so an sNaN
/// is not quieted and raises nothing.
#[test]
fn fmov_fabs_fneg_h_change_only_the_half_element() {
    check1(FMOV, 0xBC00, RN, 0xBC00, 0);
    check1(FABS, 0xBC00, RN, 0x3C00, 0);
    check1(FNEG, 0x3C00, RN, 0xBC00, 0);
    check1(FABS, 0xFC01, RN, 0x7C01, 0);
    check1(FNEG, 0x7C01, RN, 0xFC01, 0);
}

/// Before #399 `FSQRT H` was refused.
#[test]
fn fsqrt_h_rounds_and_rejects_negative_operands() {
    // sqrt(2) = 0x3DA8 + 0.155 ulp.
    check1(FSQRT, 0x4000, RN, 0x3DA8, IXC);
    check1(FSQRT, 0x4000, RP, 0x3DA9, IXC);
    check1(FSQRT, 0x4400, RN, 0x4000, 0); // sqrt(4) = 2
    check1(FSQRT, 0x8000, RN, 0x8000, 0); // sqrt(-0) = -0
    check1(FSQRT, 0xBC00, RN, 0x7E00, IOC);
}

/// Before #399 the H three-source group was refused.
#[test]
fn fmadd_family_h_applies_the_four_sign_combinations() {
    let src = [0x3C00, 0x4000, 0x4200]; // n = 1, m = 2, a = 3
    check3(FMADD, src, RN, 0x4500, 0); //  3 + 2 = 5
    check3(FMSUB, src, RN, 0x3C00, 0); //  3 - 2 = 1
    check3(FNMADD, src, RN, 0xC500, 0); // -3 - 2 = -5
    check3(FNMSUB, src, RN, 0xBC00, 0); // -3 + 2 = -1
}

/// Before #399 `FMADD H` was refused. It must round once: a separately rounded
/// product loses the 2^-20 term and gives zero.
#[test]
fn fmadd_h_rounds_the_fused_result_only_once() {
    // (1 + 2^-10)^2 - (1 + 2^-9) = 2^-20 = 16 subnormal units, exact.
    check3(FMADD, [0x3C01, 0x3C01, 0xBC02], RN, 0x0010, 0);
}

/// Before #399 the H `FRINT*` encodings were refused.
#[test]
fn frint_h_rounds_to_an_integral_value_in_each_mode() {
    // (opcode, FPCR, result for 2.5, result for -2.5, FPSR)
    let cases = [
        (FRINTN, RP, 0x4000, 0xC000, 0),   //  2, -2
        (FRINTP, RN, 0x4200, 0xC000, 0),   //  3, -2
        (FRINTM, RN, 0x4000, 0xC200, 0),   //  2, -3
        (FRINTZ, RN, 0x4000, 0xC000, 0),   //  2, -2
        (FRINTA, RN, 0x4200, 0xC200, 0),   //  3, -3
        (FRINTX, RN, 0x4000, 0xC000, IXC), //  2, -2
        (FRINTX, RP, 0x4200, 0xC000, IXC), //  3, -2
        (FRINTI, RN, 0x4000, 0xC000, 0),   //  2, -2
        (FRINTI, RM, 0x4000, 0xC200, 0),   //  2, -3
    ];
    for (op, fpcr, pos, neg, flags) in cases {
        check1(op, 0x4100, fpcr, pos, flags);
        check1(op, 0xC100, fpcr, neg, flags);
    }
    check1(FRINTX, 0x4000, RN, 0x4000, 0); // already integral: exact
}

fn compare(raw: u32, n: u16, m: u16, nzcv_in: u32) -> (u32, u32) {
    let mut a = Aarch64ArchState::new();
    a.nzcv = nzcv_in;
    a.v[1] = (ONES << 16) | u128::from(n);
    a.v[2] = (ONES << 16) | u128::from(m);
    run(&mut a, raw);
    (a.nzcv, a.fpsr)
}

/// Before #399 `FCMP`/`FCMPE H` were refused.
#[test]
fn fcmp_h_sets_nzcv_and_only_fcmpe_signals_on_a_quiet_nan() {
    const FCMP: u32 = 0x1EE2_2020;
    const FCMPE: u32 = 0x1EE2_2030;
    const FCMP_ZERO: u32 = 0x1EE0_2028;
    assert_eq!(compare(FCMP, 0x3C00, 0x4000, 0), (LT, 0));
    assert_eq!(compare(FCMP, 0x3C00, 0xBC00, 0), (GT, 0));
    assert_eq!(compare(FCMP, 0x3C00, 0x3C00, 0), (EQ, 0));
    assert_eq!(compare(FCMP, 0x7E00, 0x3C00, 0), (UN, 0));
    assert_eq!(compare(FCMPE, 0x7E00, 0x3C00, 0), (UN, IOC));
    assert_eq!(compare(FCMP, 0x7C01, 0x3C00, 0), (UN, IOC));
    assert_eq!(compare(FCMP_ZERO, 0x3C00, 0x4000, 0), (GT, 0));
    assert_eq!(compare(FCMP_ZERO, 0x8000, 0x4000, 0), (EQ, 0));
}

/// Before #399 `FCCMP H` was refused.
#[test]
fn fccmp_h_compares_when_the_condition_holds_else_loads_the_immediate() {
    const FCCMP_EQ: u32 = 0x1EE2_0425; // fccmp h1,h2,#5,eq
    let z = 0x4000_0000;
    assert_eq!(compare(FCCMP_EQ, 0x3C00, 0x4000, z), (LT, 0));
    assert_eq!(compare(FCCMP_EQ, 0x3C00, 0x4000, 0), (0x5000_0000, 0));
}

/// Before #399 `FCSEL H` was refused.
#[test]
fn fcsel_h_selects_only_the_half_element() {
    const FCSEL_EQ: u32 = 0x1EE2_0C20; // fcsel h0,h1,h2,eq
    for (nzcv, want) in [(0x4000_0000, 0x1234), (0, 0xABCD)] {
        let mut a = Aarch64ArchState::new();
        a.nzcv = nzcv;
        a.v[0] = ONES;
        a.v[1] = (ONES << 16) | 0x1234;
        a.v[2] = (ONES << 16) | 0xABCD;
        run(&mut a, FCSEL_EQ);
        assert_eq!((a.v[0], a.fpsr), (want, 0), "NZCV {nzcv:#x}");
    }
}

/// Before #399 `FMOV H, #imm` was refused. `VFPExpandImm` for N = 16.
#[test]
fn fmov_h_immediate_expands_to_half_precision() {
    check1(0x1EEE_1000, 0, RN, 0x3C00, 0); // #1.0
    check1(0x1EF8_1000, 0, RN, 0xB000, 0); // #-0.125
    check1(0x1EE7_F000, 0, RN, 0x4FC0, 0); // #31.0
}

/// Before #399 `FMOV` between a GPR and an H register was refused.
#[test]
fn fmov_between_gpr_and_h_moves_sixteen_bits() {
    let x = 0xFFFF_FFFF_1234_ABCD;
    from_gpr(0x1EE7_0020, x, RN, 0xABCD, 0); // fmov h0,w1
    from_gpr(0x9EE7_0020, x, RN, 0xABCD, 0); // fmov h0,x1
    to_gpr(0x1EE6_0020, 0xFC01, RN, 0xFC01, 0); // fmov w0,h1
    to_gpr(0x9EE6_0020, 0xFC01, RN, 0xFC01, 0); // fmov x0,h1
}

/// Before #399 `SCVTF`/`UCVTF` to H were refused.
#[test]
fn scvtf_ucvtf_h_from_gpr_round_and_overflow() {
    const SCVTF_W: u32 = 0x1EE2_0020;
    const UCVTF_W: u32 = 0x1EE3_0020;
    const SCVTF_X: u32 = 0x9EE2_0020;
    const UCVTF_X: u32 = 0x9EE3_0020;
    // The W forms must ignore X1[63:32].
    from_gpr(SCVTF_W, 0xAAAA_AAAA_0000_0001, RN, 0x3C00, 0);
    from_gpr(SCVTF_W, 0x0000_0000_FFFF_FFFF, RN, 0xBC00, 0);
    from_gpr(UCVTF_W, 0xAAAA_AAAA_0000_0001, RN, 0x3C00, 0);
    from_gpr(SCVTF_X, u64::MAX, RN, 0xBC00, 0);
    // 2049 is halfway between 2048 (0x6800) and 2050 (0x6801).
    from_gpr(SCVTF_W, 2049, RN, 0x6800, IXC);
    from_gpr(SCVTF_W, 2049, RP, 0x6801, IXC);
    // 65519 rounds down to 65504 under RN; 65520 is the tie that overflows.
    from_gpr(UCVTF_W, 65519, RN, 0x7BFF, IXC);
    from_gpr(UCVTF_W, 65520, RN, 0x7C00, OFC | IXC);
    from_gpr(UCVTF_X, u64::MAX, RN, 0x7C00, OFC | IXC);
    from_gpr(UCVTF_X, u64::MAX, RZ, 0x7BFF, OFC | IXC);
}

/// Before #399 `FCVT*` from H to a GPR were refused.
#[test]
fn fcvtz_h_to_gpr_truncates_saturates_and_flags() {
    const ZS_W: u32 = 0x1EF8_0020;
    const ZU_W: u32 = 0x1EF9_0020;
    const ZS_X: u32 = 0x9EF8_0020;
    to_gpr(ZS_W, 0x3E00, RN, 1, IXC); // 1.5
    to_gpr(ZS_W, 0xBE00, RN, 0xFFFF_FFFF, IXC); // -1.5, W result zero-extended
    to_gpr(ZU_W, 0xBC00, RN, 0, IOC); // -1.0 is out of the unsigned range
    to_gpr(ZU_W, 0xB800, RN, 0, IXC); // -0.5 truncates to 0: only inexact
    to_gpr(ZS_X, 0x7E00, RN, 0, IOC); // NaN
    to_gpr(ZS_W, 0x7C00, RN, 0x7FFF_FFFF, IOC);
    to_gpr(ZS_W, 0xFC00, RN, 0x8000_0000, IOC);
    to_gpr(ZS_X, 0x7BFF, RN, 65504, 0);
}

/// Before #399 the rounding-mode `FCVT*` forms from H were refused. The mode
/// comes from the opcode, not FPCR.RMode.
#[test]
fn fcvt_h_to_gpr_uses_the_rounding_mode_of_the_opcode() {
    // (opcode, result for 2.5 = 0x4100)
    let cases = [
        (0x1EE0_0020, 2), // fcvtns
        (0x1EE1_0020, 2), // fcvtnu
        (0x1EE8_0020, 3), // fcvtps
        (0x1EE9_0020, 3), // fcvtpu
        (0x1EF0_0020, 2), // fcvtms
        (0x1EF1_0020, 2), // fcvtmu
        (0x1EE4_0020, 3), // fcvtas
        (0x1EE5_0020, 3), // fcvtau
    ];
    for (op, want) in cases {
        to_gpr(op, 0x4100, RZ, want, IXC);
    }
    to_gpr(0x1EF0_0020, 0xC100, RN, 0xFFFF_FFFD, IXC); // fcvtms(-2.5) = -3
}

/// Before #399 these conversions were refused; FZ16 must flush their subnormal
/// input before rounding.
#[test]
fn fz16_flushes_a_subnormal_half_input_to_integer_conversion() {
    const FCVTPS: u32 = 0x1EE8_0020;
    to_gpr(FCVTPS, 0x0001, RN, 1, IXC);
    to_gpr(FCVTPS, 0x0001, FZ16, 0, 0);
}

/// Before #399 the fixed-point H conversions were refused.
#[test]
fn fixed_point_conversions_h_scale_by_fbits() {
    from_gpr(0x1EC2_F020, 24, RN, 0x3E00, 0); // scvtf h0,w1,#4: 24/16
    from_gpr(0x9EC3_F020, 24, RN, 0x3E00, 0); // ucvtf h0,x1,#4
    to_gpr(0x1ED8_F020, 0x3E00, RN, 24, 0); // fcvtzs w0,h1,#4
    to_gpr(0x9ED9_F020, 0x3E00, RN, 24, 0); // fcvtzu x0,h1,#4
                                            // (1 + 2^-10) * 16 = 16.015625.
    to_gpr(0x9ED9_F020, 0x3C01, RN, 16, IXC);
}

/// Before #399 `FABD H0,H1,H2` (scalar three same FP16) was refused.
#[test]
fn scalar_advsimd_fabd_h_returns_the_absolute_difference() {
    const FABD: u32 = 0x7EC2_1420;
    check(FABD, 0x3C00, 0x4200, RN, 0x4000, 0); // |1 - 3|
    check(FABD, 0x4200, 0x3C00, RN, 0x4000, 0);
}

/// Before #399 `SCVTF`/`UCVTF H0,H1` (scalar two-register misc FP16) were
/// refused. The source is the 16-bit integer in H1.
#[test]
fn scalar_advsimd_scvtf_ucvtf_h_convert_a_16_bit_integer() {
    const SCVTF: u32 = 0x5E79_D820;
    const UCVTF: u32 = 0x7E79_D820;
    check1(SCVTF, 0xFFFF, RN, 0xBC00, 0); // -1
    check1(UCVTF, 0x0001, RN, 0x3C00, 0);
    check1(UCVTF, 0xFFFF, RN, 0x7C00, OFC | IXC); // 65535 >= 65520
    check1(UCVTF, 0xFFFF, RZ, 0x7BFF, IXC); // truncates to 65504, in range
}

/// Before #399 `FCVTZS`/`FCVTZU H0,H1` (scalar two-register misc FP16) were
/// refused. The result is a 16-bit integer in H0.
#[test]
fn scalar_advsimd_fcvtz_h_produces_a_16_bit_integer() {
    const ZS: u32 = 0x5EF9_B820;
    const ZU: u32 = 0x7EF9_B820;
    check1(ZS, 0x3E00, RN, 0x0001, IXC); // 1.5
    check1(ZS, 0xBE00, RN, 0xFFFF, IXC); // -1.5
    check1(ZU, 0x7BFF, RN, 0xFFE0, 0); // 65504
    check1(ZU, 0xBC00, RN, 0x0000, IOC); // -1.0
    check1(ZS, 0x7BFF, RN, 0x7FFF, IOC); // 65504 saturates
}

/// Before #399 (and #185's write mask) FPCR.FZ16 read back as zero.
#[test]
fn msr_fpcr_keeps_fz16() {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    a.x[0] = u64::from(FZ16);
    run(&mut a, 0xD51B_4400); // msr fpcr,x0
    run(&mut a, 0xD53B_4401); // mrs x1,fpcr
    assert_eq!(a.x[1], u64::from(FZ16));
}
