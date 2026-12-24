//! AdvSIMD widening ("long") integer operations: the three-different group,
//! the by-element long multiplies and SSHLL/USHLL (issue #49).
//!
//! All of them read `Vn` (and `Vm`) as narrow lanes of `eb` bits, taken from the
//! lower half of the register or, for the `2` forms (Q = 1), the upper half, and
//! produce `2 * eb`-bit lanes that fill the whole 128-bit destination.

use super::helpers::illegal_instruction;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::HartException;

/// Zero- or sign-extend the low `bits` bits of `v` to an `i128`.
#[inline]
fn extend(v: u128, bits: u32, signed: bool) -> i128 {
    let v = v & ((1u128 << bits) - 1);
    if signed && v >> (bits - 1) != 0 {
        (v as i128) - (1i128 << bits)
    } else {
        v as i128
    }
}

#[inline]
fn lane(v: u128, bits: u32, idx: u32) -> u128 {
    (v >> (idx * bits)) & ((1u128 << bits) - 1)
}

/// Combine the 128-bit wide lanes back into a register, truncating each to `wb`.
#[inline]
fn put(acc: &mut u128, wb: u32, idx: u32, val: i128) {
    *acc |= ((val as u128) & ((1u128 << wb) - 1)) << (idx * wb);
}

/// S/UADDL, S/UADDW, S/USUBL, S/USUBW, S/UMLAL, S/UMLSL, S/UMULL (+ `2` forms).
pub(super) fn exec_long_diff(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    let raw = insn.raw;
    let signed = (raw >> 29) & 1 == 0;
    let opcode = (raw >> 12) & 0xF;
    if insn.size == 3 {
        return Err(illegal_instruction(insn));
    }
    let eb = 8u32 << insn.size;
    let wb = eb * 2;
    let lanes = 64 / eb;
    let part = if insn.sf { lanes } else { 0 };
    let vn = a.v[insn.rn as usize];
    let vm = a.v[insn.rm as usize];
    let vd = a.v[insn.rd as usize];
    let mut out = 0u128;
    for i in 0..lanes {
        let m = extend(lane(vm, eb, part + i), eb, signed);
        // ADDW/SUBW take a wide first operand; every other row a narrow one.
        let n = if matches!(opcode, 1 | 3) {
            extend(lane(vn, wb, i), wb, signed)
        } else {
            extend(lane(vn, eb, part + i), eb, signed)
        };
        let acc = extend(lane(vd, wb, i), wb, false);
        let r = match opcode {
            0 | 1 => n + m,
            2 | 3 => n - m,
            8 => acc + n * m,
            10 => acc - n * m,
            12 => n * m,
            _ => return Err(illegal_instruction(insn)),
        };
        put(&mut out, wb, i, r);
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// S/UMLAL, S/UMLSL, S/UMULL by element (+ `2` forms).
pub(super) fn exec_long_elem(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
) -> Result<(), HartException> {
    let raw = insn.raw;
    let signed = (raw >> 29) & 1 == 0;
    let opcode = (raw >> 12) & 0xF;
    let (h, l, m_bit) = ((raw >> 11) & 1, (raw >> 21) & 1, (raw >> 20) & 1);
    // H:L:M indexes 16-bit elements (Rm is 4 bits); H:L indexes 32-bit ones and
    // M becomes Rm[4].
    let (eb, idx, rm) = match insn.size {
        1 => (16u32, (h << 2) | (l << 1) | m_bit, (raw >> 16) & 0xF),
        2 => (32u32, (h << 1) | l, (raw >> 16) & 0x1F),
        _ => return Err(illegal_instruction(insn)),
    };
    let wb = eb * 2;
    let lanes = 64 / eb;
    let part = if insn.sf { lanes } else { 0 };
    let vn = a.v[insn.rn as usize];
    let vd = a.v[insn.rd as usize];
    let m = extend(lane(a.v[rm as usize], eb, idx), eb, signed);
    let mut out = 0u128;
    for i in 0..lanes {
        let n = extend(lane(vn, eb, part + i), eb, signed);
        let acc = extend(lane(vd, wb, i), wb, false);
        let r = match opcode {
            0b0010 => acc + n * m,
            0b0110 => acc - n * m,
            0b1010 => n * m,
            _ => return Err(illegal_instruction(insn)),
        };
        put(&mut out, wb, i, r);
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}

/// SSHLL/USHLL and SXTL/UXTL (shift 0): extend each narrow lane, then shift left.
pub(super) fn exec_shll(insn: &Instruction, a: &mut Aarch64ArchState) -> Result<(), HartException> {
    let immhb = insn.imm as u32;
    let eb = match immhb >> 3 {
        0b0001 => 8u32,
        0b0010 | 0b0011 => 16,
        0b0100..=0b0111 => 32,
        _ => return Err(illegal_instruction(insn)),
    };
    let shift = immhb - eb;
    let wb = eb * 2;
    let lanes = 64 / eb;
    let part = if insn.sf { lanes } else { 0 };
    let signed = insn.opcode == Opcode::SimdSxtl;
    let vn = a.v[insn.rn as usize];
    let mut out = 0u128;
    for i in 0..lanes {
        put(
            &mut out,
            wb,
            i,
            extend(lane(vn, eb, part + i), eb, signed) << shift,
        );
    }
    a.v[insn.rd as usize] = out;
    Ok(())
}
