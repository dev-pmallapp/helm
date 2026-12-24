//! FPCR rounding mode and flush-to-zero for scalar S and D operations
//! (issue #182, the third slice of #39).
//!
//! The arithmetic runs on host `f32`/`f64`, which rounds to nearest even and
//! keeps subnormals: exactly `FPCR` = RN, FZ = 0, the default, which stays on
//! the path #180/#181 built (one test of the FPCR bits, then `round_flags`).
//!
//! Any other mode starts from the same round-to-nearest result `r` and the
//! sign of the exact error (`exact` against `r`, from `fp_exc::err_*`), as
//! decided on the issue: no soft-float dependency. `r` is the representable
//! value nearest the exact one, so the exact value lies between `r` and one of
//! its neighbours, and the error's sign says which. A directed mode then
//! either keeps `r` or steps its magnitude one ulp (a step of one in the bit
//! pattern, which also crosses between subnormals and normals and from the
//! largest finite value to infinity), following `FPRoundBase`:
//!
//! - RP rounds the magnitude up for a positive value, RM for a negative one,
//!   RZ never.
//! - Overflow is decided on the rounded value. When the host overflowed to
//!   infinity, a mode that rounds the magnitude down gives the largest finite
//!   value, and raises Overflow only when the exact magnitude reaches
//!   2^(emax+1) (it can lie between max + half an ulp and that, and then
//!   truncates to max without overflowing).
//! - Tininess is decided before rounding, as for Underflow in #181.
//! - With `FPCR.FZ` = 1 a tiny result is flushed to a zero of the exact
//!   value's sign, raising Underflow and not Inexact, whatever the mode.
//!
//! `FPUnpack` with FZ = 1 reads a subnormal operand as a zero of its sign and
//! raises Input Denormal ([`flush`]).

use super::fp_exc::{round_flags, FpOut, FPSR_IXC, FPSR_OFC, FPSR_UFC};
use super::fp_nan::Fmt;
use core::cmp::Ordering;

/// FPCR.FZ, flush-to-zero.
pub(super) const FPCR_FZ: u32 = 1 << 24;
/// FPCR.RMode, bits 23:22.
const FPCR_RMODE: u32 = 3 << 22;
/// FPSR.IDC, Input Denormal cumulative flag.
pub(super) const FPSR_IDC: u32 = 1 << 7;

/// FPCR.RMode values.
const RN: u32 = 0;
const RP: u32 = 1;
const RM: u32 = 2;
const RZ: u32 = 3;

/// The rounding mode FPCR selects: 0 RN, 1 RP, 2 RM, 3 RZ.
#[inline]
pub(super) fn rmode(fpcr: u32) -> u32 {
    (fpcr & FPCR_RMODE) >> 22
}

/// `FPUnpack`'s treatment of operand `x` under `FPCR.FZ`: a subnormal reads
/// as a zero of the same sign and raises IDC. Returns the operand to use and
/// the flag.
#[inline]
pub(super) fn flush(fpcr: u32, f: Fmt, x: u64) -> (u64, u32) {
    if fpcr & FPCR_FZ != 0 && f.is_subnormal(x) {
        (x & f.sign(), FPSR_IDC)
    } else {
        (x, 0)
    }
}

/// [`flush`] for two operands, with their flags combined.
#[inline]
pub(super) fn flush2(fpcr: u32, f: Fmt, a: u64, b: u64) -> (u64, u64, u32) {
    if fpcr & FPCR_FZ == 0 {
        return (a, b, 0);
    }
    let (a, fa) = flush(fpcr, f, a);
    let (b, fb) = flush(fpcr, f, b);
    (a, b, fa | fb)
}

/// The result and flags of an operation whose round-to-nearest result is `r`
/// (raw bits in format `f`, not a NaN), rounded as FPCR says.
///
/// `err` gives how the exact value compares with `r` (only asked for a finite
/// `r`); `beyond_max` whether the exact magnitude is at least 2^(emax+1) (only
/// asked when `r` overflowed to infinity from finite operands and the mode
/// rounds the magnitude down). With the default FPCR this is #181's
/// `round_flags` and nothing more.
#[inline]
pub(super) fn round(
    f: Fmt,
    fpcr: u32,
    fpsr: u32,
    r: u64,
    operands_finite: bool,
    err: impl FnOnce() -> Ordering,
    beyond_max: impl FnOnce() -> bool,
) -> FpOut {
    if fpcr & (FPCR_RMODE | FPCR_FZ) == 0 {
        return (r, round_flags(f, fpsr, r, operands_finite, err));
    }
    round_mode(f, fpcr, r, operands_finite, err, beyond_max)
}

/// [`round`] for a non-default FPCR: `FPRoundBase` with RMode and FZ.
fn round_mode(
    f: Fmt,
    fpcr: u32,
    r: u64,
    operands_finite: bool,
    err: impl FnOnce() -> Ordering,
    beyond_max: impl FnOnce() -> bool,
) -> FpOut {
    let mode = rmode(fpcr);
    let fz = fpcr & FPCR_FZ != 0;
    let sign = r & f.sign();
    let negative = sign != 0;
    let mag = r & !f.sign();
    // Rounding the magnitude away from zero: RP for a positive value, RM for
    // a negative one. RN rounds to nearest, which `r` already is.
    let away = (mode == RP && !negative) || (mode == RM && negative);

    // An infinite operand makes an exact result (an infinity, or the zero of
    // x / inf): there is nothing to round.
    if !operands_finite {
        return (r, 0);
    }
    if f.is_inf(r) {
        // Overflowed under round to nearest: the exact magnitude is at least
        // max + half an ulp. RN and away from zero give infinity; the other
        // directions give max, overflowing only from 2^(emax+1) up.
        if mode == RN || away {
            return (r, FPSR_OFC | FPSR_IXC);
        }
        let flags = if beyond_max() {
            FPSR_OFC | FPSR_IXC
        } else {
            FPSR_IXC
        };
        return (sign | f.max_finite(), flags);
    }

    let ord = err();
    if ord == Ordering::Equal {
        // Exact. Under FZ a nonzero result below the smallest normal is
        // still flushed, with Underflow (FPRoundBase flushes on the exponent,
        // whatever the error).
        if fz && mag != 0 && mag < f.min_normal() {
            return (sign, FPSR_UFC);
        }
        return (r, 0);
    }
    // Whether the exact magnitude is above |r|.
    let above = (ord == Ordering::Greater) != negative;
    let tiny = mag < f.min_normal() || (mag == f.min_normal() && !above);
    if fz && tiny {
        return (sign, FPSR_UFC);
    }
    let mag = match mode {
        RN => mag,
        _ if away => {
            if above {
                mag + 1
            } else {
                mag
            }
        }
        // RZ, and RP/RM toward zero: truncate the magnitude.
        _ => {
            debug_assert!(mode == RZ || mode == RP || mode == RM);
            if above {
                mag
            } else {
                mag - 1
            }
        }
    };
    let res = sign | mag;
    if f.is_inf(res) {
        return (res, FPSR_OFC | FPSR_IXC);
    }
    (res, if tiny { FPSR_UFC | FPSR_IXC } else { FPSR_IXC })
}

/// `FPAdd`/`FPMulAdd`'s sign for an exact zero result: -0 under RM, +0
/// otherwise, except that two zeros of the same sign keep it. The host gave
/// `res` under RN, so only an exact `+0` under RM that did not come from two
/// `+0` terms changes. `flags` are the result's; an exact zero has none of
/// UFC and IXC.
#[inline]
pub(super) fn exact_zero_sign(
    fpcr: u32,
    f: Fmt,
    res: u64,
    flags: u32,
    both_plus_zero: bool,
) -> u64 {
    if rmode(fpcr) == RM && res == 0 && flags & (FPSR_UFC | FPSR_IXC) == 0 && !both_plus_zero {
        f.sign()
    } else {
        res
    }
}
