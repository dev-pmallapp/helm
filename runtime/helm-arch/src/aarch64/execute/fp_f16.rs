//! FEAT_FP16 scalar half precision (issue #399): pure arithmetic functions on
//! raw bits (an H value in the low 16 bits of a `u64`), then their executors.
//!
//! Software rounding only. Each operation gets the exact result as an `f64`
//! plus the sign of what that `f64` lost, and rounds once to half with
//! [`round_to_half`]. This is exact because:
//!
//! - every half value is an `f64`, and so is the sum or product of two (at most
//!   40 significant bits, or 22);
//! - a quotient or square root is not, but the `fma` residue gives the exact
//!   sign of its error;
//! - a fused multiply-add has an exact product, and TwoSum gives the exact
//!   error of adding the third operand;
//! - an integer source differs from its nearest `f64` by an integer.
//!
//! The half grid is far coarser than the `f64` one, so that sign is all the
//! rounding needs.
//!
//! `FPCR.AHP` is ignored throughout (data processing clears it), and `FPCR.FZ`
//! never flushes half: `FPCR.FZ16` does.

use super::fp_exc::{
    compare_flags, nan_flags1, nan_flags2, nan_flags_muladd, snan_flags2, FpOut, FPSR_DZC,
    FPSR_IOC, FPSR_IXC,
};
use super::fp_half::round_to_half;
use super::fp_nan::{fix_nan1, fix_nan2, fix_nan_muladd, fp_max, fp_max_num, process_nan, F16};
use super::fp_round::exact_zero_sign;
use super::helpers::round_f64;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use core::cmp::Ordering;

/// FPCR.FZ16, flush-to-zero for half precision.
pub(super) const FPCR_FZ16: u32 = 1 << 19;

/// `FPUnpack` for N = 16: under FZ16 a subnormal reads as a zero of its sign.
/// Unlike S and D it raises no flag.
#[inline]
fn flush16(fpcr: u32, x: u64) -> u64 {
    if fpcr & FPCR_FZ16 != 0 && F16.is_subnormal(x) {
        x & F16.sign()
    } else {
        x
    }
}

/// `FPRound` to IEEE half of `x + e` (see [`round_to_half`]).
fn round_h(fpcr: u32, x: f64, err: Ordering) -> FpOut {
    let (bits, flags) = round_to_half(fpcr, x, err, false, fpcr & FPCR_FZ16 != 0);
    (u64::from(bits), flags)
}

/// The half zero or infinity (`magnitude` 0 or infinity) with a sign.
#[inline]
fn signed(negative: bool, magnitude: u64) -> u64 {
    if negative {
        magnitude | F16.sign()
    } else {
        magnitude
    }
}

/// Half infinity.
const H_INF: u64 = 0x7C00;

/// The result of an exact `f64` value that is zero, infinite or finite.
fn round_exact(fpcr: u32, r: f64) -> FpOut {
    if r.is_infinite() {
        (signed(r < 0.0, H_INF), 0)
    } else if r == 0.0 {
        (signed(r.is_sign_negative(), 0), 0)
    } else {
        round_h(fpcr, r, Ordering::Equal)
    }
}

/// FADD/FSUB.
pub(super) fn addsub(fpcr: u32, n: u64, m: u64, sub: bool) -> FpOut {
    let (n, m) = (flush16(fpcr, n), flush16(fpcr, m));
    // The second operand as added: FSUB adds its negation.
    let added = if sub { F16.neg(m) } else { m };
    let r = F16.value(n) + F16.value(added);
    if r.is_nan() {
        return (
            fix_nan2(fpcr, F16, F16.default_nan(), n, m),
            nan_flags2(F16, n, m),
        );
    }
    let (res, flags) = round_exact(fpcr, r);
    if r == 0.0 {
        let both_plus_zero = n == 0 && added == 0;
        return (
            exact_zero_sign(fpcr, F16, res, flags, both_plus_zero),
            flags,
        );
    }
    (res, flags)
}

/// FMUL (FNMUL negates the result).
pub(super) fn mul(fpcr: u32, n: u64, m: u64) -> FpOut {
    let (n, m) = (flush16(fpcr, n), flush16(fpcr, m));
    let r = F16.value(n) * F16.value(m);
    if r.is_nan() {
        return (
            fix_nan2(fpcr, F16, F16.default_nan(), n, m),
            nan_flags2(F16, n, m),
        );
    }
    round_exact(fpcr, r)
}

/// FDIV: DZC for a finite nonzero dividend over zero.
pub(super) fn div(fpcr: u32, n: u64, m: u64) -> FpOut {
    let (n, m) = (flush16(fpcr, n), flush16(fpcr, m));
    let (x, y) = (F16.value(n), F16.value(m));
    let q = x / y;
    if q.is_nan() {
        return (
            fix_nan2(fpcr, F16, F16.default_nan(), n, m),
            nan_flags2(F16, n, m),
        );
    }
    let negative = q.is_sign_negative();
    if y == 0.0 {
        let flags = if x.is_finite() { FPSR_DZC } else { 0 };
        return (signed(negative, H_INF), flags);
    }
    if x.is_infinite() {
        return (signed(negative, H_INF), 0);
    }
    if y.is_infinite() || x == 0.0 {
        return (signed(negative, 0), 0);
    }
    // x - q * y, exact; the error of q has this sign over that of y.
    let residue = (-q).mul_add(y, x);
    let err = order_of(residue);
    round_h(fpcr, q, if y < 0.0 { err.reverse() } else { err })
}

/// How `x` compares with zero.
#[inline]
fn order_of(x: f64) -> Ordering {
    x.partial_cmp(&0.0).unwrap_or(Ordering::Equal)
}

/// FSQRT.
pub(super) fn sqrt(fpcr: u32, x: u64) -> FpOut {
    let x = flush16(fpcr, x);
    let v = F16.value(x);
    if v.is_nan() || v < 0.0 {
        return (
            fix_nan1(fpcr, F16, F16.default_nan(), x),
            nan_flags1(F16, x),
        );
    }
    if v == 0.0 || v.is_infinite() {
        return (x, 0);
    }
    let r = v.sqrt();
    // v - r^2, exact; it has the sign of sqrt(v) - r.
    let residue = (-r).mul_add(r, v);
    round_h(fpcr, r, order_of(residue))
}

/// `FPMulAdd(addend, n, m)`, with the opcode's negations already applied to
/// `addend` and `n`.
pub(super) fn muladd(fpcr: u32, addend: u64, n: u64, m: u64) -> FpOut {
    let (addend, n, m) = (flush16(fpcr, addend), flush16(fpcr, n), flush16(fpcr, m));
    let (a, x, y) = (F16.value(addend), F16.value(n), F16.value(m));
    let p = x * y;
    let s = p + a;
    // A NaN operand, 0 * inf or inf - inf.
    if s.is_nan() {
        return (
            fix_nan_muladd(fpcr, F16, F16.default_nan(), addend, n, m),
            nan_flags_muladd(F16, addend, n, m),
        );
    }
    if s.is_infinite() {
        return (signed(s < 0.0, H_INF), 0);
    }
    // TwoSum: p is exact and s + e == p + a exactly.
    let bb = s - p;
    let e = (p - (s - bb)) + (a - bb);
    if s == 0.0 && e == 0.0 {
        // A +0 product (a zero operand, operand signs equal) plus a +0 addend.
        let product_plus_zero =
            (F16.is_zero(n) || F16.is_zero(m)) && (n & F16.sign()) == (m & F16.sign());
        let both_plus_zero = addend == 0 && product_plus_zero;
        let res = signed(s.is_sign_negative(), 0);
        return (exact_zero_sign(fpcr, F16, res, 0, both_plus_zero), 0);
    }
    round_h(fpcr, s, order_of(e))
}

/// FMAX/FMIN (`num` false) and FMAXNM/FMINNM (`num` true).
pub(super) fn max(fpcr: u32, n: u64, m: u64, max: bool, num: bool) -> FpOut {
    let (n, m) = (flush16(fpcr, n), flush16(fpcr, m));
    let res = if num {
        fp_max_num(fpcr, F16, n, m, max)
    } else {
        fp_max(fpcr, F16, n, m, max)
    };
    (res, snan_flags2(F16, n, m))
}

/// `FPCompare`: (N, Z, C, V) and the flags.
pub(super) fn compare(
    fpcr: u32,
    n: u64,
    m: u64,
    signal_nans: bool,
) -> ((bool, bool, bool, bool), u32) {
    let (n, m) = (flush16(fpcr, n), flush16(fpcr, m));
    let (x, y) = (F16.value(n), F16.value(m));
    let (lt, eq, unordered) = (x < y, x == y, x.is_nan() || y.is_nan());
    (
        (lt, eq, !lt || unordered, unordered),
        compare_flags(F16, n, m, signal_nans),
    )
}

/// `FPRoundInt`. `mode` is as for [`round_f64`]; `exact` (FRINTX) raises
/// Inexact when the value changes.
pub(super) fn frint(fpcr: u32, x: u64, mode: u32, exact: bool) -> FpOut {
    let x = flush16(fpcr, x);
    if F16.is_nan(x) {
        return (process_nan(fpcr, F16, x), nan_flags1(F16, x));
    }
    let v = F16.value(x);
    if v.is_infinite() || v == 0.0 {
        return (x, 0);
    }
    let r = round_f64(v, mode);
    let flags = if exact && r != v { FPSR_IXC } else { 0 };
    // The integer is exact as a half, so this only encodes it (a zero keeps
    // the sign of the operand).
    (round_exact(fpcr & !FPCR_FZ16, r).0, flags)
}

/// `FixedToFP`: the integer `src` (magnitude below 2^64) with `fbits` (0 to
/// 64) fraction bits.
pub(super) fn from_int(fpcr: u32, src: i128, fbits: u32) -> FpOut {
    if src == 0 {
        return (0, 0);
    }
    let hi = src as f64;
    // `hi` is an integer of at most 2^64, so the cast back is exact.
    let err = src.cmp(&(hi as i128));
    // Scaling by a power of two is exact and keeps the sign of the error.
    round_h(fpcr, hi * 2f64.powi(-(fbits as i32)), err)
}

/// `FPToFixed` to a `width`-bit (16, 32 or 64) integer with `fbits` fraction
/// bits, rounding as `mode` (see [`round_f64`]). The result is zero-extended.
pub(super) fn to_int(
    fpcr: u32,
    x: u64,
    mode: u32,
    fbits: u32,
    signed: bool,
    width: u32,
) -> (u64, u32) {
    let x = flush16(fpcr, x);
    if F16.is_nan(x) {
        return (0, FPSR_IOC);
    }
    let v = F16.value(x) * 2f64.powi(fbits as i32);
    let r = round_f64(v, mode);
    let (lo, hi): (i128, i128) = if signed {
        (-(1 << (width - 1)), 1 << (width - 1))
    } else {
        (0, 1 << width)
    };
    // The bounds are powers of two, exact as f64.
    let (int, flags) = if r < lo as f64 {
        (lo, FPSR_IOC)
    } else if r >= hi as f64 {
        (hi - 1, FPSR_IOC)
    } else {
        (r as i128, if r != v { FPSR_IXC } else { 0 })
    };
    (int as u64 & (u64::MAX >> (64 - width)), flags)
}

/// `VFPExpandImm` for N = 16: sign = `imm8<7>`, exponent = NOT(b):b:b:c:d,
/// fraction = `imm8<3:0>`:000000.
pub(super) fn expand_imm(imm8: u32) -> u64 {
    let sign = (imm8 >> 7) & 1;
    let b = (imm8 >> 6) & 1;
    let cd = (imm8 >> 4) & 3;
    let exp = ((b ^ 1) << 4) | ((b * 3) << 2) | cd;
    u64::from((sign << 15) | (exp << 10) | ((imm8 & 0xF) << 6))
}

// ── Executors ───────────────────────────────────────────────────────────────

/// The H element of `Vreg`, as raw bits.
#[inline]
fn operand(a: &Aarch64ArchState, reg: u32) -> u64 {
    u64::from(a.v[reg as usize] as u16)
}

/// Write an H result (bits 127:16 become zero) and accumulate its flags.
#[inline]
fn write_h(a: &mut Aarch64ArchState, rd: u32, (res, flags): FpOut) {
    a.v[rd as usize] = u128::from(res & 0xFFFF);
    a.fpsr |= flags;
}

/// FADD/FSUB/FMUL/FDIV/FNMUL/FMAX/FMIN/FMAXNM/FMINNM.
pub(super) fn exec_binary(a: &mut Aarch64ArchState, i: &Instruction) {
    let (fpcr, n, m) = (a.fpcr, operand(a, i.rn), operand(a, i.rm));
    let out = match i.opcode {
        Opcode::Fadd => addsub(fpcr, n, m, false),
        Opcode::Fsub => addsub(fpcr, n, m, true),
        Opcode::Fmul => mul(fpcr, n, m),
        Opcode::Fdiv => div(fpcr, n, m),
        // FPNeg of the product, of a NaN too; the flags are the product's.
        Opcode::Fnmul => {
            let (res, flags) = mul(fpcr, n, m);
            (F16.neg(res), flags)
        }
        Opcode::Fmax => max(fpcr, n, m, true, false),
        Opcode::Fmin => max(fpcr, n, m, false, false),
        Opcode::Fmaxnm => max(fpcr, n, m, true, true),
        _ => max(fpcr, n, m, false, true),
    };
    write_h(a, i.rd, out);
}

/// FABS/FNEG/FSQRT. FABS and FNEG only touch the sign bit and raise nothing.
pub(super) fn exec_unary(a: &mut Aarch64ArchState, i: &Instruction) {
    let n = operand(a, i.rn);
    let out = match i.opcode {
        Opcode::Fabs => (F16.abs(n), 0),
        Opcode::Fneg => (F16.neg(n), 0),
        _ => sqrt(a.fpcr, n),
    };
    write_h(a, i.rd, out);
}

/// FRINTN/P/M/Z/A/X/I. `insn.imm` is as for the S and D forms: I and X use
/// FPCR.RMode, and only X (6) raises Inexact.
pub(super) fn exec_frint(a: &mut Aarch64ArchState, i: &Instruction) {
    let mode = match i.imm {
        0..=4 => i.imm as u32,
        _ => (a.fpcr >> 22) & 3,
    };
    let out = frint(a.fpcr, operand(a, i.rn), mode, i.imm == 6);
    write_h(a, i.rd, out);
}

/// FMADD/FMSUB/FNMADD/FNMSUB.
pub(super) fn exec_fused(a: &mut Aarch64ArchState, i: &Instruction) {
    let (n, m, r) = (operand(a, i.rn), operand(a, i.rm), operand(a, i.ra));
    let (addend, n) = match i.opcode {
        Opcode::Fmadd => (r, n),
        Opcode::Fmsub => (r, F16.neg(n)),
        Opcode::Fnmadd => (F16.neg(r), F16.neg(n)),
        _ => (F16.neg(r), n),
    };
    let out = muladd(a.fpcr, addend, n, m);
    write_h(a, i.rd, out);
}

/// `FPCompare` of `Hn` with `m`, into NZCV.
fn compare_into_nzcv(a: &mut Aarch64ArchState, i: &Instruction, m: u64, signal_nans: bool) {
    let ((n, z, c, v), flags) = compare(a.fpcr, operand(a, i.rn), m, signal_nans);
    a.set_nzcv(n, z, c, v);
    a.fpsr |= flags;
}

/// FCMP/FCMPE. The `#0.0` form (`imm` 1) compares with +0.0, not Vm.
pub(super) fn exec_cmp(a: &mut Aarch64ArchState, i: &Instruction) {
    let m = if i.imm == 1 { 0 } else { operand(a, i.rm) };
    compare_into_nzcv(a, i, m, i.opcode == Opcode::Fcmpe);
}

/// FCCMP/FCCMPE: compare when the condition holds, else load the immediate
/// flags and raise nothing.
pub(super) fn exec_ccmp(a: &mut Aarch64ArchState, i: &Instruction) {
    if a.eval_cond(i.cond) {
        let m = operand(a, i.rm);
        compare_into_nzcv(a, i, m, i.opcode == Opcode::Fccmpe);
    } else {
        let nz = i.nzcv_imm;
        a.set_nzcv(nz & 8 != 0, nz & 4 != 0, nz & 2 != 0, nz & 1 != 0);
    }
}

/// FMOV Hd, #imm.
pub(super) fn exec_mov_imm(a: &mut Aarch64ArchState, i: &Instruction) {
    write_h(a, i.rd, (expand_imm(i.imm as u32), 0));
}

/// FMOV between a W or X register and Hn: sixteen bits, zero-extended. Opcode
/// bits 18:16 are 110 to the GPR and 111 from it.
pub(super) fn exec_mov_gpr(a: &mut Aarch64ArchState, i: &Instruction) {
    if (i.raw >> 16) & 7 == 0b110 {
        let v = operand(a, i.rn);
        a.write_x(i.rd, v);
    } else {
        a.v[i.rd as usize] = u128::from(a.read_x(i.rn) as u16);
    }
}

/// SCVTF/UCVTF Hd, Wn/Xn, and the fixed-point forms with `insn.imm` fraction
/// bits.
pub(super) fn exec_int_to_h(a: &mut Aarch64ArchState, i: &Instruction) {
    let signed = matches!(i.opcode, Opcode::ScvtfGpr | Opcode::ScvtfFixed);
    let fixed = matches!(i.opcode, Opcode::ScvtfFixed | Opcode::UcvtfFixed);
    let raw = a.read_x(i.rn);
    let src = match (signed, i.sf) {
        (true, true) => i128::from(raw as i64),
        (true, false) => i128::from(raw as u32 as i32),
        (false, true) => i128::from(raw),
        (false, false) => i128::from(raw as u32),
    };
    let fbits = if fixed { i.imm as u32 } else { 0 };
    let out = from_int(a.fpcr, src, fbits);
    write_h(a, i.rd, out);
}

/// FCVT{N,P,M,Z,A}{S,U} Wd/Xd, Hn, and the fixed-point FCVTZS/FCVTZU with
/// `insn.imm` fraction bits.
pub(super) fn exec_h_to_int(a: &mut Aarch64ArchState, i: &Instruction) {
    use Opcode::*;
    let signed = matches!(
        i.opcode,
        FcvtnsGpr | FcvtpsGpr | FcvtmsGpr | FcvtzsGpr | FcvtasGpr | FcvtzsFixed
    );
    let mode = match i.opcode {
        FcvtnsGpr | FcvtnuGpr => 0,
        FcvtpsGpr | FcvtpuGpr => 1,
        FcvtmsGpr | FcvtmuGpr => 2,
        FcvtasGpr | FcvtauGpr => 4,
        _ => 3,
    };
    let fbits = if matches!(i.opcode, FcvtzsFixed | FcvtzuFixed) {
        i.imm as u32
    } else {
        0
    };
    let width = if i.sf { 64 } else { 32 };
    let (val, flags) = to_int(a.fpcr, operand(a, i.rn), mode, fbits, signed, width);
    a.write_x(i.rd, val);
    a.fpsr |= flags;
}

/// Scalar AdvSIMD SCVTF/UCVTF/FCVTZS/FCVTZU Hd, Hn: the integer is 16 bits.
pub(super) fn exec_scalar_convert(a: &mut Aarch64ArchState, i: &Instruction) {
    let n = operand(a, i.rn);
    let out = match i.opcode {
        Opcode::ScalarScvtf => from_int(a.fpcr, i128::from(n as u16 as i16), 0),
        Opcode::ScalarUcvtf => from_int(a.fpcr, i128::from(n as u16), 0),
        _ => {
            let signed = i.opcode == Opcode::ScalarFcvtzs;
            to_int(a.fpcr, n, 3, 0, signed, 16)
        }
    };
    write_h(a, i.rd, out);
}

/// FABD Hd: `FPAbs(FPSub(n, m))`, of a NaN too, with the subtraction's flags.
pub(super) fn exec_fabd(a: &mut Aarch64ArchState, i: &Instruction) {
    let (res, flags) = addsub(a.fpcr, operand(a, i.rn), operand(a, i.rm), true);
    write_h(a, i.rd, (F16.abs(res), flags));
}

#[cfg(test)]
mod tests {
    use super::super::fp_exc::{FPSR_OFC, FPSR_UFC};
    use super::*;
    use Ordering::{Equal, Greater, Less};

    const RN: u32 = 0;
    const RP: u32 = 1 << 22;
    const RM: u32 = 2 << 22;
    const RZ: u32 = 3 << 22;

    fn round(fpcr: u32, x: f64, err: Ordering) -> (u16, u32) {
        round_to_half(fpcr, x, err, false, fpcr & FPCR_FZ16 != 0)
    }

    // #399: x is representable but the exact value lies just below it, so a
    // truncating mode must step down into the lower binade.
    #[test]
    fn a_value_just_below_a_representable_one_truncates_downwards() {
        assert_eq!(round(RZ, 1.0, Less), (0x3BFF, FPSR_IXC));
        assert_eq!(round(RN, 1.0, Less), (0x3C00, FPSR_IXC));
        assert_eq!(round(RZ, -1.0, Greater), (0xBBFF, FPSR_IXC));
    }

    // #399: the f64 can sit exactly on a half-way point while the exact value
    // does not; ties-to-even there would round twice.
    #[test]
    fn a_tie_in_the_f64_is_broken_by_its_error() {
        let x = 1.0 + 2f64.powi(-11);
        assert_eq!(round(RN, x, Greater), (0x3C01, FPSR_IXC));
        assert_eq!(round(RN, x, Less), (0x3C00, FPSR_IXC));
        assert_eq!(round(RN, x, Equal), (0x3C00, FPSR_IXC));
    }

    // #399: tininess is before rounding, so the error decides Underflow (and
    // the FZ16 flush) for a value that rounds to the smallest normal.
    #[test]
    fn tininess_at_the_smallest_normal_follows_the_error() {
        let x = 2f64.powi(-14);
        assert_eq!(round(RN, x, Less), (0x0400, FPSR_UFC | FPSR_IXC));
        assert_eq!(round(FPCR_FZ16, x, Less), (0, FPSR_UFC));
        assert_eq!(round(RN, x, Greater), (0x0400, FPSR_IXC));
    }

    // #399: the quotient is inexact in f64 too; the residue and the sign of the
    // divisor give the directed modes their direction.
    #[test]
    fn div_one_third_rounds_per_rmode() {
        let third = |fpcr, n| div(fpcr, n, 0x4200);
        assert_eq!(third(RN, 0x3C00), (0x3555, FPSR_IXC));
        assert_eq!(third(RP, 0x3C00), (0x3556, FPSR_IXC));
        assert_eq!(third(RM, 0x3C00), (0x3555, FPSR_IXC));
        assert_eq!(third(RZ, 0x3C00), (0x3555, FPSR_IXC));
        assert_eq!(third(RM, 0xBC00), (0xB556, FPSR_IXC));
    }

    // #399: a separately rounded product loses the 2^-20 term.
    #[test]
    fn muladd_rounds_only_once() {
        assert_eq!(muladd(0, 0xBC02, 0x3C01, 0x3C01), (0x0010, 0));
    }

    // #399: NaN operands reach `Fmt::value`, which must keep them NaN for the
    // NaN path to be taken.
    #[test]
    fn a_nan_operand_takes_the_nan_path() {
        assert_eq!(addsub(RN, 0x7C01, 0x3C00, false), (0x7E01, FPSR_IOC));
        assert_eq!(mul(RN, 0x3C00, 0x7E05), (0x7E05, 0));
    }

    // #399: an integer source must round once, from the exact integer.
    #[test]
    fn from_int_rounds_and_overflows() {
        assert_eq!(from_int(RN, 2049, 0), (0x6800, FPSR_IXC));
        assert_eq!(from_int(RP, 2049, 0), (0x6801, FPSR_IXC));
        assert_eq!(
            from_int(RN, i128::from(u64::MAX), 0),
            (0x7C00, FPSR_OFC | FPSR_IXC)
        );
    }

    // #399: a 16-bit destination saturates at its own range, not at 32 bits.
    #[test]
    fn to_int_saturates_to_a_16_bit_destination() {
        assert_eq!(to_int(RN, 0x7BFF, 3, 0, true, 16), (0x7FFF, FPSR_IOC));
        assert_eq!(to_int(RN, 0x7BFF, 3, 0, false, 16), (0xFFE0, 0));
    }

    // #399: VFPExpandImm has its own exponent width for N = 16.
    #[test]
    fn expand_imm_builds_half_constants() {
        assert_eq!(expand_imm(0x70), 0x3C00); // #1.0
        assert_eq!(expand_imm(0xC0), 0xB000); // #-0.125
        assert_eq!(expand_imm(0x3F), 0x4FC0); // #31.0
    }

    // #399: sqrt(2) is inexact in f64 too, so RP needs the residue's sign.
    #[test]
    fn sqrt_rounds_per_rmode_and_rejects_negatives() {
        assert_eq!(sqrt(RN, 0x4000), (0x3DA8, FPSR_IXC));
        assert_eq!(sqrt(RP, 0x4000), (0x3DA9, FPSR_IXC));
        assert_eq!(sqrt(RN, 0x8000), (0x8000, 0));
        assert_eq!(sqrt(RN, 0xBC00), (0x7E00, FPSR_IOC));
    }

    // #399: the NaN variants and signed zeros go through the shared S/D code,
    // which must work on the half format.
    #[test]
    fn max_orders_signed_zeros_and_maxnm_drops_a_quiet_nan() {
        assert_eq!(max(RN, 0x8000, 0x0000, true, false), (0x0000, 0));
        assert_eq!(max(RN, 0x8000, 0x0000, false, false), (0x8000, 0));
        assert_eq!(max(RN, 0x7E05, 0x3C00, true, false), (0x7E05, 0));
        assert_eq!(max(RN, 0x7E05, 0x3C00, true, true), (0x3C00, 0));
    }

    // #399: only a signalling compare (or an sNaN) raises IOC.
    #[test]
    fn compare_reports_unordered_and_signals_as_asked() {
        let unordered = (false, false, true, true);
        assert_eq!(compare(RN, 0x7E00, 0x3C00, false), (unordered, 0));
        assert_eq!(compare(RN, 0x7E00, 0x3C00, true), (unordered, FPSR_IOC));
        assert_eq!(
            compare(RN, 0x3C00, 0x4000, false),
            ((true, false, false, false), 0)
        );
    }

    // #399: a result of zero keeps the operand's sign, and only FRINTX is
    // inexact.
    #[test]
    fn frint_keeps_the_sign_of_a_zero_result() {
        assert_eq!(frint(RN, 0xB400, 0, false), (0x8000, 0)); // -0.25
        assert_eq!(frint(RN, 0x4100, 0, true), (0x4000, FPSR_IXC)); // 2.5
    }
}
