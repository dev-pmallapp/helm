use crate::ExecMode;
use crate::FlatMem;
use crate::HelmEngine;
use crate::StopReason;
#[cfg(feature = "jit-stencil")]
use helm_arch::riscv_decode;
#[cfg(feature = "jit-stencil")]
use helm_arch::riscv_expand_c;
use helm_core::MemInterface;
use helm_jit::block::EXIT_BUDGET;
use helm_jit::block::EXIT_END_OF_BLOCK;
use helm_jit::block::EXIT_EXCEPTION;
use helm_jit::regs;
use helm_jit::runtime::execute_cache_hit;
use helm_jit::runtime::probe_block_cache;
use helm_jit::runtime::BlockCacheProbe;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
    /// Run up to `max_insns` RISC-V64 instructions using the stencil JIT backend.
    ///
    /// Supports both SE and FS modes. In FS mode, memory accesses go through
    /// the Sv39/Sv48 page table walker via `JitFsContextRv64`.
    #[cfg(feature = "jit-stencil")]
    #[allow(unsafe_code)]
    pub(super) fn run_jit_rv64(&mut self, max_insns: u64) -> StopReason {
        let cache = match self.jit_cache.as_mut() {
            Some(c) => c as *mut helm_jit::cache::JitCache,
            None => return self.run(max_insns),
        };

        let rv = match self.session.riscv() {
            Some(r) => r,
            None => return StopReason::Unsupported,
        };

        // Sync arch state -> flat register array.
        let mut flat_regs = regs::arch_to_flat_rv64(&rv.iregs, rv.pc);

        let is_fs = self.active_mode() == ExecMode::System;

        // Set up memory pointer and helper function pointers based on mode.
        let mut _rv64_fs_ctx: Option<helm_jit::helpers::JitFsContextRv64> = None;
        let mem_ptr: *mut u8;

        let (jit_mr, jit_mw) = if is_fs {
            // FS mode: create JitFsContextRv64 with SATP-derived MMU config.
            // Note: RV64 FS mode requires the board to provide sys_mem + TLB.
            // For now, fall back to interpreter if FS infrastructure isn't ready.
            return self.run(max_insns);
        } else {
            // SE mode: direct FlatMem access.
            mem_ptr = &mut self.memory as *mut FlatMem as *mut u8;
            (
                helm_jit::helpers::jit_mem_read as *const () as u64,
                helm_jit::helpers::jit_mem_write as *const () as u64,
            )
        };

        // Store helper function pointers in the reserved slots.
        const RV64_MEM_READ_SLOT: usize = 38;
        const RV64_MEM_WRITE_SLOT: usize = 39;
        flat_regs[RV64_MEM_READ_SLOT] = jit_mr;
        flat_regs[RV64_MEM_WRITE_SLOT] = jit_mw;

        let mut retired: u64 = 0;

        while retired < max_insns {
            let pc = flat_regs[regs::REG_PC_RV64];

            let cache_ref = unsafe { &mut *cache };
            if let BlockCacheProbe::Hit(hit) = probe_block_cache(cache_ref, &self.jit_stats, pc) {
                helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Hit, hit.exec_count);
                let mut budget_remaining = max_insns.saturating_sub(retired);
                let exit_code = unsafe {
                    execute_cache_hit::<dyn helm_jit::backend::JitBackend>(
                        cache_ref,
                        &self.jit_stats,
                        hit,
                        None,
                        pc,
                        None,
                        &mut flat_regs,
                        mem_ptr,
                        &mut retired,
                        &mut budget_remaining,
                    )
                };
                match exit_code {
                    EXIT_END_OF_BLOCK => continue,
                    EXIT_BUDGET => {
                        // Fewer instructions left than the block holds (#119).
                        let remaining = max_insns.saturating_sub(retired);
                        return self.handoff_rv64_jit_to_interpreter(
                            &mut flat_regs,
                            &mut retired,
                            remaining,
                            Some("budget-tail"),
                        );
                    }
                    EXIT_EXCEPTION => {
                        // Re-run the faulting load/store through the
                        // interpreter so the trap is raised by the same path
                        // interpreted execution uses (issue #698).
                        let remaining = max_insns.saturating_sub(retired);
                        return self.handoff_rv64_jit_to_interpreter(
                            &mut flat_regs,
                            &mut retired,
                            remaining,
                            Some("mem-fault"),
                        );
                    }
                    _ => break,
                }
            } else {
                helm_probe::update_probe_insn_count(self.insns_retired.saturating_add(retired));
                self.emit_jit_cache_event(pc, helm_probe::JitCacheOp::Miss, 0);
            }

            // Cache miss — decode a block of RISC-V instructions.
            log::trace!("jit-rv64: cache miss pc={pc:#x}, decoding...");
            let mut insns = Vec::new();
            let mut decode_pc = pc;
            for _ in 0..64 {
                let raw32 = match self.memory.fetch32(decode_pc) {
                    Ok(r) => r,
                    Err(_) => break,
                };

                // Handle compressed (RVC) instructions.
                let (insn, insn_size) = if (raw32 & 0b11) != 0b11 {
                    let c = raw32 as u16;
                    match riscv_expand_c(c, decode_pc) {
                        Ok(i) => (i, 2u64),
                        Err(_) => break,
                    }
                } else {
                    match riscv_decode(raw32, decode_pc) {
                        Ok(i) => (i, 4u64),
                        Err(_) => break,
                    }
                };

                let is_branch = insn.is_control_flow();
                insns.push(insn);
                decode_pc += insn_size;
                if is_branch {
                    break;
                }
            }

            if insns.is_empty() {
                // Can't decode — fall back to interpreter.
                let remaining = max_insns.saturating_sub(retired);
                return self.handoff_rv64_jit_to_interpreter(
                    &mut flat_regs,
                    &mut retired,
                    remaining,
                    Some("decode-empty"),
                );
            }

            // Try to compile the block with the RV64 stencil backend.
            log::trace!(
                "jit-rv64: decoded {} insns starting at pc={pc:#x}",
                insns.len()
            );
            let cache_ref = unsafe { &mut *cache };
            let backend = match self.jit_rv64_backend.as_mut() {
                Some(b) => b,
                None => {
                    let remaining = max_insns.saturating_sub(retired);
                    return self.handoff_rv64_jit_to_interpreter(
                        &mut flat_regs,
                        &mut retired,
                        remaining,
                        Some("backend-unavailable"),
                    );
                }
            };
            match backend.compile_block_rv64(pc, &insns) {
                Some(block) => {
                    log::trace!(
                        "jit-rv64: compiled block pc={pc:#x} insns={}",
                        block.insn_count
                    );
                    self.jit_stats.blocks_compiled.inc();
                    self.jit_stats
                        .compiled_guest_insns
                        .add(u64::from(block.insn_count));
                    cache_ref.insert(block);
                    // Loop back to execute the newly cached block.
                }
                None => {
                    // Unsupported instruction — interpreter fallback.
                    let remaining = max_insns.saturating_sub(retired);
                    return self.handoff_rv64_jit_to_interpreter(
                        &mut flat_regs,
                        &mut retired,
                        remaining,
                        Some("unsupported-start"),
                    );
                }
            }
        }

        // Sync flat regs -> arch state.
        self.commit_rv64_jit_state(&mut flat_regs, retired);

        StopReason::Quantum
    }
}
