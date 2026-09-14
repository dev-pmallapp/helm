//! AArch64 instruction → DecodedFields extraction.

#![allow(missing_docs)]

use crate::regs::{REG_SP, REG_XZR};
use crate::stencil::types::DecodedFields;
use helm_arch::aarch64::insn::{Instruction, Opcode};

/// Compute a 16-bit bitmask for an ARM condition code.
///
/// The bitmask has bit `i` set if the 4-bit NZCV value `i` (where
/// N=bit3, Z=bit2, C=bit1, V=bit0) means "taken" for this condition.
fn cond_to_bitmask(cond: u32) -> u16 {
    let mut mask = 0u16;
    for nzcv_4 in 0u32..16 {
        let n = (nzcv_4 >> 3) & 1;
        let z = (nzcv_4 >> 2) & 1;
        let c = (nzcv_4 >> 1) & 1;
        let v = nzcv_4 & 1;
        let cc = cond >> 1;
        let base = match cc {
            0 => z,                           // EQ/NE
            1 => c,                           // CS/CC
            2 => n,                           // MI/PL
            3 => v,                           // VS/VC
            4 => c & (z ^ 1),                 // HI/LS
            5 => (n == v) as u32,             // GE/LT
            6 => ((n == v) as u32) & (z ^ 1), // GT/LE
            7 => 1,                           // AL/NV
            _ => 1,
        };
        let taken = if (cond & 1) != 0 && cc != 7 {
            base ^ 1
        } else {
            base
        };
        if taken != 0 {
            mask |= 1 << nzcv_4;
        }
    }
    mask
}

#[inline]
fn xzr_slot(reg: u32) -> u8 {
    if reg == 31 {
        REG_XZR as u8
    } else {
        reg as u8
    }
}

#[inline]
fn sp_slot(reg: u32) -> u8 {
    if reg == 31 {
        REG_SP as u8
    } else {
        reg as u8
    }
}

/// Extract stencil fields from a decoded AArch64 instruction.
///
/// Maps the `Instruction` struct fields into the ISA-neutral `DecodedFields`
/// representation used by the stencil compiler for hole patching.
pub fn extract_fields_a64(insn: &Instruction, pc: u64) -> DecodedFields {
    let mut f = DecodedFields {
        rd: xzr_slot(insn.rd),
        rn: xzr_slot(insn.rn),
        rm: xzr_slot(insn.rm),
        ra: xzr_slot(insn.ra),
        rt: xzr_slot(insn.rd), // For loads/stores, rd == rt in AArch64 encoding
        rt2: xzr_slot(insn.pair_second),
        imm: insn.imm,
        simm: 0,
        shamt: insn.shift_amt as u8,
        sf: if insn.sf { 1 } else { 0 },
        shift: insn.shift_type as u8,
        cond: insn.cond as u8,
        rd_is_source: false,
        branch_target: 0,
        pc,
        next_pc: pc + 4,
        mem_read_fn: 0,
        mem_write_fn: 0,
    };

    match insn.opcode {
        // Register 31 is SP in the immediate and extended-register forms of
        // ADD/SUB, and XZR in the shifted-register form (`AddReg`/`SubReg`,
        // see `decode_dp_add_sub_reg`). Lumping them together compiled
        // `NEG X0, X0` -- i.e. `SUB X0, XZR, X0` -- as `SUB X0, SP, X0`,
        // and `SUB XZR, X1, X2` wrote its result over SP (issue #701).
        // `AddReg`/`SubReg` therefore keep the `xzr_slot` mapping applied
        // above and are deliberately absent here.
        Opcode::AddImm | Opcode::SubImm | Opcode::AddExt | Opcode::SubExt => {
            f.rd = sp_slot(insn.rd);
            f.rn = sp_slot(insn.rn);
        }
        Opcode::Ldr
        | Opcode::Str
        | Opcode::Ldrb
        | Opcode::Strb
        | Opcode::Ldrh
        | Opcode::Strh
        | Opcode::Ldrsw
        | Opcode::Ldrsh
        | Opcode::Ldrsb
        | Opcode::Ldp
        | Opcode::Stp
        | Opcode::Ldur
        | Opcode::Stur => {
            f.rn = sp_slot(insn.rn);
            // Stores read Rd (= Rt) instead of writing it; see `rd_is_source`.
            f.rd_is_source = matches!(
                insn.opcode,
                Opcode::Str | Opcode::Strb | Opcode::Strh | Opcode::Stp | Opcode::Stur
            );
        }
        _ => {}
    }

    // Compute branch_target for branch opcodes.
    match insn.opcode {
        Opcode::B | Opcode::Bl => {
            f.branch_target = (pc as i64 + insn.imm) as u64;
        }
        Opcode::BCond | Opcode::Cbz | Opcode::Cbnz => {
            f.branch_target = (pc as i64 + insn.imm) as u64;
            f.rt = insn.rd as u8;
        }
        Opcode::Tbz | Opcode::Tbnz => {
            f.branch_target = (pc as i64 + insn.imm) as u64;
            f.rt = insn.rn as u8;
        }
        _ => {}
    }

    // For MOVK: shamt = hw * 16 (shift position for 16-bit insert)
    if insn.opcode == Opcode::Movk {
        f.shamt = (insn.imm2 as u8) * 16;
        // imm is the raw imm16 value for MOVK
    }

    // For BCond: compute a 16-bit bitmask where bit[nzcv_4bit] = 1 if
    // this NZCV combination means "taken" for this condition code.
    // This avoids the compiler constant-folding the cond code at compile time.
    if insn.opcode == Opcode::BCond {
        f.imm = cond_to_bitmask(insn.cond) as i64;
    }

    // LDPSW writes full 64-bit X registers even though the decoder reports
    // sf=0 (its element size is 32 bits). `sf` drives the compiler's W-rezero
    // epilogue, which would clear the upper half of Rt and undo the sign
    // extension, so report the architectural destination width here.
    if insn.opcode == Opcode::Ldp && insn.signed_load {
        f.sf = 1;
    }

    // Conditional selects take the same 16-bit taken-mask as BCond, not the
    // raw condition code. A raw code is miscompiled for EQ (cond == 0): the C
    // compiler knows `&HOLE_IMM != NULL`, so on the `cond >> 1 == 0` path it
    // can prove `cond == 1` and fold the `cond & 1` inversion unconditionally,
    // turning every `CSEL ..., EQ` into `..., NE`. Masks are never zero, so
    // the non-null assumption cannot bite the same way.
    match insn.opcode {
        Opcode::Csel | Opcode::Csinc | Opcode::Csinv | Opcode::Csneg => {
            f.imm = i64::from(cond_to_bitmask(insn.cond));
        }
        _ => {}
    }

    // For Adr: pre-compute pc + imm
    if insn.opcode == Opcode::Adr {
        f.imm = (pc as i64 + insn.imm) as i64;
    }

    // For Adrp: pre-compute (pc & ~0xFFF) + (imm << 12)
    // Decoder stores raw 21-bit signed offset; we apply the page shift here.
    if insn.opcode == Opcode::Adrp {
        f.imm = ((pc & !0xFFF) as i64 + (insn.imm << 12)) as i64;
    }

    // For Sbfm/Ubfm: immr in imm, imms in shamt
    // The decoder stores immr in imm and imms in imm2.
    if matches!(insn.opcode, Opcode::Sbfm | Opcode::Ubfm) {
        f.imm = insn.imm; // immr
        f.shamt = insn.imm2 as u8; // imms
    }

    // For Extr: LSB stored in insn.imm, put into shamt for the stencil
    if insn.opcode == Opcode::Extr {
        f.shamt = insn.imm as u8;
    }

    // For TBZ/TBNZ: bit number in imm2, put into shamt
    if matches!(insn.opcode, Opcode::Tbz | Opcode::Tbnz) {
        f.shamt = insn.imm2 as u8;
    }

    // For loads/stores: rt = rd, rn = base register, imm = offset
    // The decoder already pre-computes the scaled offset in insn.imm.

    // For RET: rn = X30 by default (decoder sets insn.rn)
    if insn.opcode == Opcode::Ret && insn.rn == 0 {
        f.rn = 30; // Default to X30 if not specified
    }

    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use helm_arch::aarch64::insn::Instruction;

    #[test]
    fn extract_add_imm_fields() {
        let insn = Instruction {
            opcode: Opcode::AddImm,
            rd: 5,
            rn: 3,
            imm: 42,
            sf: true,
            pc: 0x1000,
            ..Instruction::zeroed()
        };
        let f = extract_fields_a64(&insn, 0x1000);
        assert_eq!(f.rd, 5);
        assert_eq!(f.rn, 3);
        assert_eq!(f.imm, 42);
        assert_eq!(f.sf, 1);
        assert_eq!(f.next_pc, 0x1004);
    }

    #[test]
    fn extract_branch_target() {
        let insn = Instruction {
            opcode: Opcode::B,
            imm: 0x100, // branch offset
            pc: 0x2000,
            ..Instruction::zeroed()
        };
        let f = extract_fields_a64(&insn, 0x2000);
        assert_eq!(f.branch_target, 0x2100);
        assert_eq!(f.next_pc, 0x2004);
    }

    #[test]
    fn extract_cbz_fields() {
        let insn = Instruction {
            opcode: Opcode::Cbz,
            rd: 7,
            imm: -0x10,
            sf: true,
            pc: 0x3000,
            ..Instruction::zeroed()
        };
        let f = extract_fields_a64(&insn, 0x3000);
        assert_eq!(f.rt, 7);
        assert_eq!(f.branch_target, 0x2FF0);
    }
}
