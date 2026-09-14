//! Pluggable JIT backend trait.
//!
//! Backends compile sequences of decoded AArch64 instructions into native
//! x86-64 machine code blocks. The compiled code follows a fixed calling
//! convention:
//!
//! - `rdi` = pointer to flat register array (`[u64; 48]`)
//! - `rsi` = pointer to `FlatMem` (passed through to memory helpers)
//! - Returns exit code in `rax` (`EXIT_*` constants from `block.rs`)

use helm_arch::aarch64::insn::Instruction;

use crate::block::CompiledBlock;

/// Trait for JIT compilation backends.
///
/// Implementors translate a slice of decoded AArch64 instructions starting
/// at a given guest PC into a [`CompiledBlock`] of native x86-64 machine code.
pub trait JitBackend: Send {
    /// Compile a block of decoded AArch64 instructions into native code.
    ///
    /// # Arguments
    /// - `pc`: guest PC at the start of the block
    /// - `insns`: slice of pre-decoded instructions starting at `pc`
    ///
    /// # Returns
    /// - `Some(CompiledBlock)` on success (at least one instruction compiled)
    /// - `None` if the first instruction is unsupported
    fn compile_block(&mut self, pc: u64, insns: &[Instruction]) -> Option<CompiledBlock>;

    /// Human-readable name of this backend (e.g. `"dynasm"`, `"cranelift"`).
    fn name(&self) -> &str;

    /// Set the runtime-selected memory helper function pointers.
    ///
    /// Called by the JIT dispatch loop before compilation so that backends
    /// that patch helper addresses at compile time (stencil) use the correct
    /// helpers for the current execution mode (SE vs FS).
    fn set_mem_helpers(&mut self, _read_fn: u64, _write_fn: u64) {}

    /// Tell the backend whether the engine is running in FS (System) mode.
    ///
    /// Called by the JIT dispatch loop alongside [`set_mem_helpers`]. A
    /// template whose semantics differ between SE and FS -- an SVC that the
    /// engine dispatches as a syscall versus one that must enter the guest's
    /// exception vector -- needs this to decide whether it can compile the
    /// instruction at all.
    ///
    /// [`set_mem_helpers`]: JitBackend::set_mem_helpers
    fn set_system_mode(&mut self, _fs: bool) {}

    /// Return the reason the most recent `compile_block` call rejected the
    /// first instruction, if any.  Backends that don't track reasons return
    /// `None` (the default).
    fn last_reject_reason(&self) -> Option<&'static str> {
        None
    }
}
