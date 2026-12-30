//! Half-precision conversions: scalar `FCVT` to and from H, and the vector
//! `FCVTL`/`FCVTN` pair (issue #398). These are base Armv8.0, not FEAT_FP16.
//!
//! Software only, on integer bits, following the Arm ARM `FPConvert`,
//! `FPUnpackCV`, `FPRoundCV` and `FPConvertNaN`:
//!
//! - An S or D source is flushed under `FPCR.FZ` (raising IDC). A half source
//!   is never flushed: `FPUnpackCV` forces `FZ16` to 0. A half result is never
//!   flushed either.
//! - A narrowing to half rounds once, from the exact source value, as
//!   `FPCR.RMode` says; Underflow is tininess before rounding and inexact.
//! - With `FPCR.AHP` = 1 half is the alternative format: exponent 31 is an
//!   ordinary normal exponent. As a destination it has no infinity or NaN and
//!   signals Invalid Operation where IEEE half would produce one or overflow.

use super::fp_exc::{FPSR_IOC, FPSR_IXC, FPSR_OFC, FPSR_UFC};
use super::fp_nan::{F32, F64, FPCR_DN};
use super::fp_round;
use super::helpers::{fcvt_d_to_s, fcvt_s_to_d};
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use core::cmp::Ordering;

/// FPCR.AHP, alternative half precision.
const FPCR_AHP: u32 = 1 << 26;

/// Half infinity, which is also the exponent mask.
const H_INF: u16 = 0x7C00;
/// The IEEE half default NaN.
const H_DEFAULT_NAN: u16 = 0x7E00;
/// The largest finite IEEE half.
const H_MAX_NORMAL: u16 = 0x7BFF;
/// The largest alternative-format half.
const H_AHP_MAX: u16 = 0x7FFF;

/// `FPConvert` to half of an S (`bits` in the low 32) or D source: the result
/// and the FPSR flags it raises.
pub(super) fn to_half(fpcr: u32, src_is_double: bool, bits: u64) -> (u16, u32) {
    let (fmt, frac_bits) = if src_is_double { (F64, 52) } else { (F32, 23) };
    let (bits, idc) = fp_round::flush(fpcr, fmt, bits);
    let sign = if bits & fmt.sign() != 0 { 0x8000 } else { 0 };
    let ahp = fpcr & FPCR_AHP != 0;

    let (res, flags) = if fmt.is_nan(bits) {
        if ahp {
            (sign, FPSR_IOC)
        } else {
            let ioc = if fmt.is_snan(bits) { FPSR_IOC } else { 0 };
            let res = if fpcr & FPCR_DN != 0 {
                H_DEFAULT_NAN
            } else {
                // The payload below the quiet bit, truncated.
                sign | H_DEFAULT_NAN | ((bits >> (frac_bits - 10)) as u16 & 0x1FF)
            };
            (res, ioc)
        }
    } else if fmt.is_inf(bits) {
        if ahp {
            (sign | H_AHP_MAX, FPSR_IOC)
        } else {
            (sign | H_INF, 0)
        }
    } else if fmt.is_zero(bits) {
        (sign, 0)
    } else if src_is_double {
        round_f64_to_half(fpcr, bits)
    } else {
        // Every S value is exact as a D value, so this stays a single rounding.
        round_f64_to_half(fpcr, f64::from(f32::from_bits(bits as u32)).to_bits())
    };
    (res, flags | idc)
}

/// `FPRoundCV` to half of the finite nonzero double with bits `x`. FCVT
/// observes AHP and ignores FZ16.
fn round_f64_to_half(fpcr: u32, x: u64) -> (u16, u32) {
    let ahp = fpcr & FPCR_AHP != 0;
    round_to_half(fpcr, f64::from_bits(x), Ordering::Equal, ahp, false)
}

/// `FPRound` to half of the exact value `x + e`, rounded as FPCR.RMode says:
/// the result and the FPSR flags it raises.
///
/// `x` is finite and nonzero. `err` is how the exact value compares with `x`:
/// `Equal` when `x` is exact, otherwise the exact value differs from `x` by
/// less than half an f64 ulp of `x` (`Greater`: above, `Less`: below). `ahp`
/// selects the alternative format, `fz16` flushes a tiny result.
pub(super) fn round_to_half(fpcr: u32, x: f64, err: Ordering, ahp: bool, fz16: bool) -> (u16, u32) {
    let negative = x.is_sign_negative();
    let sign = if negative { 0x8000 } else { 0 };
    let bits = x.to_bits();
    let exp_field = ((bits >> 52) & 0x7FF) as i32;
    let frac = bits & ((1 << 52) - 1);

    // Whether the exact magnitude is below or above |x|.
    let exact = err == Ordering::Equal;
    let above = !exact && (err == Ordering::Greater) != negative;
    let below = !exact && !above;

    // |x| = sig * 2^(exp - 52), with bit 52 of sig set.
    let (sig, exp) = if exp_field == 0 {
        let shift = frac.leading_zeros() - 11;
        (frac << shift, -1022 - shift as i32)
    } else {
        (frac | (1 << 52), exp_field - 1023)
    };

    // Tininess is decided before rounding, on the exact value.
    let tiny = exp < -14 || (below && x.abs() == 2f64.powi(-14));
    if fz16 && tiny {
        return (sign, FPSR_UFC);
    }

    // Half keeps 10 fraction bits, fewer below emin = -14. A shift of 63 or
    // more leaves only the sticky bit, so it is capped there.
    let shift = (42 + (-14 - exp).max(0)).min(63) as u32;
    let kept = (sig >> shift) as u32;
    let rem = sig & ((1u64 << shift) - 1);
    let half_way = 1u64 << (shift - 1);
    let inexact = rem != 0 || !exact;

    // `kept` carries the leading one of a normal value, which adds 1 to the
    // exponent field.
    let magnitude = (((exp.max(-14) + 14) as u32) << 10) + kept;
    // The exact magnitude truncated to half, and how what was cut off compares
    // with half an ulp. Just below a representable |x| it is one step down
    // (across binades and into subnormals) with almost a whole ulp cut off.
    let (truncated, cut) = if rem == 0 && below {
        (magnitude - 1, Ordering::Greater)
    } else {
        // On a tie in |x| the error decides.
        let tie = if above {
            Ordering::Greater
        } else if below {
            Ordering::Less
        } else {
            Ordering::Equal
        };
        (magnitude, rem.cmp(&half_way).then(tie))
    };

    let rmode = fp_round::rmode(fpcr);
    let round_up = match rmode {
        0 => cut == Ordering::Greater || (cut == Ordering::Equal && truncated & 1 != 0),
        1 => inexact && !negative,
        2 => inexact && negative,
        _ => false,
    };
    // A carry out of rounding moves on to the next exponent.
    let magnitude = truncated + u32::from(round_up);

    if ahp {
        if magnitude > u32::from(H_AHP_MAX) {
            return (sign | H_AHP_MAX, FPSR_IOC);
        }
    } else if magnitude >= u32::from(H_INF) {
        let to_infinity = match rmode {
            0 => true,
            1 => !negative,
            2 => negative,
            _ => false,
        };
        let res = if to_infinity { H_INF } else { H_MAX_NORMAL };
        return (sign | res, FPSR_OFC | FPSR_IXC);
    }

    let flags = match (inexact, tiny) {
        (false, _) => 0,
        (true, false) => FPSR_IXC,
        (true, true) => FPSR_IXC | FPSR_UFC,
    };
    (sign | magnitude as u16, flags)
}

/// `FPConvert` from half to D (`to_double`) or S: the result bits and the FPSR
/// flags. Every non-NaN conversion is exact.
pub(super) fn from_half(fpcr: u32, h: u16, to_double: bool) -> (u64, u32) {
    let negative = h & 0x8000 != 0;
    let exp = (h >> 10) & 0x1F;
    let frac = h & 0x3FF;
    let fmt = if to_double { F64 } else { F32 };
    let sign = if negative { fmt.sign() } else { 0 };

    if exp == 0x1F && frac != 0 && fpcr & FPCR_AHP == 0 {
        let ioc = if frac & 0x200 == 0 { FPSR_IOC } else { 0 };
        let res = if fpcr & FPCR_DN != 0 {
            fmt.default_nan()
        } else {
            // The payload below the quiet bit, shifted up.
            let shift = if to_double { 52 - 10 } else { 23 - 10 };
            sign | fmt.default_nan() | (u64::from(frac & 0x1FF) << shift)
        };
        return (res, ioc);
    }

    let value = if exp == 0x1F && fpcr & FPCR_AHP == 0 {
        f64::INFINITY
    } else if exp == 0 {
        f64::from(frac) * 2f64.powi(-24)
    } else {
        f64::from(frac | 0x400) * 2f64.powi(i32::from(exp) - 25)
    };
    let magnitude = if to_double {
        value.to_bits()
    } else {
        u64::from((value as f32).to_bits())
    };
    (sign | magnitude, 0)
}

/// `FCVTN{2}` and `FCVTL{2}`: `sz` (bit 22) picks H<->S (0) or S<->D (1)
/// lanes, Q (bit 30) the half of the narrow register.
pub(super) fn exec_fcvt_vec(insn: &Instruction, a: &mut Aarch64ArchState) {
    let sd = (insn.raw >> 22) & 1 != 0;
    let upper = (insn.raw >> 30) & 1 != 0;
    let (fpcr, fpsr) = (a.fpcr, a.fpsr);
    // Both registers are read before the write: Vd may be Vn.
    let vn = a.v[insn.rn as usize];
    let vd = a.v[insn.rd as usize];
    let mut flags = 0;
    let mut out = 0u128;

    if insn.opcode == Opcode::SimdFcvtn {
        if sd {
            for lane in 0..2 {
                let (r, f) = fcvt_d_to_s(fpcr, fpsr, (vn >> (64 * lane)) as u64);
                out |= u128::from(r) << (32 * lane);
                flags |= f;
            }
        } else {
            for lane in 0..4 {
                let src = u64::from((vn >> (32 * lane)) as u32);
                let (r, f) = to_half(fpcr, false, src);
                out |= u128::from(r) << (16 * lane);
                flags |= f;
            }
        }
        if upper {
            out = u128::from(vd as u64) | (out << 64);
        }
    } else {
        let src = (vn >> if upper { 64 } else { 0 }) as u64;
        if sd {
            for lane in 0..2 {
                let (r, f) = fcvt_s_to_d(fpcr, (src >> (32 * lane)) as u32);
                out |= u128::from(r) << (64 * lane);
                flags |= f;
            }
        } else {
            for lane in 0..4 {
                let (r, f) = from_half(fpcr, (src >> (16 * lane)) as u16, false);
                out |= u128::from(r) << (32 * lane);
                flags |= f;
            }
        }
    }

    a.v[insn.rd as usize] = out;
    a.fpsr |= flags;
}
