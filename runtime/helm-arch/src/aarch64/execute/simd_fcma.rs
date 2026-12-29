//! FEAT_FCMA: FCADD and FCMLA on S and D lanes, vector and by element
//! (issue #320). Elements are taken in (real, imaginary) pairs. The
//! half-precision forms are refused at decode until FEAT_FP16 (issue #323).

use super::fp_exc::{addsub, muladd};
use super::helpers::illegal_instruction;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::HartException;

pub(super) fn exec_fcma(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    let (double, width) = match insn.size {
        0b10 => (false, 32u32),
        0b11 => (true, 64),
        _ => return Err(illegal_instruction(insn)),
    };
    let pairs = (if insn.sf { 128 } else { 64 }) / (2 * width);
    let emask = (1u128 << width) - 1;
    let lane = |v: u128, i: u32| ((v >> (width * i)) & emask) as u64;
    // FPNeg: flips the sign bit, of a NaN too.
    let neg = |x: u64| x ^ (1u64 << (width - 1));

    // Copies, so that an aliased Vd does not change a source mid-instruction.
    let vn = a.v[insn.rn as usize];
    let vm = a.v[insn.rm as usize];
    let vd = a.v[insn.rd as usize];

    let (rot, index) = match insn.opcode {
        Opcode::FcmlaElem => (insn.imm as u32 & 3, Some(insn.imm as u32 >> 2)),
        _ => (insn.imm as u32, None),
    };

    let (fpcr, fpsr) = (a.fpcr, a.fpsr);
    let mut flags = 0;
    let mut out = 0u128;
    for e in 0..pairs {
        let (re, im) = (2 * e, 2 * e + 1);
        let ((dre, fre), (dim, fim)) = if insn.opcode == Opcode::Fcadd {
            let (mr, mi) = (lane(vm, re), lane(vm, im));
            let (el1, el3) = if rot == 0 {
                (neg(mi), mr)
            } else {
                (mi, neg(mr))
            };
            (
                addsub(fpcr, fpsr, double, lane(vn, re), el1, false),
                addsub(fpcr, fpsr, double, lane(vn, im), el3, false),
            )
        } else {
            let k = index.unwrap_or(e);
            let (mr, mi) = (lane(vm, 2 * k), lane(vm, 2 * k + 1));
            // Rotations 0 and 180 use the real part of Vn, 90 and 270 the
            // imaginary part.
            let nx = lane(vn, if rot & 1 == 0 { re } else { im });
            let (el1, el3) = match rot {
                0 => (mr, mi),
                1 => (neg(mi), mr),
                2 => (neg(mr), neg(mi)),
                _ => (mi, neg(mr)),
            };
            (
                muladd(fpcr, fpsr, double, lane(vd, re), nx, el1),
                muladd(fpcr, fpsr, double, lane(vd, im), nx, el3),
            )
        };
        out |= u128::from(dre) << (width * re);
        out |= u128::from(dim) << (width * im);
        flags |= fre | fim;
    }
    a.v[insn.rd as usize] = out;
    a.fpsr |= flags;
    Ok(())
}
