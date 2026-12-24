//! FPSR cumulative exception flags for scalar S and D operations (issue #181),
//! and the exact rounding-error signs they are computed from.
//!
//! FP arithmetic runs on host `f32`/`f64` operators, which round to nearest
//! even, the Arm default. The host also records exceptions, but only in its
//! own FP environment (MXCSR on x86): Rust gives no ordered access to it and
//! reading it would leak host state into the guest (design rule 8). So the
//! exceptions are worked out here from the operands and the host result:
//!
//! - **Invalid operation (IOC)**: only possible when the result is a NaN, so it
//!   is decided on the NaN path `fp_nan` already takes (`nan_flags*`).
//! - **Divide by zero (DZC)**: a finite nonzero dividend over zero.
//! - **Overflow (OFC)**: an infinite result from finite operands; it always
//!   adds Inexact, as `FPRound` sets `error = 1.0`.
//! - **Inexact (IXC)** and **Underflow (UFC)**: from the sign of the exact
//!   rounding error, `exact - r` (the `err_*` functions). `FPRound` detects
//!   tininess **before rounding** (`biased_exp` is taken from the unrounded
//!   exponent) and raises Underflow only when the result is also inexact (UFE
//!   trapping is not implemented); see [`round_flags`].
//!
//! The common path stays short: the flags are sticky, so the error is not
//! computed at all while `FPSR.IXC` is already set, unless the result is small
//! enough that Underflow has to be decided.
//!
//! The `err_*` functions return how the exact result compares with the
//! round-to-nearest result `r` (`Less`: exact < r). That is also what directed
//! rounding needs (issue #182): round toward +inf steps `r` up one ulp when the
//! exact value is `Greater`, and so on. For S operations the exact value is
//! built in `f64`, where it is exact or a double-double; for D operations an
//! error-free transformation (TwoSum, an `fma` residue) answers in the normal
//! range, and an exact integer sum ([`exact_sign`]) answers near underflow and
//! for fused multiply-add.

use super::fp_nan::{Fmt, F32, F64};
use super::fp_round::{exact_zero_sign, flush, flush2, rmode, round, FPCR_FZ};
use core::cmp::Ordering;

/// FPSR.IOC, Invalid Operation cumulative flag.
pub(super) const FPSR_IOC: u32 = 1 << 0;
/// FPSR.DZC, Divide by Zero.
pub(super) const FPSR_DZC: u32 = 1 << 1;
/// FPSR.OFC, Overflow.
pub(super) const FPSR_OFC: u32 = 1 << 2;
/// FPSR.UFC, Underflow.
pub(super) const FPSR_UFC: u32 = 1 << 3;
/// FPSR.IXC, Inexact.
pub(super) const FPSR_IXC: u32 = 1 << 4;

// ── Flags ────────────────────────────────────────────────────────────────────

/// IOC for a one-operand operation whose result is a NaN: a signalling NaN
/// operand, or no NaN operand at all (an invalid operation such as the square
/// root of a negative number). A quiet NaN operand raises nothing.
#[inline]
pub(super) fn nan_flags1(f: Fmt, a: u64) -> u32 {
    if f.is_snan(a) || !f.is_nan(a) {
        FPSR_IOC
    } else {
        0
    }
}

/// IOC for a two-operand operation whose result is a NaN (`FPProcessNaNs`, or
/// an invalid operation when neither operand is a NaN).
#[inline]
pub(super) fn nan_flags2(f: Fmt, a: u64, b: u64) -> u32 {
    if f.is_snan(a) || f.is_snan(b) || (!f.is_nan(a) && !f.is_nan(b)) {
        FPSR_IOC
    } else {
        0
    }
}

/// IOC for `FPMulAdd(addend, n, m)` whose result is a NaN: a signalling NaN,
/// no NaN at all (0 * inf, or inf - inf), or a quiet-NaN addend with
/// 0 * inf, which `FPMulAdd` reports as invalid.
#[inline]
pub(super) fn nan_flags_muladd(f: Fmt, addend: u64, n: u64, m: u64) -> u32 {
    let inf_times_zero = (f.is_inf(n) && f.is_zero(m)) || (f.is_zero(n) && f.is_inf(m));
    let any_snan = f.is_snan(addend) || f.is_snan(n) || f.is_snan(m);
    let no_nan = !f.is_nan(addend) && !f.is_nan(n) && !f.is_nan(m);
    if any_snan || no_nan || (f.is_nan(addend) && inf_times_zero) {
        FPSR_IOC
    } else {
        0
    }
}

/// IOC for FPMax/FPMin/FPMaxNum/FPMinNum: only a signalling NaN.
#[inline]
pub(super) fn snan_flags2(f: Fmt, a: u64, b: u64) -> u32 {
    if f.is_snan(a) || f.is_snan(b) {
        FPSR_IOC
    } else {
        0
    }
}

/// IOC for `FPCompare`: a signalling NaN, or any NaN when the compare signals
/// NaNs (FCMPE, FCCMPE).
#[inline]
pub(super) fn compare_flags(f: Fmt, a: u64, b: u64, signal_nans: bool) -> u32 {
    let nan = f.is_nan(a) || f.is_nan(b);
    if f.is_snan(a) || f.is_snan(b) || (signal_nans && nan) {
        FPSR_IOC
    } else {
        0
    }
}

/// OFC, UFC and IXC for a rounded, non-NaN result `r` (raw bits in format
/// `f`), given whether every operand was finite and, lazily, the sign of the
/// exact rounding error (`exact` compared with `r`).
///
/// `FPRound`: an infinite result from finite operands overflowed, and that is
/// always inexact. Tininess is decided before rounding: the exact value is
/// tiny when `|r|` is below the smallest normal, or when `r` is exactly the
/// smallest normal and the exact value lies below it (it was rounded up).
/// Underflow needs tiny *and* inexact. The error is only computed when IXC
/// is not already set or when Underflow is possible.
#[inline]
pub(super) fn round_flags(
    f: Fmt,
    fpsr: u32,
    r: u64,
    operands_finite: bool,
    err: impl FnOnce() -> Ordering,
) -> u32 {
    if f.is_inf(r) {
        return if operands_finite {
            FPSR_OFC | FPSR_IXC
        } else {
            0
        };
    }
    let mag = f.abs(r);
    let maybe_tiny = mag <= f.min_normal();
    if fpsr & FPSR_IXC != 0 && !maybe_tiny {
        return 0;
    }
    let ord = err();
    if ord == Ordering::Equal {
        return 0;
    }
    let negative = r != mag;
    let exact_below_r = (ord == Ordering::Less) != negative;
    let tiny = mag < f.min_normal() || exact_below_r;
    if maybe_tiny && tiny {
        FPSR_UFC | FPSR_IXC
    } else {
        FPSR_IXC
    }
}

/// `FPToFixed`'s flags for converting `x` (already scaled by 2^fbits) whose
/// value rounded to an integer is `rounded`, into an integer that holds
/// `[lo, hi)`: IOC for a NaN or a value out of range, otherwise IXC when the
/// rounding was inexact. `f64` holds every S and D value exactly.
#[inline]
pub(super) fn to_int_flags(x: f64, rounded: f64, lo: f64, hi: f64) -> u32 {
    if x.is_nan() || rounded < lo || rounded >= hi {
        FPSR_IOC
    } else if rounded != x {
        FPSR_IXC
    } else {
        0
    }
}

/// The `[lo, hi)` range of an integer destination.
#[inline]
pub(super) fn int_range(signed: bool, is64: bool) -> (f64, f64) {
    match (signed, is64) {
        (true, true) => (-9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0),
        (true, false) => (-2_147_483_648.0, 2_147_483_648.0),
        (false, true) => (0.0, 18_446_744_073_709_551_616.0),
        (false, false) => (0.0, 4_294_967_296.0),
    }
}

/// IXC for an integer `src` converted to the float `f` (as an `f64`, which
/// holds every S and D value): inexact when the float is not that integer.
#[inline]
pub(super) fn from_int_flags(src: i128, f: f64) -> u32 {
    if f as i128 != src {
        FPSR_IXC
    } else {
        0
    }
}

// ── Exact rounding-error signs: S operands, computed in f64 ─────────────────

/// `TwoSum`: the exact error `a + b - s` of `s = RN(a + b)`, for finite `s`.
#[inline]
fn two_sum_err(a: f64, b: f64, s: f64) -> f64 {
    let bb = s - a;
    (a - (s - bb)) + (b - bb)
}

#[inline]
fn sign_of(x: f64) -> Ordering {
    x.partial_cmp(&0.0).unwrap_or(Ordering::Equal)
}

/// How `hi + lo` (a double-double: `lo` at most half an ulp of `hi`) compares
/// with the S value `r`. `hi - r` is a multiple of an ulp of `hi` (or is `hi`
/// itself when `r` is zero), so when it is nonzero it outweighs `lo`.
#[inline]
fn cmp_dd(hi: f64, lo: f64, r: f64) -> Ordering {
    let d = hi - r;
    if d != 0.0 {
        sign_of(d)
    } else {
        sign_of(lo)
    }
}

/// S `a + b` against its RN result `r`.
#[inline]
pub(super) fn err_add_s(a: f32, b: f32, r: f32) -> Ordering {
    let (a, b) = (f64::from(a), f64::from(b));
    let s = a + b;
    cmp_dd(s, two_sum_err(a, b, s), f64::from(r))
}

/// S `a * b` against `r`: the product of two S values is exact in `f64`.
#[inline]
pub(super) fn err_mul_s(a: f32, b: f32, r: f32) -> Ordering {
    (f64::from(a) * f64::from(b))
        .partial_cmp(&f64::from(r))
        .unwrap_or(Ordering::Equal)
}

/// S `a / b` against `q`: the sign of `a - q*b` (exact in `f64`), turned by
/// the sign of `b`.
#[inline]
pub(super) fn err_div_s(a: f32, b: f32, q: f32) -> Ordering {
    let ord = f64::from(a)
        .partial_cmp(&(f64::from(q) * f64::from(b)))
        .unwrap_or(Ordering::Equal);
    if b < 0.0 {
        ord.reverse()
    } else {
        ord
    }
}

/// S `sqrt(x)` against `r` (`r >= 0`): the sign of `x - r*r`, exact in `f64`.
#[inline]
pub(super) fn err_sqrt_s(x: f32, r: f32) -> Ordering {
    let r = f64::from(r);
    f64::from(x)
        .partial_cmp(&(r * r))
        .unwrap_or(Ordering::Equal)
}

/// S `n * m + addend` against `r`: the product is exact in `f64` and TwoSum
/// makes the sum a double-double.
#[inline]
pub(super) fn err_muladd_s(n: f32, m: f32, addend: f32, r: f32) -> Ordering {
    let p = f64::from(n) * f64::from(m);
    let c = f64::from(addend);
    let s = p + c;
    cmp_dd(s, two_sum_err(p, c, s), f64::from(r))
}

// ── Exact rounding-error signs: D operands ──────────────────────────────────

/// Below this magnitude an `fma` residue of a D product, quotient or square
/// root could fall under the smallest subnormal and round to zero; the exact
/// integer sum answers instead. (A nonzero residue is a multiple of
/// 2^(e_r - 105) or so; it stays at or above 2^-1074 while `|r| >= 2^-969`.)
const FMA_RESIDUE_SAFE: f64 = f64::from_bits((1023 - 960) << 52);

/// D `a + b` against `r` (finite): TwoSum is exact at every magnitude.
#[inline]
pub(super) fn err_add_d(a: f64, b: f64, r: f64) -> Ordering {
    sign_of(two_sum_err(a, b, r))
}

/// D `a * b` against `r` (finite).
#[inline]
pub(super) fn err_mul_d(a: f64, b: f64, r: f64) -> Ordering {
    if a == 0.0 || b == 0.0 {
        return Ordering::Equal;
    }
    if r.abs() >= FMA_RESIDUE_SAFE {
        return sign_of(a.mul_add(b, -r));
    }
    exact_sign(&[Term::prod(a, b, false), Term::one(r, true)])
}

/// D `a / b` against `q` (finite, `b` nonzero): the sign of `a - q*b`,
/// turned by the sign of `b`.
#[inline]
pub(super) fn err_div_d(a: f64, b: f64, q: f64) -> Ordering {
    if a == 0.0 {
        return Ordering::Equal;
    }
    let ord = if a.abs() >= FMA_RESIDUE_SAFE && q.abs() >= f64::MIN_POSITIVE {
        sign_of((-q).mul_add(b, a))
    } else {
        exact_sign(&[Term::one(a, false), Term::prod(q, b, true)])
    };
    if b < 0.0 {
        ord.reverse()
    } else {
        ord
    }
}

/// D `sqrt(x)` against `r` (`x >= 0`): the sign of `x - r*r`.
#[inline]
pub(super) fn err_sqrt_d(x: f64, r: f64) -> Ordering {
    if x == 0.0 {
        return Ordering::Equal;
    }
    if x >= FMA_RESIDUE_SAFE {
        return sign_of((-r).mul_add(r, x));
    }
    exact_sign(&[Term::one(x, false), Term::prod(r, r, true)])
}

/// D `n * m + addend` against `r` (finite): the exact integer sum. Fused
/// multiply-add has no cheap error-free transformation, and this runs only
/// while IXC is clear or the result is tiny.
#[inline]
pub(super) fn err_muladd_d(n: f64, m: f64, addend: f64, r: f64) -> Ordering {
    exact_sign(&[
        Term::prod(n, m, false),
        Term::one(addend, false),
        Term::one(r, true),
    ])
}

/// One term of an exact sum: `±mant * 2^exp`.
#[derive(Clone, Copy)]
struct Term {
    neg: bool,
    mant: u128,
    exp: i32,
}

impl Term {
    /// The zero term, which adds nothing.
    const fn zero() -> Self {
        Self {
            neg: false,
            mant: 0,
            exp: EXACT_LSB,
        }
    }

    /// A finite D value as sign, integer significand and exponent.
    fn split(x: f64) -> (bool, u64, i32) {
        let bits = x.to_bits();
        let biased = ((bits >> 52) & 0x7FF) as i32;
        let frac = bits & ((1 << 52) - 1);
        let (mant, exp) = if biased == 0 {
            (frac, -1074)
        } else {
            (frac | (1 << 52), biased - 1075)
        };
        (bits >> 63 != 0, mant, exp)
    }

    fn one(x: f64, negate: bool) -> Self {
        let (neg, mant, exp) = Self::split(x);
        Self {
            neg: neg != negate,
            mant: u128::from(mant),
            exp,
        }
    }

    fn prod(a: f64, b: f64, negate: bool) -> Self {
        let (na, ma, ea) = Self::split(a);
        let (nb, mb, eb) = Self::split(b);
        Self {
            neg: (na != nb) != negate,
            mant: u128::from(ma) * u128::from(mb),
            exp: ea + eb,
        }
    }
}

/// Bit 0 of the accumulator weighs 2^EXACT_LSB, the least significant bit of
/// a product of two smallest subnormals.
const EXACT_LSB: i32 = -2148;
/// Enough 64-bit limbs for a product of two largest finite values (below
/// 2^2048, so bit 4196) plus a sign bit and carries from a few terms.
const EXACT_LIMBS: usize = 67;

/// The sign of a sum of finite terms, computed exactly in two's complement
/// fixed point. Slow (a few hundred word operations); used only near
/// underflow and for D fused multiply-add.
fn exact_sign(terms: &[Term]) -> Ordering {
    let mut acc = [0u64; EXACT_LIMBS];
    for t in terms {
        if t.mant == 0 {
            continue;
        }
        let pos = (t.exp - EXACT_LSB) as usize;
        let (limb, sh) = (pos / 64, (pos % 64) as u32);
        let (m0, m1) = (t.mant as u64, (t.mant >> 64) as u64);
        let words = if sh == 0 {
            [m0, m1, 0]
        } else {
            [m0 << sh, (m1 << sh) | (m0 >> (64 - sh)), m1 >> (64 - sh)]
        };
        let mut carry = false;
        for (i, slot) in acc.iter_mut().enumerate().skip(limb) {
            let w = words.get(i - limb).copied().unwrap_or(0);
            if t.neg {
                let (d, b1) = slot.overflowing_sub(w);
                let (d, b2) = d.overflowing_sub(u64::from(carry));
                *slot = d;
                carry = b1 || b2;
            } else {
                let (s, c1) = slot.overflowing_add(w);
                let (s, c2) = s.overflowing_add(u64::from(carry));
                *slot = s;
                carry = c1 || c2;
            }
            if !carry && i >= limb + 2 {
                break;
            }
        }
    }
    if acc[EXACT_LIMBS - 1] >> 63 != 0 {
        Ordering::Less
    } else if acc.iter().all(|&w| w == 0) {
        Ordering::Equal
    } else {
        Ordering::Greater
    }
}

// ── Overflow threshold: is the exact magnitude at least 2^(emax+1)? ────────
//
// Asked only when round to nearest overflowed to infinity and a directed
// mode rounds the magnitude down (issue #182): such a value truncates to the
// largest finite value, and overflows only from 2^(emax+1) up. `negative` is
// the sign of the (infinite) nearest result, which is the exact value's.

/// 2^1023: two of these make the D threshold 2^1024, which no f64 holds.
const P2_1023: f64 = f64::from_bits(0x7FE0_0000_0000_0000);
/// 2^128, the S threshold, exact in f64.
const P2_128: f64 = f64::from_bits((1023 + 128) << 52);

/// The exact sum of `terms` minus 2^1024 is not negative.
fn at_least_2_1024(terms: &[Term]) -> bool {
    let mut all = [Term::zero(); 6];
    all[..terms.len()].copy_from_slice(terms);
    all[terms.len()] = Term::one(P2_1023, true);
    all[terms.len() + 1] = Term::one(P2_1023, true);
    exact_sign(&all[..terms.len() + 2]) != Ordering::Less
}

/// D `|a + b| >= 2^1024`.
pub(super) fn beyond_max_add_d(a: f64, b: f64, negative: bool) -> bool {
    at_least_2_1024(&[Term::one(a, negative), Term::one(b, negative)])
}

/// D `|a * b| >= 2^1024`.
pub(super) fn beyond_max_mul_d(a: f64, b: f64) -> bool {
    at_least_2_1024(&[Term::prod(a.abs(), b.abs(), false)])
}

/// D `|a / b| >= 2^1024`, as `|a| >= 2^1024 * |b|` (`b` finite, nonzero).
pub(super) fn beyond_max_div_d(a: f64, b: f64) -> bool {
    let t = Term::prod(P2_1023, b.abs(), true);
    exact_sign(&[Term::one(a.abs(), false), t, t]) != Ordering::Less
}

/// D `|n * m + addend| >= 2^1024`.
pub(super) fn beyond_max_muladd_d(n: f64, m: f64, addend: f64, negative: bool) -> bool {
    at_least_2_1024(&[Term::prod(n, m, negative), Term::one(addend, negative)])
}

/// `|hi + lo| >= 2^128` for a double-double `hi + lo`.
fn dd_at_least_2_128(hi: f64, lo: f64) -> bool {
    let (hi, lo) = if hi < 0.0 { (-hi, -lo) } else { (hi, lo) };
    cmp_dd(hi, lo, P2_128) != Ordering::Less
}

/// S `|a + b| >= 2^128`.
pub(super) fn beyond_max_add_s(a: f32, b: f32) -> bool {
    let (a, b) = (f64::from(a), f64::from(b));
    let s = a + b;
    dd_at_least_2_128(s, two_sum_err(a, b, s))
}

/// S `|a * b| >= 2^128`: the product is exact in f64.
pub(super) fn beyond_max_mul_s(a: f32, b: f32) -> bool {
    (f64::from(a) * f64::from(b)).abs() >= P2_128
}

/// S `|a / b| >= 2^128`, as `|a| >= 2^128 * |b|`, exact in f64.
pub(super) fn beyond_max_div_s(a: f32, b: f32) -> bool {
    f64::from(a).abs() >= P2_128 * f64::from(b).abs()
}

/// S `|n * m + addend| >= 2^128`.
pub(super) fn beyond_max_muladd_s(n: f32, m: f32, addend: f32) -> bool {
    let p = f64::from(n) * f64::from(m);
    let c = f64::from(addend);
    let s = p + c;
    dd_at_least_2_128(s, two_sum_err(p, c, s))
}

// ── Whole operations: result bits and flags ─────────────────────────────────

/// What a scalar arithmetic operation produced: the result bits (an S value
/// in the low 32 bits) and the FPSR flags it raises.
pub(super) type FpOut = (u64, u32);

/// FADD/FSUB on S or D. Operands are flushed under FPCR.FZ and the result is
/// rounded as FPCR.RMode says (issue #182).
pub(super) fn addsub(fpcr: u32, fpsr: u32, double: bool, nb: u64, mb: u64, sub: bool) -> FpOut {
    use super::fp_nan::fix_nan2;
    let f = if double { F64 } else { F32 };
    let (nb, mb, idc) = flush2(fpcr, f, nb, mb);
    // The second operand as added: FSUB adds its negation.
    let mb_added = if sub { f.neg(mb) } else { mb };
    let (rb, flags) = if double {
        let (n, m) = (f64::from_bits(nb), f64::from_bits(mb_added));
        let r = n + m;
        let rb = r.to_bits();
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F64, rb, nb, mb),
                nan_flags2(F64, nb, mb) | idc,
            );
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F64,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_add_d(n, m, r),
            || beyond_max_add_d(n, m, r < 0.0),
        )
    } else {
        let (n, m) = (f32::from_bits(nb as u32), f32::from_bits(mb_added as u32));
        let r = n + m;
        let rb = u64::from(r.to_bits());
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F32, rb, nb, mb),
                nan_flags2(F32, nb, mb) | idc,
            );
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F32,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_add_s(n, m, r),
            || beyond_max_add_s(n, m),
        )
    };
    let both_plus_zero = nb == 0 && mb_added == 0;
    (
        exact_zero_sign(fpcr, f, rb, flags, both_plus_zero),
        flags | idc,
    )
}

/// FMUL on S or D (FNMUL negates the result; the flags are the product's).
pub(super) fn mul(fpcr: u32, fpsr: u32, double: bool, nb: u64, mb: u64) -> FpOut {
    use super::fp_nan::fix_nan2;
    let f = if double { F64 } else { F32 };
    let (nb, mb, idc) = flush2(fpcr, f, nb, mb);
    let (rb, flags) = if double {
        let (n, m) = (f64::from_bits(nb), f64::from_bits(mb));
        let r = n * m;
        let rb = r.to_bits();
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F64, rb, nb, mb),
                nan_flags2(F64, nb, mb) | idc,
            );
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F64,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_mul_d(n, m, r),
            || beyond_max_mul_d(n, m),
        )
    } else {
        let (n, m) = (f32::from_bits(nb as u32), f32::from_bits(mb as u32));
        let r = n * m;
        let rb = u64::from(r.to_bits());
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F32, rb, nb, mb),
                nan_flags2(F32, nb, mb) | idc,
            );
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F32,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_mul_s(n, m, r),
            || beyond_max_mul_s(n, m),
        )
    };
    (rb, flags | idc)
}

/// FDIV on S or D: DZC for a finite nonzero dividend over zero.
pub(super) fn div(fpcr: u32, fpsr: u32, double: bool, nb: u64, mb: u64) -> FpOut {
    use super::fp_nan::fix_nan2;
    let f = if double { F64 } else { F32 };
    let (nb, mb, idc) = flush2(fpcr, f, nb, mb);
    let (rb, flags) = if double {
        let (n, m) = (f64::from_bits(nb), f64::from_bits(mb));
        let r = n / m;
        let rb = r.to_bits();
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F64, rb, nb, mb),
                nan_flags2(F64, nb, mb) | idc,
            );
        }
        if m == 0.0 {
            return (rb, if n.is_finite() { FPSR_DZC } else { 0 } | idc);
        }
        if m.is_infinite() && n.is_finite() {
            // x / inf is an exact signed zero in every rounding mode (#187).
            return (rb, idc);
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F64,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_div_d(n, m, r),
            || beyond_max_div_d(n, m),
        )
    } else {
        let (n, m) = (f32::from_bits(nb as u32), f32::from_bits(mb as u32));
        let r = n / m;
        let rb = u64::from(r.to_bits());
        if r.is_nan() {
            return (
                fix_nan2(fpcr, F32, rb, nb, mb),
                nan_flags2(F32, nb, mb) | idc,
            );
        }
        if m == 0.0 {
            return (rb, if n.is_finite() { FPSR_DZC } else { 0 } | idc);
        }
        if m.is_infinite() && n.is_finite() {
            // x / inf is an exact signed zero in every rounding mode (#187).
            return (rb, idc);
        }
        let finite = n.is_finite() && m.is_finite();
        round(
            F32,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_div_s(n, m, r),
            || beyond_max_div_s(n, m),
        )
    };
    (rb, flags | idc)
}

/// FSQRT on S or D. A square root of a finite value never overflows.
pub(super) fn sqrt(fpcr: u32, fpsr: u32, double: bool, nb: u64) -> FpOut {
    use super::fp_nan::fix_nan1;
    let f = if double { F64 } else { F32 };
    let (nb, idc) = flush(fpcr, f, nb);
    let (rb, flags) = if double {
        let n = f64::from_bits(nb);
        let r = n.sqrt();
        let rb = r.to_bits();
        if r.is_nan() {
            return (fix_nan1(fpcr, F64, rb, nb), nan_flags1(F64, nb) | idc);
        }
        round(
            F64,
            fpcr,
            fpsr,
            rb,
            n.is_finite(),
            || err_sqrt_d(n, r),
            || false,
        )
    } else {
        let n = f32::from_bits(nb as u32);
        let r = n.sqrt();
        let rb = u64::from(r.to_bits());
        if r.is_nan() {
            return (fix_nan1(fpcr, F32, rb, nb), nan_flags1(F32, nb) | idc);
        }
        round(
            F32,
            fpcr,
            fpsr,
            rb,
            n.is_finite(),
            || err_sqrt_s(n, r),
            || false,
        )
    };
    (rb, flags | idc)
}

/// `FPMulAdd(addend, n, m)` on S or D, with the opcode's negations already
/// applied to `addend` and `n`.
pub(super) fn muladd(fpcr: u32, fpsr: u32, double: bool, addend: u64, n: u64, m: u64) -> FpOut {
    use super::fp_nan::fix_nan_muladd;
    let f = if double { F64 } else { F32 };
    let (addend, ia) = flush(fpcr, f, addend);
    let (n, m, inm) = flush2(fpcr, f, n, m);
    let idc = ia | inm;
    let (rb, flags) = if double {
        let (a, x, y) = (f64::from_bits(addend), f64::from_bits(n), f64::from_bits(m));
        let r = x.mul_add(y, a);
        let rb = r.to_bits();
        if r.is_nan() {
            let flags = nan_flags_muladd(F64, addend, n, m);
            return (fix_nan_muladd(fpcr, F64, rb, addend, n, m), flags | idc);
        }
        let finite = a.is_finite() && x.is_finite() && y.is_finite();
        round(
            F64,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_muladd_d(x, y, a, r),
            || beyond_max_muladd_d(x, y, a, r < 0.0),
        )
    } else {
        let (a, x, y) = (
            f32::from_bits(addend as u32),
            f32::from_bits(n as u32),
            f32::from_bits(m as u32),
        );
        let r = x.mul_add(y, a);
        let rb = u64::from(r.to_bits());
        if r.is_nan() {
            let flags = nan_flags_muladd(F32, addend, n, m);
            return (fix_nan_muladd(fpcr, F32, rb, addend, n, m), flags | idc);
        }
        let finite = a.is_finite() && x.is_finite() && y.is_finite();
        round(
            F32,
            fpcr,
            fpsr,
            rb,
            finite,
            || err_muladd_s(x, y, a, r),
            || beyond_max_muladd_s(x, y, a),
        )
    };
    // A +0 product (a zero operand, operand signs equal) plus a +0 addend.
    let product_plus_zero = (f.is_zero(n) || f.is_zero(m)) && (n & f.sign()) == (m & f.sign());
    let both_plus_zero = addend == 0 && product_plus_zero;
    (
        exact_zero_sign(fpcr, f, rb, flags, both_plus_zero),
        flags | idc,
    )
}

/// FCVT Sd, Dn of a non-NaN value: rounded to S as FPCR says, with Overflow,
/// Underflow (tiny before rounding) and Inexact. The input is flushed under
/// FPCR.FZ by the caller.
pub(super) fn cvt_d_to_s(fpcr: u32, fpsr: u32, x: f64) -> FpOut {
    let r = x as f32;
    let rb = u64::from(r.to_bits());
    round(
        F32,
        fpcr,
        fpsr,
        rb,
        x.is_finite(),
        || x.partial_cmp(&f64::from(r)).unwrap_or(Ordering::Equal),
        || x.abs() >= P2_128,
    )
}

/// An integer converted to S or D (`double`) as FPCR.RMode says: the result
/// bits and IXC when the integer does not fit the significand.
pub(super) fn int_to_fp(fpcr: u32, src: i128, double: bool) -> FpOut {
    let (f, rb, rn) = if double {
        let v = src as f64;
        (F64, v.to_bits(), v)
    } else {
        let v = src as f32;
        (F32, u64::from(v.to_bits()), f64::from(v))
    };
    if rmode(fpcr) == 0 {
        return (rb, from_int_flags(src, rn));
    }
    // `rn` is an integer of at most 2^128, exact as an i128 unless it is
    // 2^127 or more, which no 64-bit source reaches.
    round(
        f,
        fpcr & !FPCR_FZ,
        0,
        rb,
        true,
        || src.cmp(&(rn as i128)),
        || false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // The exact path must agree with the error-free transformations wherever
    // both apply, and must see residues the fma path would round to zero.
    #[test]
    fn exact_sign_matches_the_fma_residue_in_the_normal_range() {
        let cases = [(1.0f64 / 3.0, 3.0), (1.1, 1.1), (1.5, 2.0), (-7.25, 0.1)];
        for (a, b) in cases {
            let r = a * b;
            let fast = sign_of(a.mul_add(b, -r));
            let slow = exact_sign(&[Term::prod(a, b, false), Term::one(r, true)]);
            assert_eq!(fast, slow, "{a} * {b}");
        }
    }

    #[test]
    fn exact_sign_sees_a_residue_below_the_smallest_subnormal() {
        // 2^-1074 * (1 + 2^-52) rounds to 2^-1074; the error 2^-1126 is far
        // below what an f64 can hold, so fma would report it as zero.
        let a = f64::from_bits(1);
        let b = f64::from_bits(0x3FF0_0000_0000_0001);
        let r = a * b;
        assert_eq!(r.to_bits(), 1);
        assert_eq!(a.mul_add(b, -r), 0.0);
        assert_eq!(err_mul_d(a, b, r), Ordering::Greater);
    }

    #[test]
    fn the_residue_threshold_is_two_to_the_minus_960() {
        assert_eq!(FMA_RESIDUE_SAFE, 2f64.powi(-960));
    }
}
