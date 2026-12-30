//! Arm floating-point NaN rules for scalar S and D operations (issue #180).
//!
//! FP arithmetic runs on host `f32`/`f64`. For every result that is not a NaN
//! that is exact: IEEE round-to-nearest gives the same number as Arm. A NaN
//! result is not: Rust leaves NaN payloads unspecified and x86 has its own
//! default NaN (sign set) and its own choice of operand. So the executors keep
//! the host result unless it is a NaN, and only then rebuild it here from the
//! Arm pseudocode: `FPProcessNaNs`/`FPProcessNaNs3` (a signalling NaN first,
//! then operand order; the NaN is quieted; `FPCR.DN` gives the default NaN) and
//! `FPDefaultNaN` for an invalid operation with no NaN operand. The common path
//! costs one NaN test on the result.
//!
//! Values are raw bits in a `u64` (an S value in the low 32 bits). FPSR
//! exception flags are issue #181; rounding modes and FZ are issue #182.

/// FPCR.DN, default NaN mode.
pub(super) const FPCR_DN: u32 = 1 << 25;

/// An IEEE binary format: H (`F16`), S (`F32`) or D (`F64`).
#[derive(Clone, Copy)]
pub(super) struct Fmt {
    bits: u32,
    frac: u32,
}

pub(super) const F16: Fmt = Fmt { bits: 16, frac: 10 };
pub(super) const F32: Fmt = Fmt { bits: 32, frac: 23 };
pub(super) const F64: Fmt = Fmt { bits: 64, frac: 52 };

impl Fmt {
    /// The sign bit.
    #[inline]
    pub(super) fn sign(self) -> u64 {
        1 << (self.bits - 1)
    }

    #[inline]
    fn exp_mask(self) -> u64 {
        ((1u64 << (self.bits - 1 - self.frac)) - 1) << self.frac
    }

    #[inline]
    fn frac_mask(self) -> u64 {
        (1 << self.frac) - 1
    }

    #[inline]
    fn quiet_bit(self) -> u64 {
        1 << (self.frac - 1)
    }

    #[inline]
    pub(super) fn is_nan(self, x: u64) -> bool {
        x & self.exp_mask() == self.exp_mask() && x & self.frac_mask() != 0
    }

    #[inline]
    pub(super) fn is_snan(self, x: u64) -> bool {
        self.is_nan(x) && x & self.quiet_bit() == 0
    }

    #[inline]
    fn is_qnan(self, x: u64) -> bool {
        self.is_nan(x) && x & self.quiet_bit() != 0
    }

    #[inline]
    pub(super) fn is_inf(self, x: u64) -> bool {
        x & !self.sign() == self.exp_mask()
    }

    #[inline]
    pub(super) fn is_zero(self, x: u64) -> bool {
        x & !self.sign() == 0
    }

    /// The smallest normal magnitude, `2^emin`.
    #[inline]
    pub(super) fn min_normal(self) -> u64 {
        1 << self.frac
    }

    /// The largest finite magnitude.
    #[inline]
    pub(super) fn max_finite(self) -> u64 {
        self.exp_mask() - 1
    }

    /// A nonzero value with a zero exponent field.
    #[inline]
    pub(super) fn is_subnormal(self, x: u64) -> bool {
        x & self.exp_mask() == 0 && x & self.frac_mask() != 0
    }

    /// `FPDefaultNaN`: sign 0, quiet bit set, zero payload.
    #[inline]
    pub(super) fn default_nan(self) -> u64 {
        self.exp_mask() | self.quiet_bit()
    }

    /// `FPNeg`: flips the sign bit, of a NaN too.
    #[inline]
    pub(super) fn neg(self, x: u64) -> u64 {
        x ^ self.sign()
    }

    /// `FPAbs`: clears the sign bit, of a NaN too.
    #[inline]
    pub(super) fn abs(self, x: u64) -> u64 {
        x & !self.sign()
    }

    /// The value as an `f64`; exact for every non-NaN H, S and D value, and a
    /// NaN for a NaN.
    #[inline]
    pub(super) fn value(self, x: u64) -> f64 {
        match self.bits {
            64 => f64::from_bits(x),
            32 => f64::from(f32::from_bits(x as u32)),
            // IEEE half: FPCR 0 leaves AHP off.
            _ => f64::from_bits(super::fp_half::from_half(0, x as u16, true).0),
        }
    }
}

/// `FPProcessNaN`: the NaN quieted, or the default NaN when FPCR.DN = 1.
#[inline]
pub(super) fn process_nan(fpcr: u32, f: Fmt, x: u64) -> u64 {
    if fpcr & FPCR_DN != 0 {
        f.default_nan()
    } else {
        x | f.quiet_bit()
    }
}

/// `FPProcessNaNs`: `None` when neither operand is a NaN.
#[inline]
fn process_nans2(fpcr: u32, f: Fmt, a: u64, b: u64) -> Option<u64> {
    if f.is_snan(a) {
        Some(process_nan(fpcr, f, a))
    } else if f.is_snan(b) {
        Some(process_nan(fpcr, f, b))
    } else if f.is_qnan(a) {
        Some(process_nan(fpcr, f, a))
    } else if f.is_qnan(b) {
        Some(process_nan(fpcr, f, b))
    } else {
        None
    }
}

/// `FPProcessNaNs3`: `None` when no operand is a NaN.
#[inline]
fn process_nans3(fpcr: u32, f: Fmt, a: u64, b: u64, c: u64) -> Option<u64> {
    for x in [a, b, c] {
        if f.is_snan(x) {
            return Some(process_nan(fpcr, f, x));
        }
    }
    for x in [a, b, c] {
        if f.is_qnan(x) {
            return Some(process_nan(fpcr, f, x));
        }
    }
    None
}

/// The Arm result of a one-operand operation whose host result is `host`.
#[inline]
pub(super) fn fix_nan1(fpcr: u32, f: Fmt, host: u64, a: u64) -> u64 {
    if !f.is_nan(host) {
        return host;
    }
    if f.is_nan(a) {
        process_nan(fpcr, f, a)
    } else {
        f.default_nan()
    }
}

/// The Arm result of a two-operand operation whose host result is `host`.
#[inline]
pub(super) fn fix_nan2(fpcr: u32, f: Fmt, host: u64, a: u64, b: u64) -> u64 {
    if !f.is_nan(host) {
        return host;
    }
    process_nans2(fpcr, f, a, b).unwrap_or(f.default_nan())
}

/// The Arm result of `FPMulAdd(addend, n, m)` whose host result is `host`.
/// `addend` and `n` are the operands after any negation the opcode applies.
#[inline]
pub(super) fn fix_nan_muladd(fpcr: u32, f: Fmt, host: u64, addend: u64, n: u64, m: u64) -> u64 {
    if !f.is_nan(host) {
        return host;
    }
    // A quiet-NaN addend does not hide the invalid 0 * inf.
    let inf_times_zero = (f.is_inf(n) && f.is_zero(m)) || (f.is_zero(n) && f.is_inf(m));
    if f.is_qnan(addend) && inf_times_zero {
        return f.default_nan();
    }
    process_nans3(fpcr, f, addend, n, m).unwrap_or(f.default_nan())
}

/// `FPMax` (`max`) or `FPMin`: NaNs propagate, and of `+0` and `-0` the max
/// is `+0` and the min is `-0`.
#[inline]
pub(super) fn fp_max(fpcr: u32, f: Fmt, a: u64, b: u64, max: bool) -> u64 {
    if let Some(nan) = process_nans2(fpcr, f, a, b) {
        return nan;
    }
    let (x, y) = (f.value(a), f.value(b));
    if x == y {
        // Equal values differ in bits only when both are zeros, which are
        // the sign bit alone: AND keeps -0 only if both are -0.
        return if max { a & b } else { a | b };
    }
    if (x > y) == max {
        a
    } else {
        b
    }
}

/// `FPMaxNum` (`max`) or `FPMinNum`: a quiet NaN facing a non-NaN loses to it.
#[inline]
pub(super) fn fp_max_num(fpcr: u32, f: Fmt, mut a: u64, mut b: u64, max: bool) -> u64 {
    // -inf for max, +inf for min, so the other operand wins.
    let loser = f.exp_mask() | if max { f.sign() } else { 0 };
    if f.is_qnan(a) && !f.is_qnan(b) {
        a = loser;
    } else if !f.is_qnan(a) && f.is_qnan(b) {
        b = loser;
    }
    fp_max(fpcr, f, a, b, max)
}

/// `FCVT Sd, Dn` of a NaN (`FPConvertNaN`): sign, quiet, top payload bits.
#[inline]
pub(super) fn convert_nan_d_to_s(fpcr: u32, x: u64) -> u32 {
    if fpcr & FPCR_DN != 0 {
        return F32.default_nan() as u32;
    }
    let sign = ((x >> 63) as u32) << 31;
    sign | 0x7FC0_0000 | ((x >> 29) as u32 & 0x3F_FFFF)
}

/// `FCVT Dd, Sn` of a NaN (`FPConvertNaN`): sign, quiet, payload shifted up.
#[inline]
pub(super) fn convert_nan_s_to_d(fpcr: u32, x: u32) -> u64 {
    if fpcr & FPCR_DN != 0 {
        return F64.default_nan();
    }
    let sign = u64::from(x >> 31) << 63;
    sign | 0x7FF8_0000_0000_0000 | (u64::from(x & 0x3F_FFFF) << 29)
}
