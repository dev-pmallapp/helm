//! AdvSIMD forms Alpine userspace uses that the original executor refused:
//! SRI, CLZ, CNT, ADDV, the lane-wise integer min/max, vector FNEG, scalar FABD
//! and scalar UQSUB (issue #49).

use super::helpers::illegal_instruction;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::HartException;

/// FPSR.QC, the cumulative saturation flag.
const FPSR_QC: u32 = 1 << 27;

#[inline]
fn reg_mask(insn: &Instruction) -> u128 {
    if insn.sf {
        u128::MAX
    } else {
        u64::MAX as u128
    }
}

#[inline]
fn lane_mask(bits: u32) -> u128 {
    (1u128 << bits) - 1
}

/// SRI Vd.T, Vn.T, #shift (and the scalar D form): each lane's top `shift` bits of
/// the destination are kept, the rest is `Vn >> shift`.
pub(super) fn exec_sri(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    let immhb = insn.imm as u32;
    let eb = match immhb >> 3 {
        0b0001 => 8u32,
        0b0010 | 0b0011 => 16,
        0b0100..=0b0111 => 32,
        0b1000..=0b1111 => 64,
        _ => return Err(illegal_instruction(insn)),
    };
    // A 64-bit lane needs Q=1 as a vector; the scalar form arrives as D with Q=0
    // too, so the decoder is what keeps the reserved vector encoding out.
    let shift = 2 * eb - immhb;
    let lanes = (if insn.sf { 128 } else { 64 }) / eb;
    let emask = lane_mask(eb);
    let vn = a.v[insn.rn as usize];
    let vd = a.v[insn.rd as usize];
    // Bits of each lane that receive the shifted source.
    let ins = emask >> shift;
    let mut out = 0u128;
    for i in 0..lanes {
        let sh = i * eb;
        let n = (vn >> sh) & emask;
        let d = (vd >> sh) & emask;
        out |= ((n >> shift & ins) | (d & !ins & emask)) << sh;
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// CLZ Vd.T, Vn.T (8/16/32-bit lanes).
pub(super) fn exec_clz(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    if insn.size == 3 {
        return Err(illegal_instruction(insn));
    }
    let eb = 8u32 << insn.size;
    let lanes = (if insn.sf { 128 } else { 64 }) / eb;
    let src = a.v[insn.rn as usize];
    let mut out = 0u128;
    for i in 0..lanes {
        let x = (src >> (i * eb)) & lane_mask(eb);
        out |= ((x.leading_zeros() - (128 - eb)) as u128) << (i * eb);
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// CNT Vd.T, Vn.T (bytes only).
pub(super) fn exec_cnt(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    if insn.size != 0 {
        return Err(illegal_instruction(insn));
    }
    let src = a.v[insn.rn as usize] & reg_mask(insn);
    let mut out = 0u128;
    for i in 0..16 {
        out |= (((src >> (i * 8)) as u8).count_ones() as u128) << (i * 8);
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// ADDV Bd/Hd/Sd, Vn.T: sum of all lanes modulo the element size, scalar result.
pub(super) fn exec_addv(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    // size 11 and the 2S arrangement (size 10, Q=0) are unallocated.
    if insn.size == 3 || (insn.size == 2 && !insn.sf) {
        return Err(illegal_instruction(insn));
    }
    let eb = 8u32 << insn.size;
    let lanes = (if insn.sf { 128 } else { 64 }) / eb;
    let src = a.v[insn.rn as usize];
    let mut sum = 0u128;
    for i in 0..lanes {
        sum = sum.wrapping_add((src >> (i * eb)) & lane_mask(eb));
    }
    a.v[insn.rd as usize] = sum & lane_mask(eb);
    Ok(())
}

/// UMAX/UMIN/SMAX/SMIN Vd.T, Vn.T, Vm.T.
pub(super) fn exec_minmax(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    if insn.size == 3 {
        return Err(illegal_instruction(insn));
    }
    let eb = 8u32 << insn.size;
    let lanes = (if insn.sf { 128 } else { 64 }) / eb;
    let signed = matches!(insn.opcode, Opcode::SimdSmax | Opcode::SimdSmin);
    let want_max = matches!(insn.opcode, Opcode::SimdSmax | Opcode::SimdUmax);
    let vn = a.v[insn.rn as usize];
    let vm = a.v[insn.rm as usize];
    let key = |x: u128| -> i128 {
        if signed && x >> (eb - 1) != 0 {
            x as i128 - (1i128 << eb)
        } else {
            x as i128
        }
    };
    let mut out = 0u128;
    for i in 0..lanes {
        let n = (vn >> (i * eb)) & lane_mask(eb);
        let m = (vm >> (i * eb)) & lane_mask(eb);
        let pick_n = if want_max {
            key(n) >= key(m)
        } else {
            key(n) <= key(m)
        };
        out |= (if pick_n { n } else { m }) << (i * eb);
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// FNEG Vd.T, Vn.T (2S/4S/2D): flip the sign bit of every lane.
pub(super) fn exec_fneg_vec(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    // size is 10 (single) or 11 (double); a D lane needs Q=1.
    let eb = match insn.size {
        2 => 32u32,
        3 if insn.sf => 64,
        _ => return Err(illegal_instruction(insn)),
    };
    let lanes = (if insn.sf { 128 } else { 64 }) / eb;
    let src = a.v[insn.rn as usize];
    let mut sign = 0u128;
    for i in 0..lanes {
        sign |= 1u128 << (i * eb + eb - 1);
    }
    a.v[insn.rd as usize] = (src ^ sign) & reg_mask(insn);
    Ok(())
}

/// FABD Sd/Dd: |Vn - Vm| as an FP subtraction followed by clearing the sign.
pub(super) fn exec_fabd(insn: &Instruction, a: &mut Aarch64ArchState) {
    // Half precision has its own helpers (#399).
    if insn.ftype == 3 {
        return super::fp_f16::exec_fabd(a, insn);
    }
    let n = a.v[insn.rn as usize];
    let m = a.v[insn.rm as usize];
    // NaN results follow the Arm rules, then FPAbs clears the sign (#180);
    // the subtraction sets the FPSR flags (#181).
    let (bits, flags) = super::helpers::fabd(a.fpcr, a.fpsr, insn.ftype, n as u64, m as u64);
    a.v[insn.rd as usize] = u128::from(bits);
    a.fpsr |= flags;
}

/// UQSUB Bd/Hd/Sd/Dd: unsigned saturating subtract; sets FPSR.QC when it clamps.
pub(super) fn exec_uqsub(insn: &Instruction, a: &mut Aarch64ArchState) {
    let mask = lane_mask(8u32 << insn.size);
    let n = a.v[insn.rn as usize] & mask;
    let m = a.v[insn.rm as usize] & mask;
    if m > n {
        a.fpsr |= FPSR_QC;
    }
    a.v[insn.rd as usize] = n.saturating_sub(m);
}
