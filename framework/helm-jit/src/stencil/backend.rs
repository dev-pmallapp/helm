//! Stencil JIT backend — implements `JitBackend` for AArch64, and provides
//! a separate `StencilBackendRv64` for RISC-V64.

#![allow(missing_docs)]

use helm_arch::aarch64::insn::{Instruction, Opcode};

use std::sync::Arc;

use super::compiler;
use super::data;
use super::data::StencilLookup;
use super::fields;
use crate::arena::{CodeArena, DEFAULT_ARENA_CAPACITY};
use crate::backend::JitBackend;
use crate::block::CompiledBlock;

/// Which guest ISA this stencil backend is configured for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StencilIsa {
    Aarch64,
    Riscv64,
}

/// Stencil (copy-and-patch) JIT backend.
///
/// Compiles guest instructions by copying pre-compiled x86-64 code templates
/// and patching relocation holes. Much faster than dynasm at the cost of less
/// per-instruction optimization.
pub struct StencilBackend {
    isa: StencilIsa,
    /// Arena that receives every compiled block.
    arena: Arc<CodeArena>,
    /// Runtime-selected memory read helper (0 = use default SE helper).
    mem_read_fn: u64,
    /// Runtime-selected memory write helper (0 = use default SE helper).
    mem_write_fn: u64,
    /// Whether the engine is in FS (System) mode.
    fs_mode: bool,
    /// Reason the most recent `compile_block` rejected the first instruction.
    last_reject_reason: Option<&'static str>,
}

impl StencilBackend {
    /// Create a new stencil backend for the given ISA, with a private
    /// default-capacity arena. Runtimes that share one arena use
    /// [`StencilBackend::with_arena`].
    pub fn new(isa: StencilIsa) -> Self {
        Self::with_arena(isa, private_arena())
    }

    /// Create a stencil backend for `isa` that compiles into `arena`.
    pub fn with_arena(isa: StencilIsa, arena: Arc<CodeArena>) -> Self {
        Self {
            isa,
            arena,
            mem_read_fn: 0,
            mem_write_fn: 0,
            fs_mode: false,
            last_reject_reason: None,
        }
    }

    /// Create a new stencil backend for AArch64.
    pub fn new_aarch64() -> Self {
        Self::new(StencilIsa::Aarch64)
    }

    /// Create a new stencil backend for RISC-V64.
    pub fn new_riscv64() -> Self {
        Self::new(StencilIsa::Riscv64)
    }

    /// Create an AArch64 stencil backend that compiles into `arena`.
    pub fn with_arena_aarch64(arena: Arc<CodeArena>) -> Self {
        Self::with_arena(StencilIsa::Aarch64, arena)
    }
}

fn private_arena() -> Arc<CodeArena> {
    CodeArena::new(DEFAULT_ARENA_CAPACITY).expect("CodeArena: mmap failed")
}

/// Check if a 64-bit value fits in a signed 32-bit relocation.
/// Values in [0, 0x7FFFFFFF] and [0xFFFFFFFF_80000000, 0xFFFFFFFF_FFFFFFFF]
/// are representable (the latter sign-extend correctly).
#[inline]
fn fits_i32(val: u64) -> bool {
    let signed = val as i64;
    i32::try_from(signed).is_ok()
}

impl JitBackend for StencilBackend {
    fn compile_block(&mut self, pc: u64, insns: &[Instruction]) -> Option<CompiledBlock> {
        self.last_reject_reason = None;

        if self.isa != StencilIsa::Aarch64 {
            // RISC-V64 uses a separate trait (different Instruction type).
            // This JitBackend impl is AArch64-only.
            return None;
        }

        // Look up stencils and extract fields for each instruction.
        let mut entries = Vec::new();
        for (i, insn) in insns.iter().enumerate() {
            // `stencil_svc` returns EXIT_SYSCALL for the engine to dispatch,
            // which is only right in SE mode. In FS mode an SVC must enter the
            // guest's exception vector -- the dynasm backend routes it through
            // `jit_svc_entry` for exactly that, and the stencil corpus has no
            // equivalent. Hand it to the interpreter rather than turning a
            // guest syscall into an engine-level stop.
            if self.fs_mode && insn.opcode == Opcode::Svc {
                if i == 0 {
                    self.last_reject_reason = Some(data::reject::SVC_FS_MODE);
                    return None;
                }
                break;
            }

            let Some(lookup) = data::lookup_stencil_a64(insn) else {
                // Lookup returned None (no entry at all for this opcode).
                // Record so the cross-tab attributes the rejection correctly.
                if i == 0 {
                    self.last_reject_reason = Some(data::reject::OPCODE_NOT_FOUND);
                }
                return None;
            };

            // If first instruction is rejected, store reason and return None.
            // If a later instruction is rejected, compile what we have.
            let stencil = match lookup {
                StencilLookup::Found(s) => s,
                StencilLookup::Rejected(reason) => {
                    if i == 0 {
                        self.last_reject_reason = Some(reason);
                        return None;
                    }
                    break;
                }
            };

            let mut fields = fields::extract_fields_a64(insn, insn.pc);
            fields.mem_read_fn = self.mem_read_fn;
            fields.mem_write_fn = self.mem_write_fn;

            // Terminator branch stencils load HOLE_TARGET/HOLE_NEXT_PC via
            // `movabsq` (R_X86_64_64), so kernel-space targets are fine. The
            // i32 guard previously here silently rejected ~46% of FS-mode
            // blocks; see `LOAD_HOLE_64` in stencil_gen/common.h.
            //
            // Every other hole is checked against the relocation that will
            // carry it, because a 32-bit site may sign- or zero-extend and the
            // two accept different values. An unrepresentable value must be
            // rejected here; patching it anyway silently truncates the operand.
            if !compiler::stencil_holes_representable(stencil, &fields) {
                if i == 0 {
                    self.last_reject_reason = Some(data::reject::IMM_OOR);
                    return None;
                }
                break;
            }

            entries.push((stencil, fields));

            // Stop at terminators and non-leaf stencils (can't chain past them).
            // Unlike the dynasm backend, conditional-branch fall-through is not
            // yet split into a separate continuation path here: the current
            // stencil corpus still models CBZ/CBNZ/TBZ/TBNZ/B.cond as full
            // terminators. Phase 4 continuity gains are therefore dynasm-only
            // until the stencil templates are regenerated with chainable
            // taken-edge exits and non-terminating fall-through bodies.
            if stencil.is_terminator || !stencil.is_leaf {
                break;
            }
        }

        if entries.is_empty() {
            return None;
        }

        compiler::compile_block_in(&self.arena, pc, &entries)
    }

    fn name(&self) -> &str {
        "stencil"
    }

    fn set_mem_helpers(&mut self, read_fn: u64, write_fn: u64) {
        self.mem_read_fn = read_fn;
        self.mem_write_fn = write_fn;
    }

    fn set_system_mode(&mut self, fs: bool) {
        self.fs_mode = fs;
    }

    fn last_reject_reason(&self) -> Option<&'static str> {
        self.last_reject_reason
    }
}

// ── RISC-V64 stencil backend ────────────────────────────────────────────────

use helm_arch::riscv::insn::Instruction as RvInstruction;

/// Stencil JIT backend for RISC-V64.
///
/// Separate from `StencilBackend` because the `Instruction` type differs
/// (AArch64 vs RISC-V), and the stencil lookup uses string-keyed dispatch.
pub struct StencilBackendRv64 {
    arena: Arc<CodeArena>,
}

impl StencilBackendRv64 {
    pub fn new() -> Self {
        Self::with_arena(private_arena())
    }

    /// Create a backend that compiles into `arena`.
    pub fn with_arena(arena: Arc<CodeArena>) -> Self {
        Self { arena }
    }

    /// Compile a block of decoded RISC-V64 instructions into native x86-64 code.
    pub fn compile_block_rv64(
        &mut self,
        pc: u64,
        insns: &[RvInstruction],
    ) -> Option<CompiledBlock> {
        let mut entries = Vec::new();
        for (i, insn) in insns.iter().enumerate() {
            let name = insn.stencil_name()?;
            if i == 0 && name.is_empty() {
                return None;
            }

            let stencil = if let Some(s) = data::lookup_stencil_rv64(name) {
                s
            } else {
                if i == 0 {
                    return None;
                }
                break;
            };

            let fields = fields::extract_fields_rv64(insn, pc + (i as u64) * 4);

            // Range check for 32-bit relocation holes.
            if stencil.is_terminator && !fits_i32(fields.branch_target) {
                break;
            }
            if !stencil.is_terminator && !fits_i32(fields.imm as u64) {
                if i == 0 {
                    return None;
                }
                break;
            }

            entries.push((stencil, fields));

            if stencil.is_terminator || !stencil.is_leaf {
                break;
            }
        }

        if entries.is_empty() {
            return None;
        }

        compiler::compile_block_in(&self.arena, pc, &entries)
    }

    pub fn name(&self) -> &str {
        "stencil-rv64"
    }
}

impl Default for StencilBackendRv64 {
    fn default() -> Self {
        Self::new()
    }
}
