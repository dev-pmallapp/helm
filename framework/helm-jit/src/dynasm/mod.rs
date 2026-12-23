//! Dynasm-rs JIT backend — translates decoded AArch64 instructions into
//! x86-64 machine code using dynasm-rs.
//!
//! # Calling convention
//!
//! The compiled block is called as:
//! ```text
//! extern "C" fn(regs: *mut u64, mem: *mut u8) -> u64
//! ```
//! - `rdi` = pointer to flat register array (`[u64; 48]`)
//! - `rsi` = pointer to `FlatMem` (passed through to memory helpers)
//! - Returns exit code in `rax` (`EXIT_*` constants from `block.rs`)

#![allow(missing_docs)]
#![allow(unsafe_code)]

use dynasm::dynasm;
use dynasmrt::{DynasmApi, DynasmLabelApi};
use helm_arch::aarch64::insn::{Instruction, Opcode};

use std::sync::Arc;

use crate::arena::CodeArena;
use crate::backend::JitBackend;
use crate::block::{CompiledBlock, EXIT_END_OF_BLOCK};
use crate::regs::{reg_offset, REG_PC};

pub mod emit;
pub mod fusion;
pub mod lazy_nzcv;
pub mod pinned;
pub mod rv64;

use emit::fused::emit_fused_pair;
use fusion::try_fuse;
use pinned::{emit_pinned_epilogue, emit_pinned_prologue};

/// The assembler every emitter writes through: it assembles into a `Vec<u8>`
/// for a known base address, and the result is then copied into the
/// [`CodeArena`] at that address.
pub type Assembler = dynasmrt::VecAssembler<dynasmrt::x64::X64Relocation>;

/// Arena size for the free `compile_block*` helpers, which make their own.
const HELPER_ARENA_CAPACITY: usize = 1024 * 1024;

/// A private arena for the convenience helpers and zero-argument constructors.
pub(crate) fn private_arena(capacity: usize) -> Arc<CodeArena> {
    CodeArena::new(capacity).expect("CodeArena: mmap failed")
}

/// Maximum number of guest instructions per compiled block.
const MAX_BLOCK_INSNS: usize = crate::block::MAX_BLOCK_INSNS as usize;

/// Reject reason for opcodes that only the interpreter implements fully in FS
/// mode. See [`interpreter_only_in_fs`].
pub const REJECT_FS_INTERPRETER_ONLY: &str = "fs-interpreter-only";

/// Reject reason for instruction-cache maintenance (`IC`), in any mode.
pub const REJECT_IC: &str = "icache-maintenance";

/// Whether `insn` is `SYS` in an instruction-cache form: `IC IVAU`,
/// `IC IALLU` or `IC IALLUIS`.
///
/// The block would otherwise run on, or chain into, code the guest has just
/// invalidated; the engine must see the request before the next block starts.
fn is_icache_maintenance(insn: &Instruction) -> bool {
    if insn.opcode != Opcode::Sys {
        return false;
    }
    let raw = insn.raw;
    let op1 = (raw >> 16) & 7;
    let crn = (raw >> 12) & 0xF;
    let crm = (raw >> 8) & 0xF;
    let op2 = (raw >> 5) & 7;
    matches!(
        (op1, crn, crm, op2),
        (3, 7, 5, 1) | (0, 7, 5, 0) | (0, 7, 1, 0)
    )
}

/// Whether FS mode must leave this opcode to the interpreter.
///
/// The emitters for these cover what SE mode needs. In FS mode the interpreter
/// does more: GICv3 CPU-interface registers behind `MRS`/`MSR`, page walks for
/// `AT`, faults and code invalidation for `DC ZVA` and `IC`, idle handling for
/// `WFI`, exception routing for `SVC`/`HVC`/`SMC`/`ERET`/`BRK`, and the
/// `CPTR_EL2` trap on every SIMD access.
fn interpreter_only_in_fs(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::Svc
            | Opcode::Hvc
            | Opcode::Smc
            | Opcode::Eret
            | Opcode::Brk
            | Opcode::Mrs
            | Opcode::Msr
            | Opcode::MsrImm
            | Opcode::Sys
            | Opcode::DcZva
            | Opcode::Wfi
            | Opcode::Wfe
            | Opcode::SimdDup
            | Opcode::StrSimd
            | Opcode::StpSimd
    )
}

/// Whether FS mode must leave this instruction to the interpreter: an opcode
/// of [`interpreter_only_in_fs`], except the system-register accesses that
/// compiled code performs itself behind a run-time EL guard (#111, see
/// `emit::system::fs_sysreg_guard`).
fn fs_needs_interpreter(insn: &Instruction) -> bool {
    interpreter_only_in_fs(insn.opcode) && emit::system::fs_sysreg_guard(insn).is_none()
}

/// Dynasm-rs JIT backend.
pub struct DynasmBackend {
    /// Arena the compiled blocks live in.
    arena: Arc<CodeArena>,
    /// Whether the engine runs in FS (System) mode.
    fs_mode: bool,
    /// Why the most recent `compile_block` refused the first instruction.
    last_reject_reason: Option<&'static str>,
}

impl DynasmBackend {
    /// Create a new dynasm backend instance.
    ///
    /// Blocks go into a private default-capacity arena. Runtimes that share
    /// one arena use [`DynasmBackend::with_arena`].
    pub fn new() -> Self {
        Self::with_arena(private_arena(crate::arena::DEFAULT_ARENA_CAPACITY))
    }

    /// Create a backend that compiles into `arena`.
    pub fn with_arena(arena: Arc<CodeArena>) -> Self {
        Self {
            arena,
            fs_mode: false,
            last_reject_reason: None,
        }
    }
}

impl Default for DynasmBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl JitBackend for DynasmBackend {
    fn compile_block(&mut self, pc: u64, insns: &[Instruction]) -> Option<CompiledBlock> {
        self.last_reject_reason = None;

        let mut insns = insns;
        let stop = insns.iter().position(|insn| {
            is_icache_maintenance(insn) || (self.fs_mode && fs_needs_interpreter(insn))
        });
        if let Some(stop) = stop {
            if stop == 0 {
                self.last_reject_reason = Some(if is_icache_maintenance(&insns[0]) {
                    REJECT_IC
                } else {
                    REJECT_FS_INTERPRETER_ONLY
                });
                return None;
            }
            insns = &insns[..stop];
        }
        compile_block_in(&self.arena, pc, insns, self.fs_mode)
    }

    fn name(&self) -> &str {
        "dynasm"
    }

    fn set_system_mode(&mut self, fs: bool) {
        self.fs_mode = fs;
    }

    fn last_reject_reason(&self) -> Option<&'static str> {
        self.last_reject_reason
    }
}

/// Compile a block of decoded AArch64 instructions into x86-64 machine code.
///
/// # Arguments
/// - `pc`: guest PC at the start of the block
/// - `insns`: slice of pre-decoded instructions starting at `pc`
///   (must be at least 1 instruction; the slice may be longer than needed)
///
/// # Returns
/// - `Some(CompiledBlock)` on success (at least one instruction compiled)
/// - `None` if the first instruction is unsupported
pub fn compile_block(pc: u64, insns: &[Instruction]) -> Option<CompiledBlock> {
    compile_block_for(pc, insns, false)
}

/// [`compile_block_in`] with a private arena, for callers that only need one block.
pub fn compile_block_for(pc: u64, insns: &[Instruction], fs: bool) -> Option<CompiledBlock> {
    compile_block_in(&private_arena(HELPER_ARENA_CAPACITY), pc, insns, fs)
}

/// [`compile_block`] for a given memory regime: `fs` makes loads and stores use
/// the FS inline TLB (`JitFsTlb`) instead of the SE one (`JitSeTlb`).
///
/// The code is placed in `arena`. `None` if the block cannot be compiled or the
/// arena is full.
pub fn compile_block_in(
    arena: &Arc<CodeArena>,
    pc: u64,
    insns: &[Instruction],
    fs: bool,
) -> Option<CompiledBlock> {
    if insns.is_empty() {
        return None;
    }

    let base = arena.next_alloc_addr();
    let mut ops = Assembler::new(base as usize);
    let mut insn_count: u32 = 0;
    let mut patch_sites = Vec::new();

    // ── Prologue: save callee-saved regs, load pinned guest regs ───────────
    emit_pinned_prologue(&mut ops);

    // ── Instruction emission ────────────────────────────────────────────────
    let mut i = 0;
    while i < insns.len().min(MAX_BLOCK_INSNS) {
        // Try instruction fusion before single-instruction emit.
        if let Some((pair, consumed)) = try_fuse(&insns[i..]) {
            let terminates = emit_fused_pair(&mut ops, &pair, &mut patch_sites, insn_count);
            insn_count += consumed as u32;
            if terminates {
                break;
            }
            i += consumed;
            continue;
        }

        let insn = &insns[i];
        match emit::emit_insn(&mut ops, insn, &mut patch_sites, insn_count, fs) {
            Some(true) => {
                // Block-terminating instruction (branch). The emitter already
                // wrote the PC update, exit code, and `ret`.
                insn_count += 1;
                break;
            }
            Some(false) => {
                // Non-terminating instruction.
                insn_count += 1;
            }
            None => {
                // Unsupported opcode — stop compilation here.
                break;
            }
        }
        i += 1;
    }

    if insn_count == 0 {
        return None;
    }

    // ── Epilogue (fall-through case) ────────────────────────────────────────
    // Update PC to the instruction after the last compiled instruction.
    let next_pc = pc + u64::from(insn_count) * 4;
    let pc_off = reg_offset(REG_PC);

    dynasm!(ops
        ; mov rax, QWORD next_pc as i64
        ; mov QWORD [rdi + pc_off], rax
    );
    // Flush pinned regs and pop callee-saved before returning.
    emit_pinned_epilogue(&mut ops);
    // Write actual retired count for the fall-through path.
    let retired_off = reg_offset(crate::regs::REG_JIT_RETIRED);
    dynasm!(ops
        ; add QWORD [rdi + retired_off], insn_count as i32
    );
    // Chain guard on the fall-through path (#119).
    emit::branch::emit_chain_guard(&mut ops);

    // ── 5-byte patch site for block chaining (Phase 2-B) ───────────────────
    // Emit `ret + nop×4` as the default unlinked exit.
    // When the target block (guest PC = next_pc) is compiled, JitCache will
    // overwrite these 5 bytes with `jmp rel32` pointing at the target.
    let patch_offset = ops.offset().0; // byte offset of the patch site
    dynasm!(ops
        ; ret
        ; nop
        ; nop
        ; nop
        ; nop
    );
    // Budget exceeded: return to runtime for a proper budget check.
    dynasm!(ops
        ; bail:
        ; mov rax, QWORD EXIT_END_OF_BLOCK as i64
        ; ret
    );

    let bytes = ops.finalize().ok()?;
    let rx = arena.install(base, &bytes)?;
    let mut block = unsafe {
        CompiledBlock::new_in_arena(Arc::clone(arena), rx, bytes.len(), 0, pc, insn_count)
    };

    patch_sites.push(crate::block::PatchSite {
        byte_offset: patch_offset,
        target_pc: next_pc,
        linked: false,
    });
    block.patch_sites = patch_sites;

    Some(block)
}

#[cfg(test)]
mod tests;
