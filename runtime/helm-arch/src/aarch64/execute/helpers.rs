//! AArch64 execute — shared helper functions.
#![allow(dead_code, unused_imports)]
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::{AccessType, HartException, MemFault, MemInterface};
#[allow(unused_imports)]
use helm_diag::{sim_stub, sim_warn};

use super::fp_exc;
use super::fp_half;
use super::fp_nan::{
    convert_nan_d_to_s, convert_nan_s_to_d, fp_max, fp_max_num, process_nan, F32, F64,
};
use super::fp_round;

// ── Helpers: arithmetic ───────────────────────────────────────────────────────

#[inline]
#[allow(dead_code)]

/// Sign-extend an n-bit value to i64 for signed comparison.
pub(super) fn sext_mask(val: u64, bits: usize) -> i64 {
    let shift = 64 - bits;
    ((val as i64) << shift) >> shift
}
#[allow(dead_code)]
pub(super) fn add_overflow64(a: u64, b: u64, res: u64) -> bool {
    ((!(a ^ b)) & (a ^ res)) >> 63 != 0
}
#[inline]
#[allow(dead_code)]
#[allow(dead_code)]
pub(super) fn sub_overflow64(a: u64, b: u64, res: u64) -> bool {
    ((a ^ b) & (a ^ res)) >> 63 != 0
}
#[inline]
#[allow(dead_code)]
#[allow(dead_code)]
pub(super) fn add_overflow32(a: u32, b: u32, res: u32) -> bool {
    ((!(a ^ b)) & (a ^ res)) >> 31 != 0
}
#[inline]
#[allow(dead_code)]
#[allow(dead_code)]
pub(super) fn sub_overflow32(a: u32, b: u32, res: u32) -> bool {
    ((a ^ b) & (a ^ res)) >> 31 != 0
}

/// Add-with-carry: (a + b + cin) returning (result, carry, overflow).
/// Correctly handles 32-bit vs 64-bit arithmetic.
#[inline]
pub(super) fn awc(a: u64, b: u64, cin: bool, is64: bool) -> (u64, bool, bool) {
    if is64 {
        let (s1, c1) = a.overflowing_add(b);
        let (s2, c2) = s1.overflowing_add(cin as u64);
        let carry = c1 || c2;
        let ov = {
            let sa = (a >> 63) & 1;
            let sb = (b >> 63) & 1;
            let sr = (s2 >> 63) & 1;
            sa == sb && sa != sr
        };
        (s2, carry, ov)
    } else {
        let a = a as u32;
        let b = b as u32;
        let (s1, c1) = a.overflowing_add(b);
        let (s2, c2) = s1.overflowing_add(cin as u32);
        let carry = c1 || c2;
        let ov = {
            let sa = (a >> 31) & 1;
            let sb = (b >> 31) & 1;
            let sr = (s2 >> 31) & 1;
            sa == sb && sa != sr
        };
        (s2 as u64, carry, ov)
    }
}

/// Set NZCV flags from result, carry, overflow and width.
/// For 32-bit operations, checks bit 31 for N flag (not bit 63).
#[inline]
pub(super) fn set_flags(a: &mut Aarch64ArchState, r: u64, c: bool, v: bool, is64: bool) {
    let n = if is64 {
        r >> 63 != 0
    } else {
        (r >> 31) & 1 != 0
    };
    let z = if is64 { r == 0 } else { r & 0xFFFF_FFFF == 0 };
    a.set_nzcv(n, z, c, v);
}

#[inline]
pub(super) fn sign_extend(v: u64, size: usize) -> u64 {
    let shift = 64 - size * 8;
    ((v as i64) << shift >> shift) as u64
}

/// Sign-extend a value given width in *bits*.
#[inline]
pub(super) fn sign_extend_bits(v: u64, width: usize) -> u64 {
    if width == 0 || width >= 64 {
        return v;
    }
    let shift = 64 - width;
    ((v as i64) << shift >> shift) as u64
}

pub(super) fn apply_shift(val: u64, stype: u32, amt: u32, sf: bool) -> u64 {
    let amt = amt & if sf { 63 } else { 31 };
    if sf {
        match stype {
            0 => val << amt,
            1 => val >> amt,
            2 => ((val as i64) >> amt) as u64,
            3 => val.rotate_right(amt),
            _ => val,
        }
    } else {
        // 32-bit: operate on the lower 32 bits only
        let v = val as u32;
        match stype {
            0 => (v << amt) as u64,
            1 => (v >> amt) as u64,
            2 => ((v as i32) >> amt) as u32 as u64,
            3 => v.rotate_right(amt) as u64,
            _ => val,
        }
    }
}

// ── Helpers: binary ops ───────────────────────────────────────────────────────

/// Logical immediate: AND/ORR/EOR. Rn=31 means XZR (not SP). Rd=31 also XZR.
pub(super) fn binop_imm(a: &mut Aarch64ArchState, i: &Instruction, f: impl Fn(u64, u64) -> u64) {
    let src = a.read_x(i.rn);
    let res = f(src, i.imm as u64);
    let res = if i.sf { res } else { (res as u32) as u64 };
    a.write_xsp(i.rd, res);
}

/// Logical immediate with flag-setting (ANDS). Rn=31 means XZR. Rd=31 also XZR.
pub(super) fn binop_imm_ret(
    a: &mut Aarch64ArchState,
    i: &Instruction,
    f: impl Fn(u64, u64) -> u64,
) -> u64 {
    let src = a.read_x(i.rn);
    let res = f(src, i.imm as u64);
    if i.sf {
        a.write_x(i.rd, res);
    } else {
        a.write_x(i.rd, (res as u32) as u64);
    }
    res
}

pub(super) fn log_reg(
    a: &mut Aarch64ArchState,
    i: &Instruction,
    f: impl Fn(u64, u64) -> u64,
    setf: bool,
) -> u64 {
    let rn = a.read_x(i.rn);
    let rm = apply_shift(a.read_x(i.rm), i.shift_type, i.shift_amt, i.sf);
    let res = f(rn, rm);
    let res = if i.sf { res } else { (res as u32) as u64 };
    if setf {
        set_flags(a, res, false, false, i.sf);
    }
    res
}

/// Execute ADD/SUB (shifted register). Rd=31 and Rn=31 mean XZR, not SP.
pub(super) fn exec_addsub_reg(
    a: &mut Aarch64ArchState,
    i: &Instruction,
    src: u64,
    rm: u64,
) -> Result<(), HartException> {
    let is_sub = matches!(i.opcode, Opcode::SubReg | Opcode::SubsReg);
    let setf = matches!(i.opcode, Opcode::AddsReg | Opcode::SubsReg);
    let (res, c, v) = if is_sub {
        awc(src, !rm, true, i.sf) // a + NOT(b) + 1 = a - b
    } else {
        awc(src, rm, false, i.sf)
    };
    let res = if i.sf { res } else { (res as u32) as u64 };
    if setf {
        set_flags(a, res, c, v, i.sf);
    }
    // Shifted register variant: Rd=31 is XZR (write discarded), never SP.
    a.write_x(i.rd, res);
    Ok(())
}

// ── Helpers: bitfield ────────────────────────────────────────────────────────

pub(super) fn exec_sbfm(a: &mut Aarch64ArchState, i: &Instruction) {
    let immr = i.imm as u32;
    let imms = i.imm2 as u32;
    let esize = if i.sf { 64u32 } else { 32u32 };
    let src = if i.sf {
        a.read_x(i.rn)
    } else {
        a.read_x(i.rn) & 0xFFFF_FFFF
    };
    let val = if imms >= immr {
        // SBFX / ASR: extract bits [imms:immr] and sign-extend
        let width = imms - immr + 1;
        let extracted = (src >> immr) & (u64::MAX >> (64 - width));
        sign_extend_bits(extracted, width as usize)
    } else {
        // SXTB/SXTH/SXTW / shift-insert (imms < immr = left-shift case)
        // extract low (imms+1) bits, shift left by (esize - immr), then
        // sign-extend from the actual top bit of the inserted field.
        let width = imms + 1;
        let shift = esize - immr;
        let bits = src & (u64::MAX >> (64 - width));
        let shifted = bits << shift;
        sign_extend_bits(shifted, (width + shift) as usize)
    };
    let val = if i.sf { val } else { val & 0xFFFF_FFFF };
    a.write_x(i.rd, val);
}

pub(super) fn exec_ubfm(a: &mut Aarch64ArchState, i: &Instruction) {
    let immr = i.imm as u32;
    let imms = i.imm2 as u32;
    let esize = if i.sf { 64u32 } else { 32u32 };
    let src = if i.sf {
        a.read_x(i.rn)
    } else {
        a.read_x(i.rn) & 0xFFFF_FFFF
    };
    let val = if imms >= immr {
        // UBFX / LSR: extract bitfield [imms:immr]
        let width = imms - immr + 1;
        (src >> immr) & (u64::MAX >> (64 - width))
    } else {
        // LSL / zero-insert (imms < immr = left-shift case)
        // extract low (imms+1) bits, shift left by (esize - immr)
        let width = imms + 1;
        let bits = src & (u64::MAX >> (64 - width));
        bits << (esize - immr)
    };
    let val = if i.sf { val } else { val & 0xFFFF_FFFF };
    a.write_x(i.rd, val);
}

pub(super) fn exec_bfm(a: &mut Aarch64ArchState, i: &Instruction) {
    let immr = i.imm as u32;
    let imms = i.imm2 as u32;
    let regsize = if i.sf { 64u32 } else { 32 };
    let src = if i.sf {
        a.read_x(i.rn)
    } else {
        a.read_x(i.rn) & 0xFFFF_FFFF
    };
    let dst = if i.sf {
        a.read_x(i.rd)
    } else {
        a.read_x(i.rd) & 0xFFFF_FFFF
    };
    let width = if imms >= immr {
        imms - immr + 1
    } else {
        imms + 1
    };
    let mask = u64::MAX >> (64 - width);
    let extracted = if imms >= immr {
        (src >> immr) & mask
    } else {
        src & mask
    };
    let shift = if imms >= immr {
        0
    } else {
        (regsize - immr) & (regsize - 1)
    };
    let val = (dst & !(mask << shift)) | ((extracted & mask) << shift);
    let val = if i.sf { val } else { val & 0xFFFF_FFFF };
    a.write_x(i.rd, val);
}

// ── Helpers: load/store address ───────────────────────────────────────────────

pub(super) fn compute_ea(a: &Aarch64ArchState, base: u64, i: &Instruction) -> u64 {
    if i.extend_type != 0 || (i.rm != 0 && !i.post_index) {
        // Register offset
        let rm = a.read_x(i.rm);
        let ext = apply_extend(rm, i.extend_type, i.extend_amt);
        base.wrapping_add(ext)
    } else if i.post_index {
        base // effective address is base; writeback applies offset after
    } else {
        base.wrapping_add(i.imm as u64)
    }
}

pub(super) fn apply_extend(val: u64, etype: u32, amt: u32) -> u64 {
    let extended = match etype {
        0 => val & 0xFF,          // UXTB
        1 => val & 0xFFFF,        // UXTH
        2 => val & 0xFFFF_FFFF,   // UXTW / LSL
        3 => val,                 // UXTX / LSL64
        4 => (val as i8) as u64,  // SXTB
        5 => (val as i16) as u64, // SXTH
        6 => (val as i32) as u64, // SXTW
        7 => val,                 // SXTX
        _ => val,
    };
    extended << amt
}

pub(super) fn writeback_pre(a: &mut Aarch64ArchState, i: &Instruction, _base: u64, ea: u64) {
    if i.pre_index {
        a.write_xsp(i.rn, ea);
    }
}

pub(super) fn writeback_post(a: &mut Aarch64ArchState, i: &Instruction, ea: u64) {
    if i.post_index {
        let new_base = ea.wrapping_add(i.imm as u64);
        a.write_xsp(i.rn, new_base);
    }
}

pub(super) fn ldst_size(op: Opcode) -> (usize, bool) {
    match op {
        Opcode::Ldrb | Opcode::Strb | Opcode::Ldurb | Opcode::Sturb => (1, false),
        Opcode::Ldrsb | Opcode::Ldursb => (1, true),
        Opcode::Ldrh | Opcode::Strh | Opcode::Ldurh | Opcode::Sturh => (2, false),
        Opcode::Ldrsh | Opcode::Ldursh => (2, true),
        Opcode::Ldrsw | Opcode::Ldursw => (4, true),
        _ => (8, false),
    }
}

// ── Helpers: system registers ─────────────────────────────────────────────────

/// Decode a packed sysreg encoding into its op0:op1:CRn:CRm:op2 components.
pub(super) fn sysreg_name(encoded: u32) -> String {
    let op0 = (encoded >> 14) & 0x3;
    let op1 = (encoded >> 11) & 0x7;
    let crn = (encoded >> 7) & 0xF;
    let crm = (encoded >> 3) & 0xF;
    let op2 = encoded & 0x7;
    format!("s{op0}_{op1}_c{crn}_c{crm}_{op2}")
}

const HCR_E2H: u64 = 1 << 34;
const HCR_TVM: u64 = 1 << 26;
const HCR_TRVM: u64 = 1 << 30;

pub fn redirect_sysreg(a: &Aarch64ArchState, encoded: u32) -> u32 {
    if a.current_el != 2 || (a.hcr_el2 & HCR_E2H) == 0 {
        return encoded;
    }
    match encoded {
        0b11_000_0001_0000_000 => 0b11_100_0001_0000_000, // SCTLR_EL1 -> SCTLR_EL2
        0b11_000_0010_0000_010 => 0b11_100_0010_0000_010, // TCR_EL1 -> TCR_EL2
        0b11_000_0010_0000_000 => 0b11_100_0010_0000_000, // TTBR0_EL1 -> TTBR0_EL2
        0b11_000_0010_0000_001 => 0b11_100_0010_0000_001, // TTBR1_EL1 -> TTBR1_EL2
        0b11_000_1010_0010_000 => 0b11_100_1010_0010_000, // MAIR_EL1 -> MAIR_EL2
        0b11_000_1100_0000_000 => 0b11_100_1100_0000_000, // VBAR_EL1 -> VBAR_EL2
        0b11_000_1110_0001_000 => 0b11_100_1110_0001_000, // CNTKCTL_EL1 -> CNTHCTL_EL2
        0b11_000_0100_0000_001 => 0b11_100_0100_0000_001, // ELR_EL1 -> ELR_EL2
        0b11_000_0100_0000_000 => 0b11_100_0100_0000_000, // SPSR_EL1 -> SPSR_EL2
        0b11_000_0110_0000_000 => 0b11_100_0110_0000_000, // FAR_EL1 -> FAR_EL2
        0b11_000_0101_0010_000 => 0b11_100_0101_0010_000, // ESR_EL1 -> ESR_EL2
        0b11_000_0001_0000_010 => 0b11_100_0001_0001_010, // CPACR_EL1 -> CPTR_EL2
        0b11_000_1101_0000_001 => 0b11_100_1101_0000_001, // CONTEXTIDR_EL1 -> CONTEXTIDR_EL2
        _ => encoded,
    }
}

/// Whether an EL1 access to a virtual-memory control register traps to EL2:
/// HCR_EL2.TVM traps writes (MSR), HCR_EL2.TRVM traps reads (MRS).
pub fn should_tvm_trap(a: &Aarch64ArchState, encoded: u32, is_write: bool) -> bool {
    let trap_bit = if is_write { HCR_TVM } else { HCR_TRVM };
    a.current_el == 1
        && (a.hcr_el2 & trap_bit) != 0
        && matches!(
            encoded,
            0b11_000_0001_0000_000 // SCTLR_EL1
                | 0b11_000_0010_0000_000 // TTBR0_EL1
                | 0b11_000_0010_0000_001 // TTBR1_EL1
                | 0b11_000_0010_0000_010 // TCR_EL1
                | 0b11_000_0101_0001_000 // AFSR0_EL1
                | 0b11_000_0101_0001_001 // AFSR1_EL1
                | 0b11_000_0101_0010_000 // ESR_EL1
                | 0b11_000_0110_0000_000 // FAR_EL1
                | 0b11_000_1010_0010_000 // MAIR_EL1
                | 0b11_000_1010_0011_000 // AMAIR_EL1
                | 0b11_000_1101_0000_001 // CONTEXTIDR_EL1
        )
}

/// True when `encoded` names a register of a higher EL than the current one
/// (op1=6 is EL3, op1=4 is EL2), so the access is UNDEFINED (ARM DDI 0487).
pub fn sysreg_access_undefs_on_privilege(a: &Aarch64ArchState, encoded: u32) -> bool {
    let op1 = (encoded >> 11) & 0x7;
    (op1 == 0b110 && a.current_el < 3) || (op1 == 0b100 && a.current_el < 2)
}

pub fn read_sysreg(a: &mut Aarch64ArchState, encoded: u32) -> u64 {
    // Decode: [15:14]=op0, [13:11]=op1, [10:7]=CRn, [6:3]=CRm, [2:0]=op2
    //
    // Privilege checks (ARM DDI 0487):
    //   op1=6 (0b110) → EL3 register; trap if current_el < 3
    //   op1=4 (0b100) → EL2 register; trap if current_el < 2
    if sysreg_access_undefs_on_privilege(a, encoded) {
        crate::aarch64::exception::inject_undefined(a);
        return 0;
    }
    // Common system registers in SE mode:
    match encoded {
        // TPIDR_EL0
        0b11_011_1101_0000_010 => a.tpidr_el0,
        // TPIDRRO_EL0
        0b11_011_1101_0000_011 => a.tpidrro_el0,
        // NZCV
        0b11_011_0100_0010_000 => a.nzcv as u64,
        // FPCR
        0b11_011_0100_0100_000 => a.fpcr as u64,
        // FPSR
        0b11_011_0100_0100_001 => a.fpsr as u64,
        // CTR_EL0 (cache type register)
        0b11_011_0000_0000_001 => 0x8444_C004,
        // DCZID_EL0
        // Match ../helm.git: 64-byte DC ZVA block, not prohibited.
        0b11_011_0000_0000_111 => 0x0000_0004,
        // CNTVCT_EL0
       0b11_011_1110_0000_010 => a.cntvct_el0,
       // CNTFRQ_EL0
       0b11_011_1110_0000_000 => a.cntfrq_el0,
        // CNTPCT_EL0 (3, 3, 14, 0, 1) — physical counter: same tick source as CNTVCT.
        // Without this, Linux programs CNTP_CVAL = 0 + period on every tick,
        // causing an immediate re-fire storm once fs.tick > period.
        0b11_011_1110_0000_001 => a.cntvct_el0,
       // MIDR_EL1
        // At EL1 it reads as VPIDR_EL2, which a hypervisor sets for its guest.
        0b11_000_0000_0000_000 if a.current_el == 1 => a.vpidr_el2.unwrap_or(a.midr_el1),
        0b11_000_0000_0000_000 => a.midr_el1,
        // MPIDR_EL1
        0b11_000_0000_0000_101 if a.current_el == 1 => a.vmpidr_el2.unwrap_or(a.mpidr_el1),
        0b11_000_0000_0000_101 => a.mpidr_el1,
        // VPIDR_EL2 (3, 4, 0, 0, 0)
        0b11_100_0000_0000_000 => a.vpidr_el2.unwrap_or(a.midr_el1),
        // VMPIDR_EL2 (3, 4, 0, 0, 5)
        0b11_100_0000_0000_101 => a.vmpidr_el2.unwrap_or(a.mpidr_el1),
        // ID_AA64PFR0_EL1
        0b11_000_0000_0100_000 => a.id_aa64pfr0_el1,
        // ID_AA64ISAR0_EL1
        0b11_000_0000_0110_000 => a.id_aa64isar0_el1,
        // ID_AA64MMFR0_EL1
        0b11_000_0000_0111_000 => a.id_aa64mmfr0_el1,
        // SCTLR_EL1
        0b11_000_0001_0000_000 => a.sctlr_el1,
        // VBAR_EL1 (3, 0, 12, 0, 0)
        0b11_000_1100_0000_000 => a.vbar_el1,
        // ELR_EL1 (3, 0, 4, 0, 1)
        0b11_000_0100_0000_001 => a.elr_el1,
        // SPSR_EL1 (3, 0, 4, 0, 0)
        0b11_000_0100_0000_000 => a.spsr_el1 as u64,
        // ESR_EL1 (3, 0, 5, 2, 0)
        0b11_000_0101_0010_000 => a.esr_el1 as u64,
        // FAR_EL1 (3, 0, 6, 0, 0)
        0b11_000_0110_0000_000 => a.far_el1,
        // SP_EL0 (3, 0, 4, 1, 0) -- reads the EL0 stack pointer from EL1
        0b11_000_0100_0001_000 => a.sp,
        // CPACR_EL1 (3, 0, 1, 0, 2)
        0b11_000_0001_0000_010 => a.cpacr_el1,
        // TPIDR_EL1 (3, 0, 13, 0, 4)
        0b11_000_1101_0000_100 => a.tpidr_el1,
        // CONTEXTIDR_EL1 (3, 0, 13, 0, 1)
        0b11_000_1101_0000_001 => a.contextidr_el1,
        // TCR_EL1 (3, 0, 2, 0, 2)
        0b11_000_0010_0000_010 => a.tcr_el1,
        // TTBR0_EL1 (3, 0, 2, 0, 0)
        0b11_000_0010_0000_000 => a.ttbr0_el1,
        // TTBR1_EL1 (3, 0, 2, 0, 1)
        0b11_000_0010_0000_001 => a.ttbr1_el1,
        // MAIR_EL1 (3, 0, 10, 2, 0)
        0b11_000_1010_0010_000 => a.mair_el1,
        // HCR_EL2
        0b11_100_0001_0001_000 => a.hcr_el2,
        // MDCR_EL2
        0b11_100_0001_0001_001 => a.mdcr_el2,
        // CPTR_EL2
        0b11_100_0001_0001_010 => a.cptr_el2,
        // HSTR_EL2
        0b11_100_0001_0001_011 => a.hstr_el2,
        // SCTLR_EL2
        0b11_100_0001_0000_000 => a.sctlr_el2,
        // TCR_EL2
        0b11_100_0010_0000_010 => a.tcr_el2,
        // TTBR0_EL2
        0b11_100_0010_0000_000 => a.ttbr0_el2,
        // TTBR1_EL2
        0b11_100_0010_0000_001 => a.ttbr1_el2,
        // VTTBR_EL2
        0b11_100_0010_0001_000 => a.vttbr_el2,
        // VTCR_EL2
        0b11_100_0010_0001_010 => a.vtcr_el2,
        // MAIR_EL2
        0b11_100_1010_0010_000 => a.mair_el2,
        // VBAR_EL2
        0b11_100_1100_0000_000 => a.vbar_el2,
        // ELR_EL2
        0b11_100_0100_0000_001 => a.elr_el2,
        // SPSR_EL2
        0b11_100_0100_0000_000 => a.spsr_el2 as u64,
        // ESR_EL2
        0b11_100_0101_0010_000 => a.esr_el2 as u64,
        // FAR_EL2
        0b11_100_0110_0000_000 => a.far_el2,
        // HPFAR_EL2
        0b11_100_0110_0000_100 => a.hpfar_el2,
        // SP_EL1 (op0=3, op1=4, CRn=4, CRm=1, op2=0)
        // ARM ARM DDI0487: SP_EL1 is read via op1=4 from EL2/EL3.
        0b11_100_0100_0001_000 => a.sp_el1,
        // SP_EL2 (op0=3, op1=6, CRn=4, CRm=1, op2=0)
        // ARM ARM DDI0487: SP_EL2 is read via op1=6 from EL3.
        0b11_110_0100_0001_000 => a.sp_el2,
        // SCR_EL3
        0b11_110_0001_0001_000 => a.scr_el3,
        // SCTLR_EL3
        0b11_110_0001_0000_000 => a.sctlr_el3,
        // TCR_EL3
        0b11_110_0010_0000_010 => a.tcr_el3,
        // TTBR0_EL3
        0b11_110_0010_0000_000 => a.ttbr0_el3,
        // MAIR_EL3
        0b11_110_1010_0010_000 => a.mair_el3,
        // VBAR_EL3
        0b11_110_1100_0000_000 => a.vbar_el3,
        // ELR_EL3
        0b11_110_0100_0000_001 => a.elr_el3,
        // SPSR_EL3
        0b11_110_0100_0000_000 => a.spsr_el3 as u64,
        // ESR_EL3
        0b11_110_0101_0010_000 => a.esr_el3 as u64,
        // FAR_EL3
        0b11_110_0110_0000_000 => a.far_el3,
        // (SP_EL3 has no architectural MRS/MSR encoding; the EL3
        //  stack is reached only via X31 with SPSel=1.)
        // DAIF (3, 3, 4, 2, 1)
        0b11_011_0100_0010_001 => (a.daif as u64) << 6,
        // DIT (3, 3, 4, 2, 5): PSTATE.DIT in bit 24 (FEAT_DIT, #315)
        0b11_011_0100_0010_101 => u64::from(a.dit) << 24,
        // SSBS (3, 3, 4, 2, 6): PSTATE.SSBS in bit 12 (FEAT_SSBS, #361)
        0b11_011_0100_0010_110 => u64::from(a.ssbs) << 12,
        // CurrentEL (3, 0, 4, 2, 2)
        0b11_000_0100_0010_010 => (a.current_el as u64) << 2,
        // PAR_EL1 (3, 0, 7, 4, 0)
        0b11_000_0111_0100_000 => a.par_el1,
        // AMAIR_EL1 (3, 0, 10, 3, 0)
        0b11_000_1010_0011_000 => a.amair_el1,
        // AFSR0/AFSR1 at EL1 (3, 0, 5, 1, 0/1), EL2 (3, 4, ...), EL3 (3, 6, ...).
        // IMPLEMENTATION DEFINED; modelled RAZ/WI as Cortex-A57 makes them
        // RES0. No state, so nothing to checkpoint. Issue #93.
        0b11_000_0101_0001_000
        | 0b11_000_0101_0001_001
        | 0b11_100_0101_0001_000
        | 0b11_100_0101_0001_001
        | 0b11_110_0101_0001_000
        | 0b11_110_0101_0001_001 => 0,
        // MDSCR_EL1 (2, 0, 0, 2, 2) - note op0=2
        0b10_000_0000_0010_010 => a.mdscr_el1 as u64,
        // CNTKCTL_EL1 (3, 0, 14, 1, 0)
        0b11_000_1110_0001_000 => a.cntkctl_el1 as u64,
        // CNTHCTL_EL2 (3, 4, 14, 1, 0)
        0b11_100_1110_0001_000 => a.cnthctl_el2,
        // CNTHP_CTL_EL2 (3, 4, 14, 2, 1)
        0b11_100_1110_0010_001 => a.cnthp_ctl_el2 as u64,
        // CNTHP_CVAL_EL2 (3, 4, 14, 2, 2)
        0b11_100_1110_0010_010 => a.cnthp_cval_el2,
        // CNTHP_TVAL_EL2 (3, 4, 14, 2, 0)
        0b11_100_1110_0010_000 => {
            (a.cnthp_cval_el2.wrapping_sub(a.cntvct_el0) as i32) as i64 as u64
        }
        // CNTVOFF_EL2 (3, 4, 14, 0, 3)
        0b11_100_1110_0000_011 => a.cntvoff_el2,
        // CNTP_CTL_EL0 (3, 3, 14, 2, 1)
       0b11_011_1110_0010_001 => a.cntp_ctl_el0 as u64,
       // CNTP_CVAL_EL0 (3, 3, 14, 2, 2)
       0b11_011_1110_0010_010 => a.cntp_cval_el0,
       // CNTV_CTL_EL0 (3, 3, 14, 3, 1)
       0b11_011_1110_0011_001 => a.cntv_ctl_el0 as u64,
       // CNTV_CVAL_EL0 (3, 3, 14, 3, 2)
       0b11_011_1110_0011_010 => a.cntv_cval_el0,
        // CNTP_TVAL_EL0 (3, 3, 14, 2, 0): read = (i32)(CVAL - CNTPCT) sign-extended
        0b11_011_1110_0010_000 => (a.cntp_cval_el0.wrapping_sub(a.cntvct_el0) as i32) as i64 as u64,
        // CNTV_TVAL_EL0 (3, 3, 14, 3, 0): read = (i32)(CVAL - CNTVCT) sign-extended
        0b11_011_1110_0011_000 => (a.cntv_cval_el0.wrapping_sub(a.cntvct_el0) as i32) as i64 as u64,
        // ID_AA64MMFR1_EL1 (3, 0, 0, 7, 1)
        0b11_000_0000_0111_001 => a.id_aa64mmfr1_el1,
        // ID_AA64ISAR1_EL1 (3, 0, 0, 6, 1)
        0b11_000_0000_0110_001 => a.id_aa64isar1_el1,
        // ID_AA64PFR1_EL1 (3, 0, 0, 4, 1)
        0b11_000_0000_0100_001 => a.id_aa64pfr1_el1,
        // PMCR_EL0 (3, 3, 9, 12, 0) -- performance monitors control (stub)
        0b11_011_1001_1100_000 => 0,
        // PMCCNTR_EL0 (3, 3, 9, 13, 0) -- cycle counter (stub)
        0b11_011_1001_1101_000 => 0,
        // PMCNTENSET_EL0 (3, 3, 9, 12, 1) -- counter enable set (stub)
        0b11_011_1001_1100_001 => 0,
        // PMUSERENR_EL0 (3, 3, 9, 14, 0) -- PMU user enable (stub)
        0b11_011_1001_1110_000 => 0,
        // OSDLR_EL1 (2, 0, 1, 3, 4)
        0b10_000_0001_0011_100 => 0,
        // OSLAR_EL1 (2, 0, 1, 0, 4)
        0b10_000_0001_0000_100 => 0,
        // OSLSR_EL1 (2, 0, 1, 1, 4)
        0b10_000_0001_0001_100 => 0,
        // ID_AA64DFR0_EL1 (3, 0, 0, 5, 0)
        0b11_000_0000_0101_000 => 0,
        // REVIDR_EL1 (3, 0, 0, 0, 6)
        0b11_000_0000_0000_110 => 0,
        // ID_AA64AFR0_EL1 (3, 0, 0, 5, 4)
        0b11_000_0000_0101_100 => 0,
        // ID_AA64MMFR2_EL1 (3, 0, 0, 7, 2)
        0b11_000_0000_0111_010 => 0,
        // ID_AA64MMFR3_EL1 (3, 0, 0, 7, 3)
        0b11_000_0000_0111_011 => 0,
        // ID_AA64MMFR4_EL1 (3, 0, 0, 7, 4)
        0b11_000_0000_0111_100 => 0,
        // ID_AA64ISAR2_EL1 (3, 0, 0, 6, 2)
        0b11_000_0000_0110_010 => a.id_aa64isar2_el1,
        // ── Pointer Authentication keys (ARMv8.3-PAuth) ─────────────────
        // APIAKey (3,0,2,1,0/1)
        0b11_000_0010_0001_000 => a.apia_key[0],
        0b11_000_0010_0001_001 => a.apia_key[1],
        // APIBKey (3,0,2,1,2/3)
        0b11_000_0010_0001_010 => a.apib_key[0],
        0b11_000_0010_0001_011 => a.apib_key[1],
        // APDAKey (3,0,2,2,0/1)
        0b11_000_0010_0010_000 => a.apda_key[0],
        0b11_000_0010_0010_001 => a.apda_key[1],
        // APDBKey (3,0,2,2,2/3)
        0b11_000_0010_0010_010 => a.apdb_key[0],
        0b11_000_0010_0010_011 => a.apdb_key[1],
        // APGAKey (3,0,2,3,0/1)
        0b11_000_0010_0011_000 => a.apga_key[0],
        0b11_000_0010_0011_001 => a.apga_key[1],
        // AIDR_EL1 (3,1,0,0,7) -- implementation defined, return 0
        0b11_001_0000_0000_111 => 0,
        // ── GICv3 Hypervisor / Virtual interface (ICH_*) ────────────────
        // ICH_AP0R0_EL2 .. ICH_AP0R3_EL2 (3,4,12,8,0..3)
        0b11_100_1100_1000_000 => a.ich_ap0r_el2[0] as u64,
        0b11_100_1100_1000_001 => a.ich_ap0r_el2[1] as u64,
        0b11_100_1100_1000_010 => a.ich_ap0r_el2[2] as u64,
        0b11_100_1100_1000_011 => a.ich_ap0r_el2[3] as u64,
        // ICH_AP1R0_EL2 .. ICH_AP1R3_EL2 (3,4,12,9,0..3)
        0b11_100_1100_1001_000 => a.ich_ap1r_el2[0] as u64,
        0b11_100_1100_1001_001 => a.ich_ap1r_el2[1] as u64,
        0b11_100_1100_1001_010 => a.ich_ap1r_el2[2] as u64,
        0b11_100_1100_1001_011 => a.ich_ap1r_el2[3] as u64,
        // ICH_HCR_EL2 (3,4,12,11,0)
        0b11_100_1100_1011_000 => a.ich_hcr_el2,
        // ICH_VTR_EL2 (3,4,12,11,1) -- read-only feature register.
        // We model 16 List Registers, 5-bit priority/preemption fields,
        // 16-bit interrupt IDs, and report A3V=1 (Aff3 valid for SGIs).
        0b11_100_1100_1011_001 => 0x9020_000Fu64,
        // ICH_MISR_EL2 (3,4,12,11,2) -- maintenance interrupt status.
        // Derived live from ICH_HCR_EL2 / ICH_VMCR_EL2 / ICH_LR_EL2[*]; see
        // [`crate::aarch64::vgic::derive_ich_misr_el2`] for the field layout
        // each bit corresponds to.
        0b11_100_1100_1011_010 => crate::aarch64::vgic::derive_ich_misr_el2(a),
        // ICH_EISR_EL2 (3,4,12,11,3) -- EOIed list register status. One bit
        // per LR; bit i is set when LR_i requests an EOI maintenance
        // interrupt (HW=0, EOI=1, State=Invalid).
        0b11_100_1100_1011_011 => crate::aarch64::vgic::derive_ich_eisr_el2(a),
        // ICH_ELRSR_EL2 (3,4,12,11,5) -- empty list register status.
        // Bit `i` set when LR_i has `State==Invalid`.
        0b11_100_1100_1011_101 => crate::aarch64::vgic::derive_ich_elrsr_el2(a),
        // ICH_VMCR_EL2 (3,4,12,11,7)
        0b11_100_1100_1011_111 => a.ich_vmcr_el2,
        // ICH_LR0..7_EL2 (3,4,12,12,0..7)
        0b11_100_1100_1100_000 => a.ich_lr_el2[0],
        0b11_100_1100_1100_001 => a.ich_lr_el2[1],
        0b11_100_1100_1100_010 => a.ich_lr_el2[2],
        0b11_100_1100_1100_011 => a.ich_lr_el2[3],
        0b11_100_1100_1100_100 => a.ich_lr_el2[4],
        0b11_100_1100_1100_101 => a.ich_lr_el2[5],
        0b11_100_1100_1100_110 => a.ich_lr_el2[6],
        0b11_100_1100_1100_111 => a.ich_lr_el2[7],
        // ICH_LR8..15_EL2 (3,4,12,13,0..7)
        0b11_100_1100_1101_000 => a.ich_lr_el2[8],
        0b11_100_1100_1101_001 => a.ich_lr_el2[9],
        0b11_100_1100_1101_010 => a.ich_lr_el2[10],
        0b11_100_1100_1101_011 => a.ich_lr_el2[11],
        0b11_100_1100_1101_100 => a.ich_lr_el2[12],
        0b11_100_1100_1101_101 => a.ich_lr_el2[13],
        0b11_100_1100_1101_110 => a.ich_lr_el2[14],
        0b11_100_1100_1101_111 => a.ich_lr_el2[15],
        // ICV_* mapped through EL1 when HCR_EL2.IMO/FMO:
        // (3,0,12,8,4..7) -- the kernel writes these on secondary CPU init
        0b11_000_1100_1000_100 => 0,
        0b11_000_1100_1000_101 => 0,
        0b11_000_1100_1000_110 => 0,
        0b11_000_1100_1000_111 => 0,
        // Legacy AArch32 ID registers -- read as zero on AArch64-only CPUs
        0b11_000_0000_0001_000  // ID_PFR0_EL1
        | 0b11_000_0000_0001_001 // ID_PFR1_EL1
        | 0b11_000_0000_0001_010 // ID_PFR2_EL1
        | 0b11_000_0000_0001_011 // ID_DFR0_EL1
        | 0b11_000_0000_0001_111 // ID_AFR0_EL1
        | 0b11_000_0000_0001_100 // ID_MMFR0_EL1
        | 0b11_000_0000_0001_101 // ID_MMFR1_EL1
        | 0b11_000_0000_0001_110 // ID_MMFR2_EL1
        | 0b11_000_0000_0010_110 // ID_MMFR4_EL1
        | 0b11_000_0000_0010_000 // ID_ISAR0_EL1
        | 0b11_000_0000_0010_001 // ID_ISAR1_EL1
        | 0b11_000_0000_0010_010 // ID_ISAR2_EL1
        | 0b11_000_0000_0010_011 // ID_ISAR3_EL1
        | 0b11_000_0000_0010_100 // ID_ISAR4_EL1
        | 0b11_000_0000_0010_101 // ID_ISAR5_EL1
        | 0b11_000_0000_0010_111 // ID_ISAR6_EL1
            => 0,
        // ── ARMv8.x newer ID registers (all 0 = feature not present) ──────
        // ID_AA64PFR2_EL1  (3, 0, 0, 4, 2) — ARMv8.9 processor features
        0b11_000_0000_0100_010 => 0,
        // ID_AA64ZFR0_EL1  (3, 0, 0, 4, 4) — SVE feature register (no SVE)
        0b11_000_0000_0100_100 => 0,
        // ID_AA64SMFR0_EL1 (3, 0, 0, 4, 5) — SME feature register (no SME)
        0b11_000_0000_0100_101 => 0,
        // ID_AA64FPFR0_EL1 (3, 0, 0, 4, 7) — FP feature register (ARMv8.9+)
        0b11_000_0000_0100_111 => 0,
        // ID_AA64DFR1_EL1  (3, 0, 0, 5, 1) — debug features register 1
        0b11_000_0000_0101_001 => 0,
        // ID_AA64ISAR3_EL1 (3, 0, 0, 6, 3) — ISA features register 3 (ARMv8.9+)
        0b11_000_0000_0110_011 => 0,
        // ── GICv3 ICC_* system registers ───────────────────────────────────
        // When ID_AA64PFR0_EL1.GIC=0 (no GICv3 sysreg interface), the kernel
        // probes ICC_SRE_EL1 early: if SRE reads back 1 despite PFR0.GIC=0,
        // the kernel warns "GICv3 system registers enabled, broken firmware!".
        // Return 0 for ICC_SRE so the kernel falls back to MMIO GICv2.
        // ICC_SRE_EL1 (3, 0, 12, 12, 5): SRE=0 — sysreg interface disabled
        0b11_000_1100_1100_101 => 0,
        // ICC_SRE_EL2 (3, 4, 12,  9, 5)
        0b11_100_1100_1001_101 => 0,
        // ICC_SRE_EL3 (3, 6, 12, 12, 5)
        0b11_110_1100_1100_101 => 0,
        // ICC_CTLR_EL1 (3, 0, 12, 12, 4)
        0b11_000_1100_1100_100 => 0,
        // ICC_PMR_EL1  (3, 0,  4,  6, 0)
        0b11_000_0100_0110_000 => 0xFF,
        // ICC_IAR1_EL1 (3, 0, 12, 12, 0): spurious (no GICv3 wired)
        0b11_000_1100_1100_000 => 1023,
        // ICC_HPPIR1_EL1 (3, 0, 12, 12, 2): spurious
        0b11_000_1100_1100_010 => 1023,
        // ICC_BPR1_EL1   (3, 0, 12, 12, 3)
        0b11_000_1100_1100_011 => 0,
        // ICC_RPR_EL1    (3, 0, 12, 11, 3): idle priority
        0b11_000_1100_1011_011 => 0xFF,
        // ICC_IGRPEN0_EL1 (3, 0, 12, 12, 6)
        0b11_000_1100_1100_110 => 0,
        // ICC_IGRPEN1_EL1 (3, 0, 12, 12, 7)
        0b11_000_1100_1100_111 => 0,
        // ICC_IGRPEN1_EL3 (3, 6, 12, 12, 7)
        0b11_110_1100_1100_111 => 0,
        // ICC_AP1R0..3_EL1 (3, 0, 12, 9, 0..3)
        0b11_000_1100_1001_000 => 0,
        0b11_000_1100_1001_001 => 0,
        0b11_000_1100_1001_010 => 0,
        0b11_000_1100_1001_011 => 0,
        // CLIDR_EL1 (3, 1, 0, 0, 1) -- cache level ID
        0b11_001_0000_0000_001 => 0x0000_0000_0A00_0023, // L1 I+D, L2 unified
        // CCSIDR_EL1 (3, 1, 0, 0, 0) -- cache size ID
        0b11_001_0000_0000_000 => 0x7000_01FE, // 32KB, 64B line
        // CSSELR_EL1 (3, 2, 0, 0, 0) -- cache size selection
        0b11_010_0000_0000_000 => 0,
        // Unknown — always visible; unimplemented sysreg stubs logged as STUB level.
        _ => {
            sim_stub!(component="aarch64-sysreg", pc=a.pc,
                "MRS from unimplemented sysreg {} (enc={encoded:#06x}) -> 0",
                sysreg_name(encoded));
            0
        }
    }
}

pub fn write_sysreg(a: &mut Aarch64ArchState, encoded: u32, val: u64) {
    // ICH_HCR_EL2 and ICH_VMCR_EL2 (CRm 11), ICH_LR<n>_EL2 (CRm 12 and 13).
    if matches!(encoded >> 3, 0b11_100_1100_1011..=0b11_100_1100_1101) {
        a.vgic_written = true;
    }
    // Privilege checks (ARM DDI 0487):
    //   op1=6 (0b110) → EL3 register; trap if current_el < 3
    //   op1=4 (0b100) → EL2 register; trap if current_el < 2
    let op1 = (encoded >> 11) & 0x7;
    if op1 == 0b110 && a.current_el < 3 {
        crate::aarch64::exception::inject_undefined(a);
        return;
    }
    if op1 == 0b100 && a.current_el < 2 {
        crate::aarch64::exception::inject_undefined(a);
        return;
    }
    match encoded {
        // TPIDR_EL0
        0b11_011_1101_0000_010 => a.tpidr_el0 = val,
        // NZCV
        0b11_011_0100_0010_000 => a.nzcv = val as u32,
        // FPCR
        0b11_011_0100_0100_000 => {
            // Keep only AHP, DN, FZ and RMode (bits 26:22). helm has no FP
            // exception trapping (IOE..IXE, IDE are RAZ/WI) and does not
            // advertise FEAT_FP16 (ID_AA64PFR0_EL1.FP = 0), so FZ16 and the
            // rest read as zero. Issue #185.
            a.fpcr = val as u32 & 0x07c0_0000;
        }
        // FPSR
        0b11_011_0100_0100_001 => a.fpsr = val as u32,
        // SCTLR_EL1 — MMU enable/disable; flush TLB to avoid stale entries.
        0b11_000_0001_0000_000 => { a.sctlr_el1 = val; a.tlb_flush_pending = true; }
        // TCR_EL1 — address-space sizes / granule change; invalidates all entries.
        0b11_000_0010_0000_010 => { a.tcr_el1 = val; a.tlb_flush_pending = true; }
        // TTBR0_EL1 — new user page tables (context switch or early boot setup).
        0b11_000_0010_0000_000 => { a.ttbr0_el1 = val; a.tlb_flush_pending = true; }
        // TTBR1_EL1 — new kernel page tables; must flush to avoid stale mappings.
        0b11_000_0010_0000_001 => { a.ttbr1_el1 = val; a.tlb_flush_pending = true; }
        // VBAR_EL1
        0b11_000_1100_0000_000 => a.vbar_el1 = val,
        // MAIR_EL1
        0b11_000_1010_0010_000 => a.mair_el1 = val,
        // HCR_EL2
        0b11_100_0001_0001_000 => a.hcr_el2 = val,
        // MDCR_EL2
        0b11_100_0001_0001_001 => a.mdcr_el2 = val,
        // CPTR_EL2
        0b11_100_0001_0001_010 => a.cptr_el2 = val,
        // HSTR_EL2
        0b11_100_0001_0001_011 => a.hstr_el2 = val,
        // SCTLR_EL2
        0b11_100_0001_0000_000 => { a.sctlr_el2 = val; a.tlb_flush_pending = true; }
        // TCR_EL2
        0b11_100_0010_0000_010 => { a.tcr_el2 = val; a.tlb_flush_pending = true; }
        // TTBR0_EL2
        0b11_100_0010_0000_000 => { a.ttbr0_el2 = val; a.tlb_flush_pending = true; }
        // TTBR1_EL2
        0b11_100_0010_0000_001 => { a.ttbr1_el2 = val; a.tlb_flush_pending = true; }
        // VTTBR_EL2
        0b11_100_0010_0001_000 => { a.vttbr_el2 = val; a.tlb_flush_pending = true; }
        // VPIDR_EL2 / VMPIDR_EL2
        0b11_100_0000_0000_000 => a.vpidr_el2 = Some(val),
        0b11_100_0000_0000_101 => a.vmpidr_el2 = Some(val),
        // VTCR_EL2
        0b11_100_0010_0001_010 => { a.vtcr_el2 = val; a.tlb_flush_pending = true; }
        // MAIR_EL2
        0b11_100_1010_0010_000 => a.mair_el2 = val,
        // VBAR_EL2
        0b11_100_1100_0000_000 => a.vbar_el2 = val,
        // ELR_EL2
        0b11_100_0100_0000_001 => a.elr_el2 = val,
        // SPSR_EL2
        0b11_100_0100_0000_000 => a.spsr_el2 = val as u32,
        // ESR_EL2
        0b11_100_0101_0010_000 => a.esr_el2 = val as u32,
        // FAR_EL2
        0b11_100_0110_0000_000 => a.far_el2 = val,
        // HPFAR_EL2
        0b11_100_0110_0000_100 => a.hpfar_el2 = val,
        // SP_EL1 (op0=3, op1=4, CRn=4, CRm=1, op2=0)
        // ARM ARM DDI0487: SP_EL1 is written via op1=4 from EL2/EL3.
        0b11_100_0100_0001_000 => a.sp_el1 = val,
        // SP_EL2 (op0=3, op1=6, CRn=4, CRm=1, op2=0)
        // ARM ARM DDI0487: SP_EL2 is written via op1=6 from EL3.
        0b11_110_0100_0001_000 => a.sp_el2 = val,
        // SCR_EL3
        0b11_110_0001_0001_000 => a.scr_el3 = val,
        // SCTLR_EL3
        0b11_110_0001_0000_000 => { a.sctlr_el3 = val; a.tlb_flush_pending = true; }
        // TCR_EL3
        0b11_110_0010_0000_010 => { a.tcr_el3 = val; a.tlb_flush_pending = true; }
        // TTBR0_EL3
        0b11_110_0010_0000_000 => { a.ttbr0_el3 = val; a.tlb_flush_pending = true; }
        // MAIR_EL3
        0b11_110_1010_0010_000 => a.mair_el3 = val,
        // VBAR_EL3
        0b11_110_1100_0000_000 => a.vbar_el3 = val,
        // ELR_EL3
        0b11_110_0100_0000_001 => a.elr_el3 = val,
        // SPSR_EL3
        0b11_110_0100_0000_000 => a.spsr_el3 = val as u32,
        // ESR_EL3
        0b11_110_0101_0010_000 => a.esr_el3 = val as u32,
        // FAR_EL3
        0b11_110_0110_0000_000 => a.far_el3 = val,
        // (SP_EL3 has no architectural MRS/MSR encoding; the EL3
        //  stack is reached only via X31 with SPSel=1.)
        // ELR_EL1
        0b11_000_0100_0000_001 => a.elr_el1 = val,
        // SPSR_EL1
        0b11_000_0100_0000_000 => a.spsr_el1 = val as u32,
        // ESR_EL1
        0b11_000_0101_0010_000 => a.esr_el1 = val as u32,
        // FAR_EL1
        0b11_000_0110_0000_000 => a.far_el1 = val,
        // SP_EL0
        0b11_000_0100_0001_000 => a.sp = val,
        // CPACR_EL1
        0b11_000_0001_0000_010 => a.cpacr_el1 = val,
        // TPIDR_EL1
        0b11_000_1101_0000_100 => a.tpidr_el1 = val,
        // CONTEXTIDR_EL1
        0b11_000_1101_0000_001 => a.contextidr_el1 = val,
        // DAIF
        0b11_011_0100_0010_001 => a.daif = ((val >> 6) & 0xF) as u32,
        // DIT: only bit 24 is defined (FEAT_DIT, #315)
        0b11_011_0100_0010_101 => a.dit = (val >> 24) & 1 != 0,
        // SSBS: only bit 12 is defined (FEAT_SSBS, #361)
        0b11_011_0100_0010_110 => a.ssbs = (val >> 12) & 1 != 0,
        // PAR_EL1
        0b11_000_0111_0100_000 => a.par_el1 = val,
        // AMAIR_EL1
        0b11_000_1010_0011_000 => a.amair_el1 = val,
        // AFSR0/AFSR1 at EL1, EL2, EL3: RAZ/WI (see read_sysreg). Issue #93.
        0b11_000_0101_0001_000
        | 0b11_000_0101_0001_001
        | 0b11_100_0101_0001_000
        | 0b11_100_0101_0001_001
        | 0b11_110_0101_0001_000
        | 0b11_110_0101_0001_001 => {}
        // MDSCR_EL1
        0b10_000_0000_0010_010 => a.mdscr_el1 = val as u32,
        // CNTKCTL_EL1
        0b11_000_1110_0001_000 => a.cntkctl_el1 = val as u32,
        // CNTHCTL_EL2
        0b11_100_1110_0001_000 => a.cnthctl_el2 = val,
        // CNTHP_CTL_EL2
        0b11_100_1110_0010_001 => {
            a.cnthp_ctl_el2 = val as u32;
            a.timer_written = true;
        }
        // CNTHP_CVAL_EL2
        0b11_100_1110_0010_010 => {
            a.cnthp_cval_el2 = val;
            a.timer_written = true;
        }
        // CNTHP_TVAL_EL2
        0b11_100_1110_0010_000 => {
            a.cnthp_cval_el2 = a.cntvct_el0.wrapping_add((val as i32) as i64 as u64);
            a.timer_written = true;
        }
        // CNTVOFF_EL2
        0b11_100_1110_0000_011 => a.cntvoff_el2 = val,
        // CNTP_CTL_EL0
        0b11_011_1110_0010_001 => {
            a.cntp_ctl_el0 = val as u32;
            a.timer_written = true;
        }
        // CNTP_CVAL_EL0
       0b11_011_1110_0010_010 => {
            a.cntp_cval_el0 = val;
            a.timer_written = true;
        }
       // CNTV_CTL_EL0
       0b11_011_1110_0011_001 => {
            a.cntv_ctl_el0 = val as u32;
            a.timer_written = true;
        }
       // CNTV_CVAL_EL0
       0b11_011_1110_0011_010 => {
            a.cntv_cval_el0 = val;
            a.timer_written = true;
        }
        // CNTP_TVAL_EL0 (3, 3, 14, 2, 0): write sets CVAL = CNTPCT + (i32)tval
        0b11_011_1110_0010_000 => {
            a.cntp_cval_el0 = a.cntvct_el0.wrapping_add((val as i32) as i64 as u64);
            a.timer_written = true;
        }
        // CNTV_TVAL_EL0 (3, 3, 14, 3, 0): write sets CVAL = CNTVCT + (i32)tval
        0b11_011_1110_0011_000 => {
            a.cntv_cval_el0 = a.cntvct_el0.wrapping_add((val as i32) as i64 as u64);
            a.timer_written = true;
        }
        // CSSELR_EL1
        0b11_010_0000_0000_000 => { /* ignore cache size selection writes */ }
        // PMCR_EL0
        0b11_011_1001_1100_000 => { /* ignore perf monitor control writes */ }
        // PMCNTENSET_EL0
        0b11_011_1001_1100_001 => { /* ignore */ }
        // PMCNTENCLR_EL0 (3, 3, 9, 12, 2)
        0b11_011_1001_1100_010 => { /* ignore */ }
        // PMUSERENR_EL0
        0b11_011_1001_1110_000 => { /* ignore */ }
        // PMINTENSET_EL1 (3, 0, 9, 14, 1)
        0b11_000_1001_1110_001 => { /* ignore */ }
        // PMINTENCLR_EL1 (3, 0, 9, 14, 2)
        0b11_000_1001_1110_010 => { /* ignore */ }
        // OSDLR_EL1
        0b10_000_0001_0011_100 => { /* ignore */ }
        // OSLAR_EL1
        0b10_000_0001_0000_100 => { /* ignore */ }
        // TPIDRRO_EL0
        0b11_011_1101_0000_011 => a.tpidrro_el0 = val,
        // ── Pointer Authentication keys (ARMv8.3-PAuth) ─────────────────
        0b11_000_0010_0001_000 => a.apia_key[0] = val,
        0b11_000_0010_0001_001 => a.apia_key[1] = val,
        0b11_000_0010_0001_010 => a.apib_key[0] = val,
        0b11_000_0010_0001_011 => a.apib_key[1] = val,
        0b11_000_0010_0010_000 => a.apda_key[0] = val,
        0b11_000_0010_0010_001 => a.apda_key[1] = val,
        0b11_000_0010_0010_010 => a.apdb_key[0] = val,
        0b11_000_0010_0010_011 => a.apdb_key[1] = val,
        0b11_000_0010_0011_000 => a.apga_key[0] = val,
        0b11_000_0010_0011_001 => a.apga_key[1] = val,
        // ── GICv3 Hypervisor / Virtual interface writes ─────────────────
        // ICH_AP0R0..3_EL2 (3,4,12,8,0..3) — store low 32 bits of priority mask.
        0b11_100_1100_1000_000 => a.ich_ap0r_el2[0] = val as u32,
        0b11_100_1100_1000_001 => a.ich_ap0r_el2[1] = val as u32,
        0b11_100_1100_1000_010 => a.ich_ap0r_el2[2] = val as u32,
        0b11_100_1100_1000_011 => a.ich_ap0r_el2[3] = val as u32,
        // ICH_AP1R0..3_EL2 (3,4,12,9,0..3).
        0b11_100_1100_1001_000 => a.ich_ap1r_el2[0] = val as u32,
        0b11_100_1100_1001_001 => a.ich_ap1r_el2[1] = val as u32,
        0b11_100_1100_1001_010 => a.ich_ap1r_el2[2] = val as u32,
        0b11_100_1100_1001_011 => a.ich_ap1r_el2[3] = val as u32,
        // ICH_HCR_EL2 (3,4,12,11,0).
        0b11_100_1100_1011_000 => a.ich_hcr_el2 = val,
        // ICH_VMCR_EL2 (3,4,12,11,7).
        0b11_100_1100_1011_111 => a.ich_vmcr_el2 = val,
        // ICH_LR0..7_EL2 (3,4,12,12,0..7).
        0b11_100_1100_1100_000 => a.ich_lr_el2[0] = val,
        0b11_100_1100_1100_001 => a.ich_lr_el2[1] = val,
        0b11_100_1100_1100_010 => a.ich_lr_el2[2] = val,
        0b11_100_1100_1100_011 => a.ich_lr_el2[3] = val,
        0b11_100_1100_1100_100 => a.ich_lr_el2[4] = val,
        0b11_100_1100_1100_101 => a.ich_lr_el2[5] = val,
        0b11_100_1100_1100_110 => a.ich_lr_el2[6] = val,
        0b11_100_1100_1100_111 => a.ich_lr_el2[7] = val,
        // ICH_LR8..15_EL2 (3,4,12,13,0..7).
        0b11_100_1100_1101_000 => a.ich_lr_el2[8] = val,
        0b11_100_1100_1101_001 => a.ich_lr_el2[9] = val,
        0b11_100_1100_1101_010 => a.ich_lr_el2[10] = val,
        0b11_100_1100_1101_011 => a.ich_lr_el2[11] = val,
        0b11_100_1100_1101_100 => a.ich_lr_el2[12] = val,
        0b11_100_1100_1101_101 => a.ich_lr_el2[13] = val,
        0b11_100_1100_1101_110 => a.ich_lr_el2[14] = val,
        0b11_100_1100_1101_111 => a.ich_lr_el2[15] = val,
        // ICV_AP1R0..3_EL1 (3,0,12,8,4..7) — accessible at EL1 when HCR_EL2.IMO=1.
        // No virtual interrupt model wired; accept and discard for now.
        0b11_000_1100_1000_100
        | 0b11_000_1100_1000_101
        | 0b11_000_1100_1000_110
        | 0b11_000_1100_1000_111
            => { /* ICV redirect — silently accepted */ }
        // ── GICv3 system register interface writes — silently ignored ─────
        // Writes to ICC_SRE_EL1 try to enable GICv3 SRE. We always return 0
        // on read (SRE bit clear), so the kernel sees the write as denied by
        // EL2 and falls back to MMIO GICv2. No stub message needed.
        0b11_000_1100_1100_101  // ICC_SRE_EL1
        | 0b11_000_1100_1100_100 // ICC_CTLR_EL1
        | 0b11_000_0100_0110_000 // ICC_PMR_EL1
        | 0b11_000_1100_1100_010 // ICC_EOIR1_EL1
        | 0b11_000_1100_1100_011 // ICC_BPR1_EL1
        | 0b11_000_1100_1100_110 // ICC_IGRPEN0_EL1
        | 0b11_000_1100_1100_111 // ICC_IGRPEN1_EL1
        | 0b11_000_1100_0001_001 // additional GIC sysreg probe seen during boot
        // Architectural capability/debug probes observed during Linux boot.
        | 0b10_000_0000_0000_100
        | 0b10_000_0000_0000_101
        | 0b10_000_0000_0000_110
        | 0b10_000_0000_0000_111
            => { /* GICv3 SRE disabled — ignore */ }
        // Unknown — always visible
        _ => {
            sim_stub!(component="aarch64-sysreg", pc=a.pc,
                "MSR to unimplemented sysreg {} (enc={encoded:#06x}) val={val:#x} (ignored)",
                sysreg_name(encoded));
        }
    }
}

// ── Helpers: FP ──────────────────────────────────────────────────────────────

/// VFPExpandImm for a single: imm8 = a:b:c:d:e:f:g:h gives sign = a,
/// exponent = NOT(b) : Replicate(b, 5) : c : d, fraction = e:f:g:h : zeros.
pub(super) fn fp_imm8_to_f32(imm8: u32) -> f32 {
    let sign = (imm8 >> 7) & 1;
    let b = (imm8 >> 6) & 1;
    let cd = (imm8 >> 4) & 3;
    let exp = ((b ^ 1) << 7) | ((if b == 1 { 0x1F } else { 0 }) << 2) | cd;
    f32::from_bits((sign << 31) | (exp << 23) | ((imm8 & 0xF) << 19))
}

/// VFPExpandImm for a double: exponent = NOT(b) : Replicate(b, 8) : c : d.
pub(super) fn fp_imm8_to_f64(imm8: u32) -> f64 {
    let sign = ((imm8 >> 7) & 1) as u64;
    let b = ((imm8 >> 6) & 1) as u64;
    let cd = ((imm8 >> 4) & 3) as u64;
    let exp = ((b ^ 1) << 10) | ((if b == 1 { 0xFF } else { 0 }) << 2) | cd;
    f64::from_bits((sign << 63) | (exp << 52) | (((imm8 & 0xF) as u64) << 48))
}

/// Mask of the bits a scalar FP result of type `ftype` occupies in Vd.
pub(super) fn fp_elem_mask(ftype: u32) -> u128 {
    match ftype {
        0 => u32::MAX as u128,
        1 => u64::MAX as u128,
        _ => u16::MAX as u128,
    }
}

/// FCMP flags (N, Z, C, V) for two S or D operands given as raw bits.
pub(super) fn fp_compare(ftype: u32, n_bits: u64, m_bits: u64) -> (bool, bool, bool, bool) {
    let (lt, eq, unordered) = if ftype == 1 {
        let (n, m) = (f64::from_bits(n_bits), f64::from_bits(m_bits));
        (n < m, n == m, n.is_nan() || m.is_nan())
    } else {
        let (n, m) = (f32::from_bits(n_bits as u32), f32::from_bits(m_bits as u32));
        (n < m, n == m, n.is_nan() || m.is_nan())
    };
    (lt, eq, !lt || unordered, unordered)
}

/// The format of a scalar S (`ftype` 0) or D (`ftype` 1) operation.
#[inline]
fn fmt_of(ftype: u32) -> super::fp_nan::Fmt {
    debug_assert!(ftype <= 1, "scalar FP ftype {ftype} is neither S nor D");
    if ftype == 1 {
        F64
    } else {
        F32
    }
}

/// Scalar `ftype` operand `reg` as raw bits (an S value in the low 32 bits).
#[inline]
fn fp_operand(a: &Aarch64ArchState, ftype: u32, reg: u32) -> u64 {
    debug_assert!(ftype <= 1, "scalar FP ftype {ftype} is neither S nor D");
    let v = a.v[reg as usize] as u64;
    if ftype == 1 {
        v
    } else {
        v & u64::from(u32::MAX)
    }
}

/// FADD/FSUB/FMUL/FDIV/FMAX/FMIN/FMAXNM/FMINNM on S or D. NaN results follow
/// the Arm rules, not the host's (issue #180; see `fp_nan`), and the FPSR
/// exception flags are set (issue #181; see `fp_exc`).
pub(super) fn exec_fp_binary(a: &mut Aarch64ArchState, i: &Instruction) {
    let (fpcr, fpsr) = (a.fpcr, a.fpsr);
    let double = i.ftype == 1;
    let f = fmt_of(i.ftype);
    let (nb, mb) = (fp_operand(a, i.ftype, i.rn), fp_operand(a, i.ftype, i.rm));
    let (res, flags) = match i.opcode {
        Opcode::Fadd => fp_exc::addsub(fpcr, fpsr, double, nb, mb, false),
        Opcode::Fsub => fp_exc::addsub(fpcr, fpsr, double, nb, mb, true),
        Opcode::Fmul => fp_exc::mul(fpcr, fpsr, double, nb, mb),
        Opcode::Fdiv => fp_exc::div(fpcr, fpsr, double, nb, mb),
        Opcode::Fmax | Opcode::Fmin | Opcode::Fmaxnm | Opcode::Fminnm => {
            // FPUnpack flushes subnormal operands under FPCR.FZ (issue #182).
            let (nb, mb, idc) = fp_round::flush2(fpcr, f, nb, mb);
            let max = matches!(i.opcode, Opcode::Fmax | Opcode::Fmaxnm);
            let res = if matches!(i.opcode, Opcode::Fmax | Opcode::Fmin) {
                fp_max(fpcr, f, nb, mb, max)
            } else {
                fp_max_num(fpcr, f, nb, mb, max)
            };
            (res, fp_exc::snan_flags2(f, nb, mb) | idc)
        }
        _ => (0, 0),
    };
    a.v[i.rd as usize] = u128::from(res);
    a.fpsr |= flags;
}

/// FSQRT/FABS/FNEG on S or D. FABS and FNEG only touch the sign bit and raise
/// nothing; FSQRT's NaN result follows the Arm rules (issue #180) and it sets
/// the FPSR flags (issue #181).
pub(super) fn exec_fp_unary(a: &mut Aarch64ArchState, i: &Instruction) {
    let f = fmt_of(i.ftype);
    let nb = fp_operand(a, i.ftype, i.rn);
    let (res, flags) = match i.opcode {
        Opcode::Fsqrt => fp_exc::sqrt(a.fpcr, a.fpsr, i.ftype == 1, nb),
        Opcode::Fabs => (f.abs(nb), 0),
        Opcode::Fneg => (f.neg(nb), 0),
        _ => (nb, 0),
    };
    a.v[i.rd as usize] = u128::from(res);
    a.fpsr |= flags;
}

/// FNMUL: `FPNeg(FPMul(n, m))`. The NaN rules and the flags are the product's;
/// then the sign flips, of a NaN too (issues #180, #181).
pub(super) fn exec_fnmul(a: &mut Aarch64ArchState, i: &Instruction) {
    let (nb, mb) = (fp_operand(a, i.ftype, i.rn), fp_operand(a, i.ftype, i.rm));
    let (res, flags) = fp_exc::mul(a.fpcr, a.fpsr, i.ftype == 1, nb, mb);
    a.v[i.rd as usize] = u128::from(fmt_of(i.ftype).neg(res));
    a.fpsr |= flags;
}

/// FABD's result bits and flags: `FPAbs(FPSub(n, m))` with the Arm NaN rules
/// and the subtraction's flags; the sign of a NaN result is cleared too.
pub(super) fn fabd(fpcr: u32, fpsr: u32, ftype: u32, nb: u64, mb: u64) -> (u64, u32) {
    let f = fmt_of(ftype);
    let mask = if ftype == 1 {
        u64::MAX
    } else {
        u64::from(u32::MAX)
    };
    let (res, flags) = fp_exc::addsub(fpcr, fpsr, ftype == 1, nb & mask, mb & mask, true);
    (f.abs(res), flags)
}

/// FCMP/FCMPE (and FCCMP/FCCMPE when their condition holds): NZCV, and IOC
/// for a signalling NaN, or for any NaN when `signal_nans` (issue #181).
pub(super) fn fp_compare_and_flag(
    a: &mut Aarch64ArchState,
    ftype: u32,
    nb: u64,
    mb: u64,
    signal_nans: bool,
) {
    // FPUnpack flushes subnormal operands under FPCR.FZ (issue #182).
    let (nb, mb, idc) = fp_round::flush2(a.fpcr, fmt_of(ftype), nb, mb);
    let (n, z, c, v) = fp_compare(ftype, nb, mb);
    a.set_nzcv(n, z, c, v);
    a.fpsr |= fp_exc::compare_flags(fmt_of(ftype), nb, mb, signal_nans) | idc;
}

pub(super) fn exec_fcmp(a: &mut Aarch64ArchState, i: &Instruction) {
    // The `#0.0` form (decode sets imm = 1) compares with +0.0, not Vm.
    let m = if i.imm == 1 {
        0
    } else {
        fp_operand(a, i.ftype, i.rm)
    };
    let n = fp_operand(a, i.ftype, i.rn);
    fp_compare_and_flag(a, i.ftype, n, m, i.opcode == Opcode::Fcmpe);
}

pub(super) fn exec_fcvt(a: &mut Aarch64ArchState, i: &Instruction) {
    let vn = a.v[i.rn as usize];
    // `ftype` is the source format, opc (bits 16:15) the destination: 0 S, 1 D,
    // 3 H. A scalar write clears the rest of Vd.
    let (res, flags) = match (i.ftype, (i.raw >> 15) & 3) {
        (0, 1) => {
            let (res, flags) = fcvt_s_to_d(a.fpcr, vn as u32);
            (u128::from(res), flags)
        }
        (1, 0) => {
            let (res, flags) = fcvt_d_to_s(a.fpcr, a.fpsr, vn as u64);
            (u128::from(res), flags)
        }
        // To and from half precision (issue #398).
        (0, 3) => {
            let (res, flags) = fp_half::to_half(a.fpcr, false, u64::from(vn as u32));
            (u128::from(res), flags)
        }
        (1, 3) => {
            let (res, flags) = fp_half::to_half(a.fpcr, true, vn as u64);
            (u128::from(res), flags)
        }
        (3, opc @ (0 | 1)) => {
            let (res, flags) = fp_half::from_half(a.fpcr, vn as u16, opc == 1);
            (u128::from(res), flags)
        }
        // The decoder refuses every other combination.
        _ => return,
    };
    a.v[i.rd as usize] = res;
    a.fpsr |= flags;
}

/// `FPConvert` S to D: exact. The result bits and FPSR flags. A NaN converts
/// by FPConvertNaN, not by the host (issue #180); a signalling NaN raises IOC
/// (issue #181).
pub(super) fn fcvt_s_to_d(fpcr: u32, x: u32) -> (u64, u32) {
    let (nb, idc) = fp_round::flush(fpcr, F32, u64::from(x));
    let nb = nb as u32;
    if F32.is_nan(u64::from(nb)) {
        let flags = idc | fp_exc::nan_flags1(F32, u64::from(nb));
        (convert_nan_s_to_d(fpcr, nb), flags)
    } else {
        (f64::from(f32::from_bits(nb)).to_bits(), idc)
    }
}

/// `FPConvert` D to S: rounds, so Overflow, Underflow and Inexact apply. The
/// result bits and FPSR flags.
pub(super) fn fcvt_d_to_s(fpcr: u32, fpsr: u32, x: u64) -> (u32, u32) {
    let (nb, idc) = fp_round::flush(fpcr, F64, x);
    if F64.is_nan(nb) {
        let flags = idc | fp_exc::nan_flags1(F64, nb);
        (convert_nan_d_to_s(fpcr, nb), flags)
    } else {
        let (res, flags) = fp_exc::cvt_d_to_s(fpcr, fpsr | idc, f64::from_bits(nb));
        (res as u32, idc | flags)
    }
}

/// The scalar S or D operand `reg` as an `f64` (exact for both), read as
/// `FPUnpack` does: under FPCR.FZ a subnormal is a zero of its sign and sets
/// IDC (issue #182).
#[inline]
pub(super) fn fp_value(a: &mut Aarch64ArchState, ftype: u32, reg: u32) -> f64 {
    let f = fmt_of(ftype);
    let (bits, idc) = fp_round::flush(a.fpcr, f, fp_operand(a, ftype, reg));
    a.fpsr |= idc;
    if ftype == 1 {
        f64::from_bits(bits)
    } else {
        f64::from(f32::from_bits(bits as u32))
    }
}

/// `FPToFixed` of an already scaled and rounded value into a signed or
/// unsigned 32- or 64-bit integer: the saturated result (NaN gives 0, as Rust
/// `as` does), and IOC for a NaN or out-of-range value, else IXC when the
/// rounding was inexact (issue #181).
pub(super) fn fp_to_int(x: f64, rounded: f64, signed: bool, is64: bool) -> (u64, u32) {
    let (lo, hi) = fp_exc::int_range(signed, is64);
    let flags = fp_exc::to_int_flags(x, rounded, lo, hi);
    let val = match (signed, is64) {
        (true, true) => rounded as i64 as u64,
        (true, false) => u64::from(rounded as i32 as u32),
        (false, true) => rounded as u64,
        (false, false) => u64::from(rounded as u32),
    };
    (val, flags)
}

/// An integer converted to S or D (`double`), rounded as FPCR.RMode says
/// (issue #182): the result bits and IXC when the integer does not fit the
/// significand (issue #181).
pub(super) fn int_to_fp(fpcr: u32, src: i128, double: bool) -> (u64, u32) {
    fp_exc::int_to_fp(fpcr, src, double)
}

pub(super) fn exec_fp_gpr_convert(a: &mut Aarch64ArchState, i: &Instruction) {
    match i.opcode {
        Opcode::FcvtzsGpr | Opcode::FcvtzuGpr => {
            // Float -> integer, rounding toward zero.
            let x = fp_value(a, i.ftype, i.rn);
            let signed = i.opcode == Opcode::FcvtzsGpr;
            let (val, flags) = fp_to_int(x, x.trunc(), signed, i.sf);
            a.write_x(i.rd, val);
            a.fpsr |= flags;
        }
        Opcode::ScvtfGpr | Opcode::UcvtfGpr => {
            let raw = a.read_x(i.rn);
            let src = match (i.opcode == Opcode::ScvtfGpr, i.sf) {
                (true, true) => i128::from(raw as i64),
                (true, false) => i128::from(raw as u32 as i32),
                (false, true) => i128::from(raw),
                (false, false) => i128::from(raw as u32),
            };
            let (bits, flags) = int_to_fp(a.fpcr, src, i.ftype == 1);
            a.v[i.rd as usize] = u128::from(bits);
            a.fpsr |= flags;
        }
        _ => {}
    }
}

/// FMADD/FMSUB/FNMADD/FNMSUB with a single rounding. Decode is the only gate
/// for ftype: H (0b11) and 0b10 are mapped to `SimdOther` there and never
/// reach this function. Issue #53.
/// FMADD/FMSUB/FNMADD/FNMSUB on S or D: `FPMulAdd(addend, n, m)` with the
/// opcode's negations applied to the operands first (`FPNeg` flips a NaN's
/// sign too), so a NaN result follows the Arm rules (issue #180); the FPSR
/// flags are those of the single rounding (issue #181).
pub(super) fn exec_fp_fused(a: &mut Aarch64ArchState, i: &Instruction) {
    let f = match i.ftype {
        0 => F32,
        1 => F64,
        _ => return,
    };
    let (n, m, r) = (
        fp_operand(a, i.ftype, i.rn),
        fp_operand(a, i.ftype, i.rm),
        fp_operand(a, i.ftype, i.ra),
    );
    let (addend, n) = match i.opcode {
        Opcode::Fmadd => (r, n),
        Opcode::Fmsub => (r, f.neg(n)),
        Opcode::Fnmadd => (f.neg(r), f.neg(n)),
        _ => (f.neg(r), n),
    };
    let (res, flags) = fp_exc::muladd(a.fpcr, a.fpsr, i.ftype == 1, addend, n, m);
    a.v[i.rd as usize] = u128::from(res);
    a.fpsr |= flags;
}

/// Scalar AdvSIMD SCVTF/UCVTF/FCVTZS/FCVTZU on S (`ftype` 0) or D (`ftype` 1)
/// registers. Rust `as` casts saturate and map NaN to 0, matching FCVTZ*.
/// Result is zero-extended into Vd. Issue #53. FPSR flags: issue #181.
pub(super) fn exec_scalar_fp_int_convert(a: &mut Aarch64ArchState, i: &Instruction) {
    let double = i.ftype == 1;
    let raw = fp_operand(a, i.ftype, i.rn);
    let (bits, flags) = match i.opcode {
        Opcode::ScalarScvtf | Opcode::ScalarUcvtf => {
            let src = match (i.opcode == Opcode::ScalarScvtf, double) {
                (true, true) => i128::from(raw as i64),
                (true, false) => i128::from(raw as u32 as i32),
                (false, _) => i128::from(raw),
            };
            int_to_fp(a.fpcr, src, double)
        }
        _ => {
            let x = fp_value(a, i.ftype, i.rn);
            let signed = i.opcode == Opcode::ScalarFcvtzs;
            let (val, flags) = fp_to_int(x, x.trunc(), signed, double);
            (
                if double {
                    val
                } else {
                    val & u64::from(u32::MAX)
                },
                flags,
            )
        }
    };
    a.v[i.rd as usize] = u128::from(bits);
    a.fpsr |= flags;
}

/// Round `x` to an integer valued float. `mode`: 0 nearest-even, 1 +inf,
/// 2 -inf, 3 zero, 4 nearest-away. Rust's rounding keeps the sign of zero.
pub(super) fn round_f64(x: f64, mode: u32) -> f64 {
    match mode {
        0 => x.round_ties_even(),
        1 => x.ceil(),
        2 => x.floor(),
        3 => x.trunc(),
        _ => x.round(),
    }
}

/// FRINTN/P/M/Z/A/X/I on S or D. `insn.imm` is opcode bits 17:15; I and X
/// use FPCR.RMode (bits 23:22). `FPRoundInt` raises Inexact only for FRINTX
/// (`imm` 6), and IOC for a signalling NaN (issue #181).
pub(super) fn exec_frint(a: &mut Aarch64ArchState, i: &Instruction) {
    let mode = match i.imm {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        _ => (a.fpcr >> 22) & 3,
    };
    let src = a.v[i.rn as usize];
    // A NaN is quieted (or replaced under FPCR.DN), not rounded (issue #180).
    let (f, bits) = if i.ftype == 1 {
        (F64, src as u64)
    } else {
        (F32, u64::from(src as u32))
    };
    // FPUnpack flushes a subnormal under FPCR.FZ: it then rounds exactly to
    // a zero of its sign (issue #182).
    let (bits, idc) = fp_round::flush(a.fpcr, f, bits);
    a.fpsr |= idc;
    if f.is_nan(bits) {
        a.fpsr |= fp_exc::nan_flags1(f, bits);
        a.v[i.rd as usize] = u128::from(process_nan(a.fpcr, f, bits));
        return;
    }
    let x = if i.ftype == 1 {
        f64::from_bits(bits)
    } else {
        f64::from(f32::from_bits(bits as u32))
    };
    // Every f32 is exact in f64 and so is its rounded integer.
    let rounded = round_f64(x, mode);
    if i.imm == 6 && rounded != x {
        a.fpsr |= fp_exc::FPSR_IXC;
    }
    a.v[i.rd as usize] = if i.ftype == 1 {
        rounded.to_bits() as u128
    } else {
        (rounded as f32).to_bits() as u128
    };
}

/// SCVTF/UCVTF/FCVTZS/FCVTZU with #fbits (`insn.imm`). The float-to-fixed
/// forms scale by 2^fbits (exact), truncate, and saturate; NaN gives 0. FPSR
/// flags: IOC for NaN or out of range, IXC when inexact (issue #181).
pub(super) fn exec_fp_fixed_convert(a: &mut Aarch64ArchState, i: &Instruction) {
    let fbits = i.imm as i32;
    let double = i.ftype == 1;
    match i.opcode {
        Opcode::ScvtfFixed | Opcode::UcvtfFixed => {
            let signed = i.opcode == Opcode::ScvtfFixed;
            let raw = a.read_x(i.rn);
            let src = match (signed, i.sf) {
                (true, true) => i128::from(raw as i64),
                (true, false) => i128::from(raw as u32 as i32),
                (false, true) => i128::from(raw),
                (false, false) => i128::from(raw as u32),
            };
            // The integer rounds once; scaling by 2^-fbits is exact (the
            // smallest result, 2^-64, is far above the smallest normal), so
            // the integer conversion decides Inexact.
            let (int_bits, flags) = int_to_fp(a.fpcr, src, double);
            let bits = if double {
                (f64::from_bits(int_bits) * 2f64.powi(-fbits)).to_bits() as u128
            } else {
                let f = f32::from_bits(int_bits as u32);
                // Two scalings keep 2^-64 representable in f32.
                (f * 2f32.powi(-(fbits / 2)) * 2f32.powi(-(fbits - fbits / 2))).to_bits() as u128
            };
            a.v[i.rd as usize] = bits;
            a.fpsr |= flags;
        }
        _ => {
            let x = fp_value(a, i.ftype, i.rn);
            // Multiplying by 2^fbits only changes the exponent; overflow to
            // infinity saturates below just as the true value would.
            let scaled = x * 2f64.powi(fbits);
            let signed = i.opcode == Opcode::FcvtzsFixed;
            let (val, flags) = fp_to_int(scaled, scaled.trunc(), signed, i.sf);
            a.write_x(i.rd, val);
            a.fpsr |= flags;
        }
    }
}

// ── Memory fault conversion ───────────────────────────────────────────────────

pub(super) fn mem_fault_load(e: MemFault, addr: u64) -> HartException {
    match e {
        // Use the ISS from the MMU fault (correct DFSC level and fault class).
        // `addr` shadows the parameter: it is the address that really faulted,
        // which for the second half of a pair is not the base.
        MemFault::PageFault {
            addr,
            iss,
            target_el,
            ipa,
        } => HartException::DataAbort {
            addr,
            iss,
            target_el,
            ipa,
        },
        _ => HartException::LoadAccessFault { addr },
    }
}
pub(super) fn mem_fault_store(e: MemFault, addr: u64) -> HartException {
    match e {
        // ISS already has correct DFSC; OR in WnR (bit 6) to indicate store.
        // `addr` shadows the parameter: the address that really faulted.
        MemFault::PageFault {
            addr,
            iss,
            target_el,
            ipa,
        } => HartException::DataAbort {
            addr,
            iss: iss | (1 << 6),
            target_el,
            ipa,
        },
        _ => HartException::StoreAccessFault { addr },
    }
}

pub(super) fn illegal_instruction(insn: &Instruction) -> HartException {
    HartException::IllegalInstruction {
        pc: insn.pc,
        raw: insn.raw,
    }
}
