//! The floating-point rows of the AdvSIMD vector three-same group on S and D
//! lanes (issue #397), and FP multiply by element (issue #410).
//!
//! Each lane is the scalar operation: the same helpers give the NaN rules, the
//! FPCR rounding mode and flush-to-zero and the FPSR flags, and the flags of
//! all lanes accumulate. The pairwise rows work on the concatenation Vm:Vn.

use super::fp_exc::{self, FpOut};
use super::fp_nan::{fp_max, fp_max_num, Fmt, F32, F64};
use super::fp_round::flush2;
use super::helpers::{fabd, illegal_instruction};
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::Instruction;
use helm_core::HartException;

/// The row, from U (bit 29), `a` (bit 23) and opcode (bits 15:11).
#[derive(Clone, Copy)]
enum Op {
    Add,
    Sub,
    Mul,
    Mulx,
    Div,
    Mla,
    Mls,
    Max,
    Min,
    MaxNm,
    MinNm,
    Abd,
    CmEq,
    CmGe,
    CmGt,
    AcGe,
    AcGt,
    RecpS,
    RsqrtS,
}

/// The operation of a row and whether it is pairwise.
fn row(u: u32, a: u32, opcode5: u32) -> Option<(Op, bool)> {
    Some(match (u, opcode5, a) {
        (0, 0b11000, 0) => (Op::MaxNm, false),
        (0, 0b11000, 1) => (Op::MinNm, false),
        (0, 0b11001, 0) => (Op::Mla, false),
        (0, 0b11001, 1) => (Op::Mls, false),
        (0, 0b11010, 0) => (Op::Add, false),
        (0, 0b11010, 1) => (Op::Sub, false),
        (0, 0b11011, 0) => (Op::Mulx, false),
        (0, 0b11100, 0) => (Op::CmEq, false),
        (0, 0b11110, 0) => (Op::Max, false),
        (0, 0b11110, 1) => (Op::Min, false),
        (0, 0b11111, 0) => (Op::RecpS, false),
        (0, 0b11111, 1) => (Op::RsqrtS, false),
        (1, 0b11000, 0) => (Op::MaxNm, true),
        (1, 0b11000, 1) => (Op::MinNm, true),
        (1, 0b11010, 0) => (Op::Add, true),
        (1, 0b11010, 1) => (Op::Abd, false),
        (1, 0b11011, 0) => (Op::Mul, false),
        (1, 0b11100, 0) => (Op::CmGe, false),
        (1, 0b11100, 1) => (Op::CmGt, false),
        (1, 0b11101, 0) => (Op::AcGe, false),
        (1, 0b11101, 1) => (Op::AcGt, false),
        (1, 0b11110, 0) => (Op::Max, true),
        (1, 0b11110, 1) => (Op::Min, true),
        (1, 0b11111, 0) => (Op::Div, false),
        _ => return None,
    })
}

/// FMULX (`FPMulX`): FMUL, except that zero times infinity is 2.0 with the
/// product's sign and no Invalid Operation.
fn mulx(fpcr: u32, fpsr: u32, double: bool, n: u64, m: u64) -> FpOut {
    let f = if double { F64 } else { F32 };
    let (n, m, idc) = flush2(fpcr, f, n, m);
    if (f.is_inf(n) && f.is_zero(m)) || (f.is_zero(n) && f.is_inf(m)) {
        let two = if double {
            2.0f64.to_bits()
        } else {
            u64::from(2.0f32.to_bits())
        };
        return (two | ((n ^ m) & f.sign()), idc);
    }
    let (res, flags) = fp_exc::mul(fpcr, fpsr, double, n, m);
    (res, flags | idc)
}

/// FCMEQ/FCMGE/FCMGT and FACGE/FACGT: all ones when true, zero when false or
/// unordered. FCMEQ is quiet; the ordered compares signal every NaN.
fn compare(fpcr: u32, f: Fmt, op: Op, n: u64, m: u64) -> FpOut {
    let (mut n, mut m, idc) = flush2(fpcr, f, n, m);
    if matches!(op, Op::AcGe | Op::AcGt) {
        (n, m) = (f.abs(n), f.abs(m));
    }
    let (x, y) = (f.value(n), f.value(m));
    let holds = match op {
        Op::CmEq => x == y,
        Op::CmGe | Op::AcGe => x >= y,
        _ => x > y,
    };
    let flags = fp_exc::compare_flags(f, n, m, !matches!(op, Op::CmEq));
    (if holds { u64::MAX } else { 0 }, flags | idc)
}

/// FRECPS (`FPRecipStepFused`, 2 - n*m) and FRSQRTS (`FPRSqrtStepFused`,
/// (3 - n*m) / 2), each rounded once.
fn step(fpcr: u32, fpsr: u32, double: bool, sqrt: bool, n: u64, m: u64) -> FpOut {
    let f = if double { F64 } else { F32 };
    // FPNeg comes before unpacking, so it flips the sign of a NaN too.
    let (op1, m, idc) = flush2(fpcr, f, f.neg(n), m);
    let bits = |s: f32, d: f64| {
        if double {
            d.to_bits()
        } else {
            u64::from(s.to_bits())
        }
    };
    // With a NaN operand, `muladd` with a non-NaN addend makes the same choice
    // and raises the same flag as FPProcessNaNs, so only the infinities need
    // handling here.
    if !f.is_nan(op1) && !f.is_nan(m) {
        if (f.is_inf(op1) && f.is_zero(m)) || (f.is_zero(op1) && f.is_inf(m)) {
            let res = if sqrt { bits(1.5, 1.5) } else { bits(2.0, 2.0) };
            return (res, idc);
        }
        if f.is_inf(op1) || f.is_inf(m) {
            let inf = bits(f32::INFINITY, f64::INFINITY);
            return (inf | ((op1 ^ m) & f.sign()), idc);
        }
    }
    let (addend, op1, m) = if sqrt {
        // (3 + op1*m) / 2 is 1.5 + (op1/2)*m, one fused operation as long as
        // the halving is exact: it is for a finite value with exponent field
        // 2 or more, whose half is still normal (a NaN must pass through
        // untouched). When neither non-NaN operand is one, both are below
        // twice the smallest normal, so the product is far
        // below half an ulp of 1.5 and only its sign matters: leaving it
        // unhalved gives the identical result and flags.
        let halvable = |x: u64| f.value(x).is_finite() && f.abs(x) >= 2 * f.min_normal();
        let half = |x: u64| x - f.min_normal();
        let addend = bits(1.5, 1.5);
        if halvable(op1) {
            (addend, half(op1), m)
        } else if halvable(m) {
            (addend, op1, half(m))
        } else {
            (addend, op1, m)
        }
    } else {
        (bits(2.0, 2.0), op1, m)
    };
    let (res, flags) = fp_exc::muladd(fpcr, fpsr, double, addend, op1, m);
    (res, flags | idc)
}

/// One lane: `d` is the Vd lane (FMLA/FMLS), `n` and `m` the operands.
fn lane_op(op: Op, fpcr: u32, fpsr: u32, double: bool, d: u64, n: u64, m: u64) -> FpOut {
    let f = if double { F64 } else { F32 };
    match op {
        Op::Add => fp_exc::addsub(fpcr, fpsr, double, n, m, false),
        Op::Sub => fp_exc::addsub(fpcr, fpsr, double, n, m, true),
        Op::Mul => fp_exc::mul(fpcr, fpsr, double, n, m),
        Op::Mulx => mulx(fpcr, fpsr, double, n, m),
        Op::Div => fp_exc::div(fpcr, fpsr, double, n, m),
        Op::Mla => fp_exc::muladd(fpcr, fpsr, double, d, n, m),
        Op::Mls => fp_exc::muladd(fpcr, fpsr, double, d, f.neg(n), m),
        Op::Max | Op::Min | Op::MaxNm | Op::MinNm => {
            let (n, m, idc) = flush2(fpcr, f, n, m);
            let max = matches!(op, Op::Max | Op::MaxNm);
            let res = if matches!(op, Op::Max | Op::Min) {
                fp_max(fpcr, f, n, m, max)
            } else {
                fp_max_num(fpcr, f, n, m, max)
            };
            (res, fp_exc::snan_flags2(f, n, m) | idc)
        }
        Op::Abd => fabd(fpcr, fpsr, u32::from(double), n, m),
        Op::CmEq | Op::CmGe | Op::CmGt | Op::AcGe | Op::AcGt => compare(fpcr, f, op, n, m),
        Op::RecpS => step(fpcr, fpsr, double, false, n, m),
        Op::RsqrtS => step(fpcr, fpsr, double, true, n, m),
    }
}

/// Execute one FP three-same row on .2S, .4S or .2D.
pub(super) fn exec_fp_three_same(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    let raw = insn.raw;
    let (u, high, opcode5) = ((raw >> 29) & 1, (raw >> 23) & 1, (raw >> 11) & 0x1F);
    let Some((op, pairwise)) = row(u, high, opcode5) else {
        return Err(illegal_instruction(insn));
    };
    let double = (raw >> 22) & 1 != 0;
    let bits: u32 = if double { 64 } else { 32 };
    let lanes = if insn.sf { 128 / bits } else { 64 / bits };
    let mask = u128::from(u64::MAX >> (64 - bits));
    let lane = |v: u128, i: u32| ((v >> (i * bits)) & mask) as u64;
    // Read before writing: Vd may be a source.
    let vn = a.v[insn.rn as usize];
    let vm = a.v[insn.rm as usize];
    let vd = a.v[insn.rd as usize];
    // Lane `i` of Vm:Vn, Vn's lanes being the low ones.
    let concat = |i: u32| {
        if i < lanes {
            lane(vn, i)
        } else {
            lane(vm, i - lanes)
        }
    };
    let mut out = 0u128;
    let mut flags = 0;
    for i in 0..lanes {
        let (n, m) = if pairwise {
            (concat(2 * i), concat(2 * i + 1))
        } else {
            (lane(vn, i), lane(vm, i))
        };
        let (res, raised) = lane_op(op, a.fpcr, a.fpsr | flags, double, lane(vd, i), n, m);
        out |= (u128::from(res) & mask) << (i * bits);
        flags |= raised;
    }
    a.v[insn.rd as usize] = out;
    a.fpsr |= flags;
    Ok(())
}

/// Execute FMLA/FMLS/FMUL/FMULX by element: vector on .2S, .4S or .2D, scalar
/// on one S or D lane.
pub(super) fn exec_fp_by_element(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    let raw = insn.raw;
    let op = match ((raw >> 29) & 1, (raw >> 12) & 0xF) {
        (0, 0b0001) => Op::Mla,
        (0, 0b0101) => Op::Mls,
        (0, 0b1001) => Op::Mul,
        (1, 0b1001) => Op::Mulx,
        _ => return Err(illegal_instruction(insn)),
    };
    let scalar = (raw >> 28) & 1 != 0;
    let double = (raw >> 22) & 1 != 0;
    let bits: u32 = if double { 64 } else { 32 };
    let lanes = match (scalar, insn.sf) {
        (true, _) => 1,
        (false, true) => 128 / bits,
        (false, false) => 64 / bits,
    };
    let mask = u128::from(u64::MAX >> (64 - bits));
    let lane = |v: u128, i: u32| ((v >> (i * bits)) & mask) as u64;
    // Read before writing: Vd may be a source.
    let vn = a.v[insn.rn as usize];
    let element = lane(a.v[insn.rm as usize], insn.imm as u32);
    let vd = a.v[insn.rd as usize];
    let mut out = 0u128;
    let mut flags = 0;
    for i in 0..lanes {
        let (d, n) = (lane(vd, i), lane(vn, i));
        let (res, raised) = lane_op(op, a.fpcr, a.fpsr | flags, double, d, n, element);
        out |= (u128::from(res) & mask) << (i * bits);
        flags |= raised;
    }
    a.v[insn.rd as usize] = out;
    a.fpsr |= flags;
    Ok(())
}
