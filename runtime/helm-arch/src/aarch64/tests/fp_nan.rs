//! Scalar FP NaN results and FMAX/FMIN/FMAXNM/FMINNM, issue #180 (slice of #39).
//!
//! The interpreter computed every FP result with host `f32`/`f64` operators and
//! stored whatever bits came back. For a non-NaN result that is right: IEEE
//! round-to-nearest gives the same number on every host. For a NaN it is not:
//! Rust leaves NaN payloads unspecified, x86 returns its own default NaN
//! (`0xFFF8…`, sign set) for an invalid operation and returns the first quiet
//! NaN without giving a signalling NaN priority, and `FPCR.DN` was never read.
//! FMAX/FMIN compared with `>=`/`<=`, which drops a NaN first operand and picks
//! the wrong zero.
//!
//! Every expected value below comes from the Arm pseudocode, not from helm:
//! `FPProcessNaNs`/`FPProcessNaNs3` (signalling NaN first, then operand order;
//! the chosen NaN is quieted; `FPDefaultNaN` instead when `FPCR.DN = 1`),
//! `FPDefaultNaN` (sign 0, quiet bit set, zero payload), `FPMax`/`FPMin` (the
//! max of `+0` and `-0` is `+0`), `FPMaxNum`/`FPMinNum` (a lone quiet NaN loses
//! to a number), `FPMulAdd` (addend first; a quiet-NaN addend with `0 * inf` is
//! the default NaN), `FPNeg` (flips the sign of a NaN too) and `FPConvertNaN`.
use super::harness::*;

// Instruction encodings (assembled with llvm-mc). Dd = 0, Dn = 1, Dm = 2, Da = 3.
const FADD_D: u32 = 0x1E62_2820;
const FSUB_D: u32 = 0x1E62_3820;
const FMUL_D: u32 = 0x1E62_0820;
const FDIV_D: u32 = 0x1E62_1820;
const FMAX_D: u32 = 0x1E62_4820;
const FMIN_D: u32 = 0x1E62_5820;
const FMAXNM_D: u32 = 0x1E62_6820;
const FMINNM_D: u32 = 0x1E62_7820;
const FNMUL_D: u32 = 0x1E62_8820;
const FSQRT_D: u32 = 0x1E61_C020;
const FMADD_D: u32 = 0x1F42_0C20;
const FMSUB_D: u32 = 0x1F42_8C20;
const FNMADD_D: u32 = 0x1F62_0C20;
const FNMSUB_D: u32 = 0x1F62_8C20;
const FCVT_D_FROM_S: u32 = 0x1E22_C020;
const FCVT_S_FROM_D: u32 = 0x1E62_4020;
const FRINTN_D: u32 = 0x1E64_4020;
const FABD_D: u32 = 0x7EE2_D420;
const FADD_S: u32 = 0x1E22_2820;
const FDIV_S: u32 = 0x1E22_1820;
const FMAX_S: u32 = 0x1E22_4820;
const FMIN_S: u32 = 0x1E22_5820;
const FMAXNM_S: u32 = 0x1E22_6820;

const FPCR_DN: u32 = 1 << 25;

// Double-precision operands.
const DEFAULT_NAN_D: u64 = 0x7FF8_0000_0000_0000;
const QNAN1_D: u64 = 0x7FF8_0000_0000_0001;
const QNAN2_NEG_D: u64 = 0xFFF8_0000_0000_0002;
const SNAN3_D: u64 = 0x7FF0_0000_0000_0003;
const SNAN3_QUIETED_D: u64 = 0x7FF8_0000_0000_0003;
const SNAN5_NEG_D: u64 = 0xFFF0_0000_0000_0005;
const ONE_D: u64 = 0x3FF0_0000_0000_0000;
const TWO_D: u64 = 0x4000_0000_0000_0000;
const PZERO_D: u64 = 0;
const NZERO_D: u64 = 0x8000_0000_0000_0000;
const PINF_D: u64 = 0x7FF0_0000_0000_0000;
const MINUS_ONE_D: u64 = 0xBFF0_0000_0000_0000;

// Single-precision operands.
const DEFAULT_NAN_S: u32 = 0x7FC0_0000;
const QNAN1_S: u32 = 0x7FC0_0001;
const SNAN3_S: u32 = 0x7F80_0003;
const SNAN3_QUIETED_S: u32 = 0x7FC0_0003;
const ONE_S: u32 = 0x3F80_0000;
const PZERO_S: u32 = 0;
const NZERO_S: u32 = 0x8000_0000;

/// Run one FP instruction with V1 = n, V2 = m, V3 = a and the given FPCR;
/// return V0.
fn run(insn: u32, n: u64, m: u64, a: u64, fpcr: u32) -> u128 {
    let (mut c, mut mem) = cpu_with_code(&[insn]);
    c.v[0] = 0xDEAD_BEEF_DEAD_BEEF_DEAD_BEEF_DEAD_BEEF;
    c.v[1] = u128::from(n);
    c.v[2] = u128::from(m);
    c.v[3] = u128::from(a);
    c.fpcr = fpcr;
    step(&mut c, &mut mem).unwrap();
    c.v[0]
}

fn d(insn: u32, n: u64, m: u64) -> u64 {
    run(insn, n, m, 0, 0) as u64
}

fn s(insn: u32, n: u32, m: u32) -> u32 {
    run(insn, u64::from(n), u64::from(m), 0, 0) as u32
}

#[track_caller]
fn assert_bits_d(got: u64, want: u64, what: &str) {
    assert_eq!(got, want, "{what}: got {got:#018x}, want {want:#018x}");
}

#[track_caller]
fn assert_bits_s(got: u32, want: u32, what: &str) {
    assert_eq!(got, want, "{what}: got {got:#010x}, want {want:#010x}");
}

// ── Invalid operations give the Arm default NaN ─────────────────────────────

#[test]
fn invalid_operations_give_the_arm_default_nan_not_the_host_one() {
    assert_bits_d(d(FDIV_D, PZERO_D, PZERO_D), DEFAULT_NAN_D, "FDIV 0/0");
    assert_bits_d(d(FSUB_D, PINF_D, PINF_D), DEFAULT_NAN_D, "FSUB inf-inf");
    assert_bits_d(
        d(FADD_D, PINF_D, PINF_D | NZERO_D),
        DEFAULT_NAN_D,
        "FADD inf+(-inf)",
    );
    assert_bits_d(d(FMUL_D, PZERO_D, PINF_D), DEFAULT_NAN_D, "FMUL 0*inf");
    assert_bits_d(d(FSQRT_D, MINUS_ONE_D, 0), DEFAULT_NAN_D, "FSQRT -1");
    assert_bits_s(s(FDIV_S, PZERO_S, PZERO_S), DEFAULT_NAN_S, "FDIV S 0/0");
}

#[test]
fn fsqrt_of_minus_zero_is_still_minus_zero() {
    assert_bits_d(d(FSQRT_D, NZERO_D, 0), NZERO_D, "FSQRT -0");
}

#[test]
fn ordinary_results_are_unchanged() {
    assert_bits_d(d(FADD_D, ONE_D, ONE_D), TWO_D, "FADD 1+1");
    assert_bits_d(d(FDIV_D, TWO_D, TWO_D), ONE_D, "FDIV 2/2");
    assert_bits_d(d(FMAX_D, ONE_D, TWO_D), TWO_D, "FMAX 1,2");
    assert_bits_d(d(FMIN_D, ONE_D, TWO_D), ONE_D, "FMIN 1,2");
}

// ── NaN propagation: signalling first, then operand order, quieted ──────────

#[test]
fn a_signalling_nan_in_the_second_operand_beats_a_quiet_nan_in_the_first() {
    assert_bits_d(
        d(FADD_D, QNAN1_D, SNAN3_D),
        SNAN3_QUIETED_D,
        "FADD qNaN, sNaN",
    );
    assert_bits_d(
        d(FMUL_D, QNAN1_D, SNAN3_D),
        SNAN3_QUIETED_D,
        "FMUL qNaN, sNaN",
    );
    assert_bits_s(
        s(FADD_S, QNAN1_S, SNAN3_S),
        SNAN3_QUIETED_S,
        "FADD S qNaN, sNaN",
    );
}

#[test]
fn with_two_quiet_nans_the_first_operand_is_returned() {
    assert_bits_d(
        d(FADD_D, QNAN1_D, QNAN2_NEG_D),
        QNAN1_D,
        "FADD qNaN1, qNaN2",
    );
    assert_bits_d(
        d(FSUB_D, QNAN2_NEG_D, QNAN1_D),
        QNAN2_NEG_D,
        "FSUB qNaN2, qNaN1",
    );
}

#[test]
fn a_signalling_nan_is_quieted_keeping_its_sign_and_payload() {
    assert_bits_d(
        d(FADD_D, SNAN5_NEG_D, ONE_D),
        0xFFF8_0000_0000_0005,
        "FADD -sNaN, 1",
    );
    assert_bits_d(d(FDIV_D, ONE_D, SNAN3_D), SNAN3_QUIETED_D, "FDIV 1, sNaN");
}

#[test]
fn fpcr_dn_replaces_a_propagated_nan_with_the_default_nan() {
    let got = run(FADD_D, QNAN2_NEG_D, ONE_D, 0, FPCR_DN) as u64;
    assert_bits_d(got, DEFAULT_NAN_D, "FADD qNaN with DN");
    let got = run(FMUL_D, ONE_D, SNAN3_D, 0, FPCR_DN) as u64;
    assert_bits_d(got, DEFAULT_NAN_D, "FMUL sNaN with DN");
    let got = run(FADD_S, QNAN1_S.into(), ONE_S.into(), 0, FPCR_DN) as u32;
    assert_bits_s(got, DEFAULT_NAN_S, "FADD S qNaN with DN");
}

#[test]
fn fpcr_dn_leaves_ordinary_results_alone() {
    let got = run(FADD_D, ONE_D, ONE_D, 0, FPCR_DN) as u64;
    assert_bits_d(got, TWO_D, "FADD 1+1 with DN");
}

// ── FMAX / FMIN ──────────────────────────────────────────────────────────────

#[test]
fn fmax_and_fmin_return_a_nan_in_either_operand() {
    assert_bits_d(d(FMAX_D, QNAN1_D, ONE_D), QNAN1_D, "FMAX qNaN, 1");
    assert_bits_d(d(FMAX_D, ONE_D, QNAN1_D), QNAN1_D, "FMAX 1, qNaN");
    assert_bits_d(d(FMIN_D, QNAN1_D, ONE_D), QNAN1_D, "FMIN qNaN, 1");
    assert_bits_d(d(FMIN_D, ONE_D, QNAN1_D), QNAN1_D, "FMIN 1, qNaN");
    assert_bits_d(
        d(FMAX_D, QNAN1_D, SNAN3_D),
        SNAN3_QUIETED_D,
        "FMAX qNaN, sNaN",
    );
    assert_bits_s(s(FMAX_S, QNAN1_S, ONE_S), QNAN1_S, "FMAX S qNaN, 1");
    assert_bits_s(s(FMIN_S, QNAN1_S, ONE_S), QNAN1_S, "FMIN S qNaN, 1");
}

#[test]
fn fmax_of_opposite_zeros_is_plus_zero_and_fmin_is_minus_zero() {
    assert_bits_d(d(FMAX_D, NZERO_D, PZERO_D), PZERO_D, "FMAX -0, +0");
    assert_bits_d(d(FMAX_D, PZERO_D, NZERO_D), PZERO_D, "FMAX +0, -0");
    assert_bits_d(d(FMIN_D, PZERO_D, NZERO_D), NZERO_D, "FMIN +0, -0");
    assert_bits_d(d(FMIN_D, NZERO_D, PZERO_D), NZERO_D, "FMIN -0, +0");
    assert_bits_s(s(FMAX_S, NZERO_S, PZERO_S), PZERO_S, "FMAX S -0, +0");
    assert_bits_s(s(FMIN_S, PZERO_S, NZERO_S), NZERO_S, "FMIN S +0, -0");
}

#[test]
fn fmaxnm_and_fminnm_prefer_the_number_over_a_lone_quiet_nan() {
    assert_bits_d(d(FMAXNM_D, QNAN1_D, ONE_D), ONE_D, "FMAXNM qNaN, 1");
    assert_bits_d(d(FMAXNM_D, ONE_D, QNAN1_D), ONE_D, "FMAXNM 1, qNaN");
    assert_bits_d(d(FMINNM_D, QNAN1_D, ONE_D), ONE_D, "FMINNM qNaN, 1");
    assert_bits_d(d(FMINNM_D, ONE_D, QNAN1_D), ONE_D, "FMINNM 1, qNaN");
    assert_bits_s(s(FMAXNM_S, QNAN1_S, ONE_S), ONE_S, "FMAXNM S qNaN, 1");
}

#[test]
fn fmaxnm_and_fminnm_still_propagate_a_signalling_nan() {
    assert_bits_d(
        d(FMAXNM_D, SNAN3_D, ONE_D),
        SNAN3_QUIETED_D,
        "FMAXNM sNaN, 1",
    );
    assert_bits_d(
        d(FMINNM_D, ONE_D, SNAN3_D),
        SNAN3_QUIETED_D,
        "FMINNM 1, sNaN",
    );
    assert_bits_s(
        s(FMAXNM_S, SNAN3_S, ONE_S),
        SNAN3_QUIETED_S,
        "FMAXNM S sNaN, 1",
    );
}

#[test]
fn fmaxnm_of_two_quiet_nans_returns_the_first() {
    assert_bits_d(
        d(FMAXNM_D, QNAN2_NEG_D, QNAN1_D),
        QNAN2_NEG_D,
        "FMAXNM qNaN2, qNaN1",
    );
}

#[test]
fn fmaxnm_and_fminnm_of_opposite_zeros_follow_the_fmax_rule() {
    assert_bits_d(d(FMAXNM_D, NZERO_D, PZERO_D), PZERO_D, "FMAXNM -0, +0");
    assert_bits_d(d(FMAXNM_D, PZERO_D, NZERO_D), PZERO_D, "FMAXNM +0, -0");
    assert_bits_d(d(FMINNM_D, PZERO_D, NZERO_D), NZERO_D, "FMINNM +0, -0");
    assert_bits_d(d(FMINNM_D, NZERO_D, PZERO_D), NZERO_D, "FMINNM -0, +0");
}

// ── FNMUL negates after the NaN rules ────────────────────────────────────────

#[test]
fn fnmul_of_zero_and_infinity_gives_the_negated_default_nan() {
    assert_bits_d(
        d(FNMUL_D, PZERO_D, PINF_D),
        0xFFF8_0000_0000_0000,
        "FNMUL 0*inf",
    );
}

#[test]
fn fnmul_negates_a_propagated_nan() {
    assert_bits_d(
        d(FNMUL_D, QNAN1_D, ONE_D),
        0xFFF8_0000_0000_0001,
        "FNMUL qNaN, 1",
    );
}

// ── Fused multiply-add ───────────────────────────────────────────────────────

#[test]
fn fmadd_with_a_quiet_nan_addend_and_zero_times_infinity_gives_the_default_nan() {
    let got = run(FMADD_D, PZERO_D, PINF_D, QNAN1_D, 0) as u64;
    assert_bits_d(got, DEFAULT_NAN_D, "FMADD qNaN + 0*inf");
}

#[test]
fn fmadd_checks_the_addend_first_among_quiet_nans() {
    let got = run(FMADD_D, QNAN2_NEG_D, ONE_D, QNAN1_D, 0) as u64;
    assert_bits_d(got, QNAN1_D, "FMADD addend qNaN1, n qNaN2");
}

#[test]
fn fmadd_gives_a_signalling_multiplicand_priority_over_a_quiet_addend() {
    let got = run(FMADD_D, SNAN3_D, ONE_D, QNAN1_D, 0) as u64;
    assert_bits_d(got, SNAN3_QUIETED_D, "FMADD addend qNaN, n sNaN");
}

#[test]
fn fmsub_negates_a_nan_in_the_first_multiplicand() {
    let got = run(FMSUB_D, QNAN1_D, ONE_D, ONE_D, 0) as u64;
    assert_bits_d(got, 0xFFF8_0000_0000_0001, "FMSUB n qNaN");
}

#[test]
fn fnmadd_and_fnmsub_negate_a_nan_addend() {
    let got = run(FNMADD_D, ONE_D, ONE_D, QNAN1_D, 0) as u64;
    assert_bits_d(got, 0xFFF8_0000_0000_0001, "FNMADD a qNaN");
    let got = run(FNMSUB_D, ONE_D, ONE_D, QNAN1_D, 0) as u64;
    assert_bits_d(got, 0xFFF8_0000_0000_0001, "FNMSUB a qNaN");
}

#[test]
fn fused_ordinary_results_are_unchanged() {
    // 1*2 + 1 = 3; 1 - 1*2 = -1.
    let got = run(FMADD_D, ONE_D, TWO_D, ONE_D, 0) as u64;
    assert_bits_d(got, 3.0f64.to_bits(), "FMADD 1*2+1");
    let got = run(FMSUB_D, ONE_D, TWO_D, ONE_D, 0) as u64;
    assert_bits_d(got, MINUS_ONE_D, "FMSUB 1-1*2");
}

// ── FCVT, FRINT, FABD ────────────────────────────────────────────────────────

#[test]
fn fcvt_converts_a_nan_by_the_arm_payload_rule_and_honours_dn() {
    // FPConvertNaN 64->32: sign : ones : '1' : frac<50:29>.
    let got = run(FCVT_S_FROM_D, 0x7FF0_0000_2000_0001, 0, 0, 0) as u32;
    assert_bits_s(got, 0x7FC0_0001, "FCVT S, D sNaN");
    // 32->64: sign : ones : '1' : frac<21:0> : zeros(29).
    let got = run(FCVT_D_FROM_S, 0xFF80_0001, 0, 0, 0) as u64;
    assert_bits_d(got, 0xFFF8_0000_2000_0000, "FCVT D, S -sNaN");
    let got = run(FCVT_S_FROM_D, QNAN2_NEG_D, 0, 0, FPCR_DN) as u32;
    assert_bits_s(got, DEFAULT_NAN_S, "FCVT S, D qNaN with DN");
    let got = run(FCVT_D_FROM_S, u64::from(QNAN1_S), 0, 0, FPCR_DN) as u64;
    assert_bits_d(got, DEFAULT_NAN_D, "FCVT D, S qNaN with DN");
}

#[test]
fn frint_quiets_a_signalling_nan_and_honours_dn() {
    assert_bits_d(d(FRINTN_D, SNAN3_D, 0), SNAN3_QUIETED_D, "FRINTN sNaN");
    let got = run(FRINTN_D, QNAN2_NEG_D, 0, 0, FPCR_DN) as u64;
    assert_bits_d(got, DEFAULT_NAN_D, "FRINTN qNaN with DN");
}

#[test]
fn fabd_takes_the_signalling_nan_and_clears_its_sign() {
    assert_bits_d(
        d(FABD_D, QNAN2_NEG_D, SNAN3_D),
        SNAN3_QUIETED_D,
        "FABD qNaN, sNaN",
    );
    assert_bits_d(
        d(FABD_D, QNAN2_NEG_D, ONE_D),
        0x7FF8_0000_0000_0002,
        "FABD -qNaN, 1",
    );
}
