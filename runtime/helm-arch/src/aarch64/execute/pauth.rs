//! Pointer-authentication instructions: the PAC hints, PAC*/AUT*/XPAC*,
//! PACGA, the combined branches and LDRAA/LDRAB. Issue #295.
//!
//! What runs depends on what the vCPU's ID registers advertise
//! ([`PauthFeatures`]): with nothing, the hint forms are NOPs and the rest are
//! UNDEFINED; with an IMPLEMENTATION DEFINED algorithm, helm keeps its legacy
//! identity behaviour; with QARMA5 or QARMA3, the Arm ARM pseudocode.

use super::helpers::mem_fault_load;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::exception;
use crate::aarch64::insn::{Instruction, Opcode};
use crate::aarch64::pauth::{
    add_pac, add_pac_ga, auth, strip, PacException, PacKey, PauthFeatures, PauthImpl,
};
use helm_core::{AccessType, HartException, MemInterface};

/// ESR_ELx.IL: a 32-bit instruction.
const ESR_IL: u32 = 1 << 25;

fn bit(raw: u32, n: u32) -> bool {
    (raw >> n) & 1 != 0
}

fn take(a: &mut Aarch64ArchState, e: PacException) -> Result<bool, HartException> {
    exception::exception_entry(a, e.target_el, e.syndrome, 0);
    Ok(true)
}

fn undefined(a: &mut Aarch64ArchState) -> Result<bool, HartException> {
    let target_el = exception::route_sync_exception(a, exception::EC_UNKNOWN);
    exception::exception_entry(a, target_el, exception::EC_UNKNOWN | ESR_IL, 0);
    Ok(true)
}

/// Branch to `target` after an authentication, linking first when asked.
fn branch(a: &mut Aarch64ArchState, target: u64, link: bool) -> Result<bool, HartException> {
    if link {
        a.x[30] = a.pc.wrapping_add(4);
    }
    a.pc = target;
    Ok(true)
}

pub fn exec_pauth(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    mem: &mut dyn MemInterface,
) -> Result<bool, HartException> {
    let features = PauthFeatures::of(a);
    let raw = insn.raw;
    if insn.opcode == Opcode::Pacga {
        if features.generic == PauthImpl::None {
            return undefined(a);
        }
        let y = a.read_xsp(insn.rm);
        return match add_pac_ga(a, a.read_x(insn.rn), y) {
            Ok(v) => {
                a.write_x(insn.rd, v);
                Ok(false)
            }
            Err(e) => take(a, e),
        };
    }
    if features.addr == PauthImpl::None {
        // The hint-space forms are NOPs on a core without PAuth.
        return if insn.opcode == Opcode::PacHint {
            Ok(false)
        } else {
            undefined(a)
        };
    }

    match insn.opcode {
        Opcode::PacHint => exec_hint(raw, a),
        Opcode::PacReg | Opcode::PacRegZ | Opcode::AutReg | Opcode::AutRegZ => {
            // op2<1:0> = D:B; op2<2> = AUT; op2<3> = zero modifier.
            let op2 = (raw >> 10) & 0x3F;
            let key = PacKey::from_bits(bit(raw, 11), bit(raw, 10));
            let modifier = if op2 & 0b1000 != 0 {
                0
            } else {
                a.read_xsp(insn.rn)
            };
            let ptr = a.read_x(insn.rd);
            let r = if op2 & 0b100 != 0 {
                auth(a, ptr, modifier, key, false)
            } else {
                add_pac(a, ptr, modifier, key)
            };
            match r {
                Ok(v) => {
                    a.write_x(insn.rd, v);
                    Ok(false)
                }
                Err(e) => take(a, e),
            }
        }
        Opcode::Xpac => {
            let v = strip(a, a.read_x(insn.rd), bit(raw, 10));
            a.write_x(insn.rd, v);
            Ok(false)
        }
        Opcode::RetAut | Opcode::BrAut | Opcode::BlrAut | Opcode::BrAutZ | Opcode::BlrAutZ => {
            let key = PacKey::from_bits(false, bit(raw, 10));
            let (ptr, modifier) = match insn.opcode {
                Opcode::RetAut => (a.x[30], a.read_xsp(31)),
                Opcode::BrAutZ | Opcode::BlrAutZ => (a.read_x(insn.rn), 0),
                _ => (a.read_x(insn.rn), a.read_xsp(insn.rm)),
            };
            match auth(a, ptr, modifier, key, true) {
                Ok(target) => branch(
                    a,
                    target,
                    matches!(insn.opcode, Opcode::BlrAut | Opcode::BlrAutZ),
                ),
                Err(e) => take(a, e),
            }
        }
        Opcode::EretAut => {
            if a.current_el == 0 {
                return undefined(a);
            }
            let elr = match a.current_el {
                2 => a.elr_el2,
                3 => a.elr_el3,
                _ => a.elr_el1,
            };
            let key = PacKey::from_bits(false, bit(raw, 10));
            match auth(a, elr, a.read_xsp(31), key, true) {
                Ok(target) => {
                    exception::exception_return(a);
                    a.pc = target;
                    Ok(true)
                }
                Err(e) => take(a, e),
            }
        }
        Opcode::Ldra => {
            let key = PacKey::from_bits(true, bit(raw, 23));
            let base = a.read_xsp(insn.rn);
            let addr = match auth(a, base, 0, key, true) {
                Ok(v) => v.wrapping_add(insn.imm as u64),
                Err(e) => return take(a, e),
            };
            let val = mem
                .read(addr, 8, AccessType::Load)
                .map_err(|e| mem_fault_load(e, addr))?;
            a.write_x(insn.rd, val);
            if bit(raw, 11) {
                a.write_xsp(insn.rn, addr);
            }
            Ok(false)
        }
        _ => unreachable!("exec_pauth called for {:?}", insn.opcode),
    }
}

/// The hint-space forms, told apart by CRm:op2 (`raw<11:5>`).
fn exec_hint(raw: u32, a: &mut Aarch64ArchState) -> Result<bool, HartException> {
    let crm_op2 = (raw >> 5) & 0x7F;
    if crm_op2 == 0b0000_111 {
        // XPACLRI
        a.x[30] = strip(a, a.x[30], false);
        return Ok(false);
    }
    // CRm = 0001: the X17/X16 forms; CRm = 0011: the X30 forms, op2<0> picks
    // SP (1) or zero (0) as the modifier. op2<2> = AUT, op2<1> = key B.
    let op2 = crm_op2 & 0b111;
    let key = PacKey::from_bits(false, op2 & 0b010 != 0);
    let (reg, modifier) = match crm_op2 >> 3 {
        0b0001 => (17, a.x[16]),
        0b0011 if op2 & 1 != 0 => (30, a.read_xsp(31)),
        0b0011 => (30, 0),
        _ => return Ok(false),
    };
    let ptr = a.x[reg];
    let r = if op2 & 0b100 != 0 {
        auth(a, ptr, modifier, key, false)
    } else {
        add_pac(a, ptr, modifier, key)
    };
    match r {
        Ok(v) => {
            a.x[reg] = v;
            Ok(false)
        }
        Err(e) => take(a, e),
    }
}
