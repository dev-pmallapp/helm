//! Fused instruction pair emitters (AArch64 → x86-64).
//!
//! Emits matched pairs from `fusion::FusedPair` as single, optimised x86-64
//! code sequences. Both instructions in the pair are consumed; taken branch
//! paths exit the block, while not-taken paths continue in compiled code.
//!
//! # Register state
//!
//! All fused emitters run with the same register state as single-instruction
//! emitters: `rdi` = flat array, `rsi` = mem ptr, pinned guest registers live.

#![allow(missing_docs)]

use crate::block::{PatchSite, EXIT_END_OF_BLOCK, MAX_CHAIN_BUDGET};
use crate::dynasm::fusion::FusedPair;
use crate::dynasm::pinned::{emit_pinned_epilogue, load_guest_to_rax};
use crate::regs::{
    reg_offset, FlagOp, REG_FLAG_LHS, REG_FLAG_OP, REG_FLAG_RHS, REG_JIT_RETIRED, REG_PC, REG_SP,
    REG_XZR,
};

use crate::dynasm::Assembler;
use dynasm::dynasm;
use dynasmrt::{DynasmApi, DynasmLabelApi};
use helm_arch::aarch64::insn::Instruction;

/// Emit a fused instruction pair.
///
/// Returns `true` when the fused pair terminates the block on all paths.
pub fn emit_fused_pair(
    ops: &mut Assembler,
    pair: &FusedPair<'_>,
    patch_sites: &mut Vec<PatchSite>,
    insn_idx: u32,
) -> bool {
    match pair {
        FusedPair::CmpBranch { cmp, branch } => {
            emit_f1_cmp_branch(ops, cmp, branch, patch_sites, insn_idx);
        }
        FusedPair::SubsBne { subs, bne } => emit_f2_subs_bne(ops, subs, bne, patch_sites, insn_idx),
    }
    // Both emitters return `()`: each places a `not_taken` label and lets the
    // fall-through path continue in compiled code, so a fused pair never
    // terminates the block on all paths.
    false
}

fn emit_chainable_exit(
    ops: &mut Assembler,
    patch_sites: &mut Vec<PatchSite>,
    target_pc: u64,
    retired_count: u32,
) {
    emit_pinned_epilogue(ops);
    let retired_off = reg_offset(REG_JIT_RETIRED);
    // Accumulate retired count so chained blocks sum correctly.
    dynasm!(ops ; add QWORD [rdi + retired_off], retired_count as i32);
    // Guard against infinite chained loops.
    dynasm!(ops
        ; mov rax, QWORD [rdi + retired_off]
        ; cmp rax, MAX_CHAIN_BUDGET
        ; jge >bail
        ; mov rax, QWORD EXIT_END_OF_BLOCK as i64
    );
    let patch_offset = ops.offset().0;
    dynasm!(ops
        ; ret
        ; nop
        ; nop
        ; nop
        ; nop
    );
    patch_sites.push(PatchSite {
        byte_offset: patch_offset,
        target_pc,
        linked: false,
    });
    // Budget exceeded: return to runtime for a proper budget check.
    dynasm!(ops
        ; bail:
        ; mov rax, QWORD EXIT_END_OF_BLOCK as i64
        ; ret
    );
}

/// F1 fusion: `CMP Xn, #imm` + `B.cond`
///
/// Emits a single `cmp; jcc` sequence. No NZCV word is written — the x86-64
/// flags are tested directly via the appropriate `jcc`.
///
/// The deferred NZCV operands are still stored so that the block epilogue
/// (`emit_materialize_nzcv`) can reconstruct the correct ARM NZCV when
/// flushing pinned registers.  All stores use `mov` which preserves x86-64
/// RFLAGS, so the subsequent `jcc` still tests the comparison result.
fn emit_f1_cmp_branch(
    ops: &mut Assembler,
    cmp: &Instruction,
    branch: &Instruction,
    patch_sites: &mut Vec<PatchSite>,
    insn_idx: u32,
) {
    let pc_off = reg_offset(REG_PC);
    let rn_slot = if cmp.rn == 31 {
        REG_SP
    } else {
        cmp.rn as usize
    };
    let target = branch.pc.wrapping_add(branch.imm as u64);
    let imm = cmp.imm;

    // Load Xn into rax.
    load_guest_to_rax(ops, rn_slot);

    // Emit the comparison.
    if cmp.sf {
        if i32::try_from(imm).is_ok() {
            dynasm!(ops ; cmp rax, imm as i32);
        } else {
            dynasm!(ops ; mov rcx, QWORD imm ; cmp rax, rcx);
        }
    } else {
        dynasm!(ops ; cmp eax, imm as i32);
    }

    // Defer NZCV so that the block epilogue materializes the correct ARM
    // flags.  Without this, a stale REG_FLAG_OP from a prior instruction
    // would be replayed by emit_materialize_nzcv, corrupting NZCV across
    // block chaining boundaries.
    //
    // All stores are `mov` instructions which do NOT modify x86-64 RFLAGS,
    // so the jcc below still reads the flags set by the CMP above.
    let flag_op = if cmp.sf { FlagOp::Sub64 } else { FlagOp::Sub32 };
    let op_off = reg_offset(REG_FLAG_OP);
    let lhs_off = reg_offset(REG_FLAG_LHS);
    let rhs_off = reg_offset(REG_FLAG_RHS);
    dynasm!(ops
        ; mov DWORD [rdi + op_off], flag_op as i32
        ; mov QWORD [rdi + lhs_off], rax
    );
    if cmp.sf && i32::try_from(imm).is_err() {
        // Large immediate: rcx already holds the value from the cmp path.
        dynasm!(ops ; mov QWORD [rdi + rhs_off], rcx);
    } else if i32::try_from(imm).is_ok() {
        dynasm!(ops ; mov QWORD [rdi + rhs_off], imm as i32);
    } else {
        // 32-bit CMP with large imm (unlikely but defensive)
        dynasm!(ops
            ; push rax
            ; mov rax, QWORD imm
            ; mov QWORD [rdi + rhs_off], rax
            ; pop rax
        );
    }

    // Emit jcc based on condition code.
    emit_jcc_cond_to_target(ops, branch.cond, target, pc_off, cmp.sf);

    // Taken: set PC = target, exit.
    dynasm!(ops
        ; mov rax, QWORD target as i64
        ; mov QWORD [rdi + pc_off], rax
    );
    // Fused pair = 2 guest instructions; retired count = insn_idx + 2.
    emit_chainable_exit(ops, patch_sites, target, insn_idx + 2);
    dynasm!(ops ; not_taken:);
}

/// F2 fusion: `SUBS Xd, Xn, #1` + `B.NE`
///
/// Classic loop decrement: subtract 1 from Xn, store in Xd, branch if non-zero.
/// The deferred NZCV operands are stored (using `mov`, which preserves RFLAGS)
/// so that the block epilogue can reconstruct correct ARM NZCV.
fn emit_f2_subs_bne(
    ops: &mut Assembler,
    subs: &Instruction,
    bne: &Instruction,
    patch_sites: &mut Vec<PatchSite>,
    insn_idx: u32,
) {
    let pc_off = reg_offset(REG_PC);
    let rd_slot = if subs.rd == 31 {
        REG_XZR
    } else {
        subs.rd as usize
    };
    let rn_slot = if subs.rn == 31 {
        REG_SP
    } else {
        subs.rn as usize
    };
    let target = bne.pc.wrapping_add(bne.imm as u64);

    // Load Xn.
    load_guest_to_rax(ops, rn_slot);

    // Save pre-sub lhs for deferred NZCV (mov doesn't clobber RFLAGS).
    let op_off = reg_offset(REG_FLAG_OP);
    let lhs_off = reg_offset(REG_FLAG_LHS);
    let rhs_off = reg_offset(REG_FLAG_RHS);
    dynasm!(ops ; mov QWORD [rdi + lhs_off], rax);

    // Subtract 1 and set x86 RFLAGS.
    if subs.sf {
        dynasm!(ops ; sub rax, 1);
    } else {
        dynasm!(ops ; sub eax, 1);
    }

    // Defer NZCV (all movs preserve RFLAGS from the sub above).
    let flag_op = if subs.sf {
        FlagOp::Sub64
    } else {
        FlagOp::Sub32
    };
    dynasm!(ops
        ; mov DWORD [rdi + op_off], flag_op as i32
        ; mov QWORD [rdi + rhs_off], 1
    );

    // Store result.
    if subs.sf {
        use crate::dynasm::pinned::store_rax_to_guest;
        store_rax_to_guest(ops, rd_slot);
    } else {
        use crate::dynasm::pinned::store_eax_to_guest_32;
        store_eax_to_guest_32(ops, rd_slot);
    }

    // After sub, x86-64 ZF is clear ↔ result != 0 ↔ branch taken.
    // B.NE = cond 1 = Z==0 → taken.
    dynasm!(ops ; jz >not_taken);

    // Taken: set PC = target, exit.
    dynasm!(ops ; mov rax, QWORD target as i64 ; mov QWORD [rdi + pc_off], rax);
    emit_chainable_exit(ops, patch_sites, target, insn_idx + 2);

    // Not taken: continue through the rest of the compiled block.
    dynasm!(ops
        ; not_taken:
    );
}

/// Emit a conditional jump based on an ARM condition code, using x86-64 RFLAGS
/// set by a preceding `cmp` instruction.
///
/// ARM condition codes match x86-64 RFLAGS semantics for `cmp`:
/// - ZF ↔ Z, SF ↔ N, CF ↔ !C (for subtraction), OF ↔ V.
///
/// `sf` = true means 64-bit comparison was used (irrelevant for flag semantics,
/// but used to select the correct writeback path).
fn emit_jcc_cond_to_target(ops: &mut Assembler, cond: u32, _target: u64, _pc_off: i32, _sf: bool) {
    // Each arm: if condition is FALSE, jump to >not_taken.
    // Note: x86-64 `cmp rax, rcx` computes rax - rcx and sets RFLAGS.
    //       ARM `SUBS` computes the same. However, ARM C flag = !borrow,
    //       whereas x86-64 CF = borrow. So ARM C=1 ↔ x86-64 CF=0 (no borrow).
    match cond {
        0 => dynasm!(ops ; jnz >not_taken), // EQ: ZF=1
        1 => dynasm!(ops ; jz >not_taken),  // NE: ZF=0
        2 => dynasm!(ops ; jc >not_taken),  // CS: ARM C=1 → x86 CF=0 → jnc taken; jc→not_taken
        3 => dynasm!(ops ; jnc >not_taken), // CC: ARM C=0 → x86 CF=1 → jc taken; jnc→not_taken
        4 => dynasm!(ops ; jns >not_taken), // MI: SF=1
        5 => dynasm!(ops ; js >not_taken),  // PL: SF=0
        6 => dynasm!(ops ; jno >not_taken), // VS: OF=1
        7 => dynasm!(ops ; jo >not_taken),  // VC: OF=0
        8 => {
            // HI: C=1 && Z=0 → x86: CF=0 && ZF=0 → jc|jz → not_taken
            dynasm!(ops ; jc >not_taken ; jz >not_taken);
        }
        9 => {
            // LS: C=0 || Z=1 → x86: CF=1 || ZF=1 → ja (above) = CF=0 && ZF=0
            // Taken if NOT (CF=0 && ZF=0), i.e. CF=1 or ZF=1.
            dynasm!(ops ; ja >not_taken); // ja = above = ZF=0 && CF=0 → taken means CF|ZF is set
        }
        10 => dynasm!(ops ; jl >not_taken), // GE: N==V → x86 GE = jnl; so LT → not_taken
        11 => dynasm!(ops ; jge >not_taken), // LT: N!=V → x86 LT = jl; GE → not_taken
        12 => dynasm!(ops ; jle >not_taken), // GT: Z=0 && N==V → x86 GT = jg; LE → not_taken
        13 => dynasm!(ops ; jg >not_taken), // LE: Z=1 || N!=V → x86 LE = jle; GT → not_taken
        14 | 15 => {}                       // AL/NV: always taken (no jump)
        _ => {}
    }

    // The caller places the `not_taken` label after the taken-path exit.
}
