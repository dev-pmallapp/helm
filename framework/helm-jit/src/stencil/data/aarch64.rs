//! AArch64 stencil lookup — dispatches opcodes to generated stencil data.

#![allow(missing_docs)]
#![allow(unused_imports)]

use crate::stencil::data::reject as generic;
use crate::stencil::data::StencilLookup;
use crate::stencil::data::StencilLookup::{Found, Rejected};
use crate::stencil::types::{HelperFn, HoleKind, RegField, RelocKind, Stencil, StencilReloc};
use helm_arch::aarch64::insn::{Instruction, Opcode};

/// AArch64-specific reject reason constants.
///
/// These extend the generic reasons in [`super::reject`] with
/// architecture-specific detail. The `jit_rejects` plugin reports
/// them as-is, so users see the exact reason in the histogram.
pub mod reject {
    pub const LDRSB_W_FORM: &str = "ldrsb-w-form";
    pub const LDRSH_W_FORM: &str = "ldrsh-w-form";
    pub const LDP_STP_DISABLED: &str = "ldp-stp-disabled";
}

// Include the build-time generated stencil data (byte arrays + reloc tables).
// The generated file does NOT contain `use` statements — it relies on the
// imports above.
include!(concat!(env!("OUT_DIR"), "/generated_a64.rs"));

/// Returns true if the load/store uses an addressing mode our stencils
/// don't support (register-offset, pre-index, or post-index).
fn is_complex_addressing(insn: &Instruction) -> bool {
    insn.extend_type != 0 || insn.rm != 0 || insn.pre_index || insn.post_index
}

/// Pick the X- or W-form template for an opcode whose 64-bit template does not
/// describe its 32-bit behaviour.
#[inline]
fn sf_pick<'a>(insn: &Instruction, x_form: &'a Stencil, w_form: &'a Stencil) -> &'a Stencil {
    if insn.sf {
        x_form
    } else {
        w_form
    }
}

/// Look up a stencil for an AArch64 instruction.
///
/// Returns `Some(Found(&Stencil))` for supported opcodes,
/// `Some(Rejected(reason))` for recognized-but-unsupported opcodes,
/// and `None` for completely unknown opcodes (first-insn failure).
pub fn lookup(insn: &Instruction) -> Option<StencilLookup> {
    // Stencil templates operate on 64-bit X registers. For sf=0 (W-register)
    // instructions, the compiler emits a DWORD-zero epilogue to clear the upper
    // 32 bits of Rd after the stencil runs (AArch64 W-write zero-extension).
    //
    // The post-stencil W-rezero is correct *if and only if* the low 32 bits of
    // the 64-bit-template result equal the W-form result. That holds for:
    // add/sub/and/orr/eor/orn/bic, mov*, csel/csinc/csinv/csneg, and the
    // multiplies madd/mul/msub (low 32 of N×N = low 32 of low32×low32).
    //
    // Opcodes where the 64-bit template diverges from W-form semantics and
    // must still be rejected:
    //   - Division: Sdiv/Udiv — `(a/b) mod 2^32 ≠ (a%2^32 / b%2^32) mod 2^32`.
    //     W-form needs sign/zero-extend of the low 32 bits before dividing.
    //   - Bitfield: Sbfm/Ubfm — `immr`/`imms` are 32-bit-relative for sf=0.
    //     The 64-bit template `LSL Wn,Wm,#20` shifts to bit 52, which the
    //     W-rezero epilogue then erases — silently returns 0.
    //   - Other width-dependent: Clz (counts to 32 vs 64), Extr
    //     (concatenates two 32 vs two 64-bit halves).
    //
    // Rev is no longer in that list: it has a W-form template of its own
    // (STENCIL_REV_W) and is dispatched on `sf` below. See #712.
    //
    // Nor are the flag-setters AddsImm/SubsImm/AndsImm/AddsReg/SubsReg: each
    // has a `_W` template that computes NZCV over 32 bits, and each is
    // dispatched on `sf` below. See #714.
    let needs_sf_reject = matches!(
        insn.opcode,
        Opcode::Sdiv | Opcode::Udiv | Opcode::Sbfm | Opcode::Ubfm | Opcode::Clz | Opcode::Extr
    );
    if needs_sf_reject && !insn.sf {
        return Some(Rejected(generic::W_REGISTER));
    }

    // Stencil register-operation templates don't apply shifts (LSL/LSR/ASR).
    // Reject shifted-register instructions so the dynasm backend handles them.
    let is_shifted_reg = matches!(
        insn.opcode,
        Opcode::AddReg
            | Opcode::SubReg
            | Opcode::AddsReg
            | Opcode::SubsReg
            | Opcode::AndReg
            | Opcode::OrrReg
            | Opcode::EorReg
            | Opcode::OrnReg
            | Opcode::BicReg
    ) && (insn.shift_amt != 0 || insn.shift_type != 0);
    if is_shifted_reg {
        return Some(Rejected(generic::SHIFTED_REGISTER));
    }

    let s = match insn.opcode {
        // Data processing — immediate
        Opcode::AddImm => &STENCIL_ADD_IMM,
        Opcode::SubImm => &STENCIL_SUB_IMM,
        // Flag-setting: NZCV is width-dependent, so each width gets its own
        // template rather than one template plus the W-rezero epilogue (#714).
        Opcode::AddsImm => sf_pick(insn, &STENCIL_ADDS_IMM, &STENCIL_ADDS_IMM_W),
        Opcode::SubsImm => sf_pick(insn, &STENCIL_SUBS_IMM, &STENCIL_SUBS_IMM_W),
        Opcode::AndImm => &STENCIL_AND_IMM,
        Opcode::OrrImm => &STENCIL_ORR_IMM,
        Opcode::EorImm => &STENCIL_EOR_IMM,
        Opcode::AndsImm => sf_pick(insn, &STENCIL_ANDS_IMM, &STENCIL_ANDS_IMM_W),

        // MOV variants
        Opcode::Movz => &STENCIL_MOVZ,
        Opcode::Movn => &STENCIL_MOVN,
        Opcode::Movk => &STENCIL_MOVK,

        // Data processing — register
        Opcode::AddReg => &STENCIL_ADD_REG,
        Opcode::SubReg => &STENCIL_SUB_REG,
        Opcode::AddsReg => sf_pick(insn, &STENCIL_ADDS_REG, &STENCIL_ADDS_REG_W),
        Opcode::SubsReg => sf_pick(insn, &STENCIL_SUBS_REG, &STENCIL_SUBS_REG_W),
        Opcode::AndReg => &STENCIL_AND_REG,
        Opcode::OrrReg => &STENCIL_ORR_REG,
        Opcode::EorReg => &STENCIL_EOR_REG,
        Opcode::OrnReg => &STENCIL_ORN_REG,
        Opcode::BicReg => &STENCIL_BIC_REG,

        // Bitfield — split into extraction (imms >= immr) and insertion (imms < immr)
        Opcode::Sbfm => {
            if insn.imm2 >= insn.imm as u64 {
                &STENCIL_SBFM_EXT
            } else {
                &STENCIL_SBFM_INS
            }
        }
        Opcode::Ubfm => {
            if insn.imm2 >= insn.imm as u64 {
                &STENCIL_UBFM_EXT
            } else {
                &STENCIL_UBFM_INS
            }
        }

        // PC-relative (pre-computed in field extraction, fits 32-bit for SE mode)
        Opcode::Adr => &STENCIL_ADR,
        Opcode::Adrp => &STENCIL_ADRP,

        // Conditional select
        Opcode::Csel => &STENCIL_CSEL,
        Opcode::Csinc => &STENCIL_CSINC,
        Opcode::Csinv => &STENCIL_CSINV,
        Opcode::Csneg => &STENCIL_CSNEG,

        // Multiply/divide
        Opcode::Madd | Opcode::Mul => &STENCIL_MADD,
        Opcode::Msub => &STENCIL_MSUB,
        Opcode::Sdiv => &STENCIL_SDIV,
        Opcode::Udiv => &STENCIL_UDIV,

        // Bitfield extract
        Opcode::Extr => &STENCIL_EXTR,

        // Miscellaneous
        Opcode::Clz => &STENCIL_CLZ,
        // REV Wd, Wn reverses four bytes, REV Xd, Xn reverses eight -- two
        // templates, not one template plus the W-rezero epilogue (#712).
        Opcode::Rev => sf_pick(insn, &STENCIL_REV, &STENCIL_REV_W),

        // Loads — immediate offset only (register-offset → interpreter fallback)
        Opcode::Ldr if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldr => match insn.size {
            3 => &STENCIL_LDR64,
            2 => &STENCIL_LDR32,
            1 => &STENCIL_LDR16,
            0 => &STENCIL_LDR8,
            _ => return Some(Rejected(generic::UNSUPPORTED_SIZE)),
        },
        Opcode::Ldrb if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldrb => &STENCIL_LDR8,
        Opcode::Ldrh if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldrh => &STENCIL_LDR16,
        Opcode::Ldrsw if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldrsw => &STENCIL_LDRSW,
        Opcode::Ldrsh if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldrsh if !insn.sf => return Some(Rejected(reject::LDRSH_W_FORM)),
        Opcode::Ldrsh => &STENCIL_LDRSH,
        Opcode::Ldrsb if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldrsb if !insn.sf => return Some(Rejected(reject::LDRSB_W_FORM)),
        Opcode::Ldrsb => &STENCIL_LDRSB,

        // Stores — immediate offset only
        Opcode::Str if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Str => match insn.size {
            3 => &STENCIL_STR64,
            2 => &STENCIL_STR32,
            1 => &STENCIL_STR16,
            0 => &STENCIL_STR8,
            _ => return Some(Rejected(generic::UNSUPPORTED_SIZE)),
        },
        Opcode::Strb if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Strb => &STENCIL_STR8,
        Opcode::Strh if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Strh => &STENCIL_STR16,

        // Load/store pair — immediate offset only.
        // Note: insn.size for LDP/STP is the raw opc field, not element size.
        // Use insn.sf (set by decode_ldst_pair) to distinguish 32/64-bit.
        Opcode::Ldp if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        // LDPSW decodes as Ldp with sf=0 and the signedness in `signed_load`,
        // so it must be checked before the sf split -- dispatching on sf alone
        // sends it to the zero-extending LDP32 template (issue #678).
        Opcode::Ldp if insn.signed_load => &STENCIL_LDPSW,
        Opcode::Ldp => {
            if insn.sf {
                &STENCIL_LDP64
            } else {
                &STENCIL_LDP32
            }
        }
        Opcode::Stp if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Stp => {
            if insn.sf {
                &STENCIL_STP64
            } else {
                &STENCIL_STP32
            }
        }

        // Unscaled loads/stores
        Opcode::Ldur if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Ldur => match insn.size {
            3 => &STENCIL_LDUR64,
            2 => &STENCIL_LDUR32,
            _ => return Some(Rejected(generic::UNSUPPORTED_SIZE)),
        },
        Opcode::Stur if is_complex_addressing(insn) => {
            return Some(Rejected(generic::COMPLEX_ADDRESSING))
        }
        Opcode::Stur => match insn.size {
            3 => &STENCIL_STUR64,
            2 => &STENCIL_STUR32,
            _ => return Some(Rejected(generic::UNSUPPORTED_SIZE)),
        },

        // Branches
        Opcode::Tbz => &STENCIL_TBZ,
        Opcode::Tbnz => &STENCIL_TBNZ,
        Opcode::B => &STENCIL_B,
        Opcode::Bl => &STENCIL_BL,
        Opcode::Br => &STENCIL_BR,
        Opcode::Blr => &STENCIL_BLR,
        Opcode::Ret => &STENCIL_RET,
        Opcode::Cbz => &STENCIL_CBZ,
        Opcode::Cbnz => &STENCIL_CBNZ,
        Opcode::BCond => &STENCIL_BCOND,

        // System
        Opcode::Svc => &STENCIL_SVC,
        Opcode::Nop => &STENCIL_NOP,

        // Not supported yet
        _ => return Some(Rejected(generic::OPCODE_UNIMPLEMENTED)),
    };
    Some(Found(s))
}
