//! Core types for the stencil (copy-and-patch) JIT backend.
//!
//! Stencils are pre-compiled x86-64 code templates with "holes" — relocations
//! that get patched at JIT time with instruction-specific values (register
//! offsets, immediates, branch targets, helper function pointers).

#![allow(missing_docs)]

use crate::helpers;

/// Which register field a hole refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegField {
    Rd,
    Rn,
    Rm,
    Ra,
    Rt,
    Rt2,
}

/// Runtime helper functions that stencils can call via function-pointer holes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperFn {
    MemRead,
    MemWrite,
}

impl HelperFn {
    /// Get the function pointer address for this helper.
    pub fn address(self) -> u64 {
        match self {
            Self::MemRead => helpers::jit_mem_read as *const () as u64,
            Self::MemWrite => helpers::jit_mem_write as *const () as u64,
        }
    }
}

/// What value to patch into a relocation hole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoleKind {
    /// Byte offset of a register in the flat array: `field_value * 8`.
    RegOffset(RegField),
    /// Sign-extend immediate from `from_bits` to 64 bits.
    ImmSext { from_bits: u8 },
    /// Zero-extend immediate to 64 bits.
    ImmZext,
    /// Address of a runtime helper function.
    Helper(HelperFn),
    /// Absolute guest PC of a branch target.
    BranchTarget,
    /// Fallthrough PC (current PC + instruction size).
    NextPc,
    /// Signed pre/post-index immediate.
    Simm,
    /// Shift amount (zero-extended).
    Shamt,
}

/// How a relocation should be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelocKind {
    /// R_X86_64_32S — absolute 32-bit *signed*: the instruction sign-extends
    /// the patched word, so the value must fit in `i32`.
    Abs32,
    /// R_X86_64_32 — absolute 32-bit *unsigned*: the instruction zero-extends
    /// the patched word (e.g. `mov eax, imm32`), so the value must fit in
    /// `u32`. Collapsing this into `Abs32` truncated any 64-bit immediate with
    /// its high half set -- `AND X0, X0, #0xFFFF_FFFF_FFFF_FFFD` became
    /// `AND X0, X0, #0x0000_0000_FFFF_FFFD` (issue #678).
    Abs32U,
    /// R_X86_64_PLT32 — PC-relative 32-bit (for `call` instructions).
    /// Value = S + A - P, where A is typically -4.
    PcRel32,
    /// R_X86_64_64 — absolute 64-bit. Used by `movabs reg, imm64` for branch
    /// targets / next-PC values that don't fit in signed 32-bit (e.g. kernel
    /// addresses in FS mode like `0xFFFF_xxxx_xxxx`).
    Abs64,
}

impl RelocKind {
    /// Number of bytes patched at the relocation site.
    #[inline]
    pub const fn patch_size(self) -> usize {
        match self {
            Self::Abs32 | Self::Abs32U | Self::PcRel32 => 4,
            Self::Abs64 => 8,
        }
    }
}

/// A single relocation record within a stencil.
#[derive(Debug, Clone, Copy)]
pub struct StencilReloc {
    /// Byte offset within the stencil's code where the value is patched
    /// (4 bytes for Abs32/PcRel32, 8 bytes for Abs64).
    pub byte_offset: u32,
    /// What value to write at this offset.
    pub hole: HoleKind,
    /// How to apply the relocation (absolute vs PC-relative, 32 vs 64 bit).
    pub kind: RelocKind,
}

/// A pre-compiled x86-64 code template for a single guest instruction.
///
/// Stencil data is `&'static` — generated at build time, zero allocation at
/// runtime. The `bytes` array contains x86-64 machine code with sentinel
/// values at relocation sites. At JIT time, bytes are memcpy'd into an
/// executable buffer and holes are patched with resolved values.
pub struct Stencil {
    /// Raw x86-64 machine code bytes.
    pub bytes: &'static [u8],
    /// Number of bytes to copy when chaining (trailing `ret` stripped).
    /// For terminators/non-leaf stencils, this equals `bytes.len()`.
    pub body_len: usize,
    /// Relocation holes to patch after copying.
    pub relocs: &'static [StencilReloc],
    /// Whether this stencil ends a basic block (branch, syscall, etc.).
    pub is_terminator: bool,
    /// Whether this stencil is a pure leaf (no stack frame, no calls/jumps
    /// to helpers). Leaf stencils can be chained by stripping the trailing
    /// `ret` and concatenating. Non-leaf stencils must use the call trampoline.
    pub is_leaf: bool,
    /// Whether this stencil reports a memory fault by returning non-zero
    /// (`MEM_FAULT`) instead of `void`. The trampoline tests the return value
    /// for these and exits the block with `EXIT_EXCEPTION` and the faulting
    /// instruction's PC; without it a faulting access is silently swallowed
    /// and the guest never enters its abort handler (issue #698).
    ///
    /// Always implies `!is_leaf`: the check lives in the trampoline.
    pub can_fault: bool,
}

/// All fields extracted from a decoded guest instruction, ready for hole
/// patching. Both AArch64 and RISC-V instructions are normalized into this
/// common representation.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodedFields {
    // Register indices (0-30 = X0-X30 / x0-x31, 31 = XZR/SP for AArch64)
    pub rd: u8,
    pub rn: u8,
    pub rm: u8,
    pub ra: u8,
    pub rt: u8,
    pub rt2: u8,

    // Immediates
    pub imm: i64,
    pub simm: i64,
    pub shamt: u8,

    // Control fields
    pub sf: u8,    // 0 = 32-bit, 1 = 64-bit
    /// `rd` names a *source* register rather than a destination -- the case
    /// for stores, where the AArch64 encoding puts Rt in the Rd field. The
    /// sf=0 upper-half re-zero must not fire for these: `STR W0, [X1]` reads
    /// X0 and writes nothing, so zeroing X0[63:32] afterwards corrupts a live
    /// register.
    pub rd_is_source: bool,
    pub shift: u8, // shift type (0=LSL, 1=LSR, 2=ASR, 3=ROR)
    pub cond: u8,  // 4-bit condition code

    // Computed addresses
    pub branch_target: u64,
    /// Guest PC of this instruction. The fault exit reports it as the abort's
    /// return address, so it must be the faulting instruction rather than the
    /// block entry or the fallthrough.
    pub pc: u64,
    pub next_pc: u64,

    // Runtime-selected memory helper addresses.
    // When non-zero, resolve_hole uses these instead of the default SE helpers.
    // Populated by the JIT dispatch loop from flat_regs[REG_JIT_MEM_READ/WRITE]
    // so FS-mode blocks call jit_fs_mem_read/write instead of jit_mem_read/write.
    pub mem_read_fn: u64,
    pub mem_write_fn: u64,
}
