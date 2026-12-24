//! RISC-V step, exception handling and syscall dispatch for `HelmEngine`.

use super::HelmEngine;
use crate::classify::{
    classify_riscv_timing_class, predict_riscv_branch, riscv_branch_taken, riscv_probe_branch_kind,
    timing_to_probe_class,
};
use crate::se::SyscallArgs;
use crate::session::Aarch64Core;
use crate::timing_mem::riscv_timing_info_for;
use crate::{ExecMode, Isa, StopReason};
use helm_arch::{riscv_decode, riscv_execute, DecodeError};
use helm_core::{HartException, MemInterface};
use helm_probe::{probe, BranchEvent, CpuStepEvent};
use helm_timing::TimingModel;

impl<T: TimingModel> HelmEngine<T> {
    pub(crate) fn step_riscv(&mut self) -> Result<(), HartException> {
        use helm_arch::riscv_expand_c;

        let pc = self.riscv().pc;

        probe!(
            self.probes.pre_step,
            CpuStepEvent {
                pc,
                raw: 0,
                insn_class: helm_probe::InsnClass::Unknown,
                is_stub: false,
            }
        );

        // 1. Fetch: probe bits[1:0] to detect RVC (C extension) instructions.
        //    All 32-bit RISC-V instructions have bits[1:0] == 0b11.
        //    C-extension instructions have bits[1:0] != 0b11 (00, 01, or 10).
        let raw32 = self
            .memory
            .fetch32(pc)
            .map_err(|_| HartException::InstructionAccessFault { addr: pc })?;

        let (insn, insn_size) = if (raw32 & 0b11) != 0b11 {
            // 16-bit C-extension instruction — low 16 bits are the instruction
            let c = raw32 as u16;
            let i = riscv_expand_c(c, pc).map_err(|e| match e {
                DecodeError::Unknown { raw, pc } => HartException::IllegalInstruction {
                    pc,
                    raw: raw as u32,
                },
                DecodeError::Unimplemented => HartException::Unsupported,
            })?;
            (i, 2u64)
        } else {
            // 2. Decode 32-bit instruction
            let i = riscv_decode(raw32, pc).map_err(|e| match e {
                DecodeError::Unknown { raw, pc } => HartException::IllegalInstruction { pc, raw },
                DecodeError::Unimplemented => HartException::Unsupported,
            })?;
            (i, 4u64)
        };

        // 3. Execute
        // For C-ext: execute() writes PC += 4 for non-CF instructions, so we
        // must undo that and apply the correct insn_size advance instead.
        // Strategy: save PC before execute, then fix up if it was advanced by 4.
        let pc_before = self.riscv().pc;
        riscv_execute(insn, self)?;
        // If execute() advanced PC by exactly 4 (non-CF path), and this is a
        // C-ext instruction, correct the advance to 2.
        if insn_size == 2 && self.riscv().pc == pc_before.wrapping_add(4) {
            self.riscv_mut().pc = pc_before.wrapping_add(2);
        }

        let timing_class = classify_riscv_timing_class(&insn);

        probe!(
            self.probes.post_step,
            CpuStepEvent {
                pc,
                raw: raw32,
                insn_class: timing_to_probe_class(timing_class),
                is_stub: false,
            }
        );

        if insn.is_control_flow() {
            let target = self.riscv().pc;
            let taken = riscv_branch_taken(&insn, target, pc.wrapping_add(insn_size));
            self.timing
                .on_branch(taken, predict_riscv_branch(&insn, pc, target));

            probe!(
                self.probes.branch,
                BranchEvent {
                    pc,
                    target,
                    taken,
                    kind: riscv_probe_branch_kind(&insn),
                }
            );
        }

        // 4. Timing
        let info = riscv_timing_info_for::<T>(&insn, timing_class, pc);
        self.timing.on_insn(&info);

        Ok(())
    }

    pub(crate) fn handle_exception(&mut self, exc: HartException) -> StopReason {
        match exc {
            HartException::EnvironmentCall { pc: _, nr } => {
                if self.active_mode() == ExecMode::Syscall {
                    // AArch64: syscall number from X8 (passed in `nr`), args from X0-X5
                    if self.session.active_isa().unwrap_or(self.isa) == Isa::AArch64 {
                        return self.dispatch_aarch64_syscall(nr);
                    }
                    // RISC-V: dispatch through LinuxRiscv64SyscallHandler with memory access
                    return self.dispatch_riscv_syscall(nr);
                }
                StopReason::Exception(HartException::EnvironmentCall { pc: 0, nr })
            }
            HartException::Exit { code } => StopReason::Exit { code },
            HartException::WaitForInterrupt => {
                // In FS mode, WFI is a hint; resume on next run() call.
                StopReason::Quantum
            }
            HartException::DataAbort { .. } | HartException::InstructionAbort { .. } => {
                // In FS mode, these are delivered as exceptions by the step function.
                // If we get them here, the FS handler didn't catch them.
                StopReason::Exception(exc)
            }
            HartException::PsciCall { .. } => StopReason::Exception(exc),
            HartException::Unsupported => StopReason::Unsupported,
            other => {
                // Fire plugin fault callback before returning.
                let (pc, raw_insn, kind, message) = match &other {
                    HartException::IllegalInstruction { pc, raw } => (
                        *pc,
                        *raw,
                        helm_plugin::runtime::FaultKind::IllegalInstruction,
                        format!("illegal instruction at {pc:#x} (raw={raw:#010x})"),
                    ),
                    HartException::Breakpoint { pc } => {
                        let raw = self.memory.fetch32(*pc).unwrap_or(0);
                        (
                            *pc,
                            raw,
                            helm_plugin::runtime::FaultKind::Breakpoint,
                            format!("breakpoint at {pc:#x}"),
                        )
                    }
                    HartException::InstructionAddressMisaligned { addr } => (
                        *addr,
                        0,
                        helm_plugin::runtime::FaultKind::WildJump,
                        format!("instruction address misaligned: {addr:#x}"),
                    ),
                    HartException::LoadAccessFault { addr } => (
                        0,
                        0,
                        helm_plugin::runtime::FaultKind::MemoryFault,
                        format!("load access fault at {addr:#x}"),
                    ),
                    HartException::StoreAccessFault { addr } => (
                        0,
                        0,
                        helm_plugin::runtime::FaultKind::MemoryFault,
                        format!("store/AMO access fault at {addr:#x}"),
                    ),
                    HartException::InstructionAccessFault { addr } => (
                        *addr,
                        0,
                        helm_plugin::runtime::FaultKind::MemoryFault,
                        format!("instruction access fault at {addr:#x}"),
                    ),
                    _ => (
                        0,
                        0,
                        helm_plugin::runtime::FaultKind::IllegalInstruction,
                        format!("{other}"),
                    ),
                };
                self.plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx: 0,
                    pc,
                    raw: raw_insn,
                    kind,
                    message,
                    insn_count: self.insns_retired,
                    context: self.fault_arch_context(),
                });
                StopReason::Exception(other)
            }
        }
    }

    /// Dispatch one AArch64 SVC syscall to `LinuxAarch64SyscallHandler`.
    pub(crate) fn dispatch_aarch64_syscall(&mut self, nr: u64) -> StopReason {
        // Borrow arch state and handler separately — can't borrow self twice.
        let (x0, x1, x2, x3, x4, x5) = {
            let a = self
                .session
                .aarch64()
                .and_then(Aarch64Core::state)
                .expect("a64_state missing");
            (a.x[0], a.x[1], a.x[2], a.x[3], a.x[4], a.x[5])
        };
        let args = SyscallArgs {
            a0: x0,
            a1: x1,
            a2: x2,
            a3: x3,
            a4: x4,
            a5: x5,
        };

        // Fire plugin pre-syscall event
        self.plugins
            .fire_syscall(&helm_plugin::runtime::SyscallInfo {
                vcpu_idx: 0,
                number: nr,
                args: [x0, x1, x2, x3, x4, x5],
            });

        let result = if let Some(h) = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::handler_mut)
        {
            h.handle(nr, args, &mut self.memory)
        } else {
            Ok(-38) // -ENOSYS if no handler
        };

        match result {
            Ok(ret) => {
                if let Some(a) = self.session.aarch64_mut().and_then(Aarch64Core::state_mut) {
                    a.x[0] = ret as u64;
                    // Advance PC past the SVC instruction
                    a.pc = a.pc.wrapping_add(4);
                }

                // Flush SE-mode JIT TLB after memory-layout-changing syscalls.
                // brk/munmap/mmap can change the guest PA → host pointer mapping.
                #[cfg(feature = "jit")]
                {
                    use crate::se::linux_aarch64::nr;
                    // Blocks compiled from memory the guest remapped may no
                    // longer match what is there.
                    if ret >= 0 {
                        if let Some(cache) = &mut self.jit_cache {
                            let page_round = |v: u64| (v.saturating_add(0xFFF)) & !0xFFF;
                            match nr {
                                nr::MMAP => {
                                    cache.invalidate_range(ret as u64 & !0xFFF, page_round(x1));
                                }
                                nr::MUNMAP | nr::MPROTECT => {
                                    cache.invalidate_range(x0 & !0xFFF, page_round(x1));
                                }
                                nr::MREMAP => cache.flush(),
                                _ => {}
                            }
                        }
                    }
                    if matches!(
                        nr,
                        nr::BRK | nr::MUNMAP | nr::MMAP | nr::MPROTECT | nr::MREMAP
                    ) {
                        if let Some(tlb) = &mut self.jit_se_tlb {
                            tlb.flush();
                        }
                        #[cfg(feature = "jit")]
                        self.invalidate_jit_traces(
                            helm_jit::trace::exit::TraceInvalidationEvent::AddressSpaceChange,
                        );
                    }
                }

                // Fire plugin post-syscall event
                self.plugins
                    .fire_syscall_ret(&helm_plugin::runtime::SyscallRetInfo {
                        vcpu_idx: 0,
                        number: nr,
                        ret_value: ret as u64,
                    });
                StopReason::Quantum
            }
            Err(HartException::Exit { code }) => StopReason::Exit { code },
            Err(e) => StopReason::Exception(e),
        }
    }

    /// Dispatch one RISC-V `ecall` syscall via `LinuxRiscv64SyscallHandler`.
    pub(crate) fn dispatch_riscv_syscall(&mut self, nr: u64) -> StopReason {
        // RISC-V Linux: a0–a5 = x10–x15, nr = x17
        let args = SyscallArgs {
            a0: self.riscv().iregs[10],
            a1: self.riscv().iregs[11],
            a2: self.riscv().iregs[12],
            a3: self.riscv().iregs[13],
            a4: self.riscv().iregs[14],
            a5: self.riscv().iregs[15],
        };

        // Use split-borrow: take handler out temporarily, call it with &mut memory,
        // then put it back. This avoids borrowing self mutably twice.
        let result = if let Some(mut handler) = self.riscv_mut().syscall_handler.take() {
            let r = handler.handle(nr, args, &mut self.memory);
            self.riscv_mut().syscall_handler = Some(handler);
            r
        } else {
            Ok(-38) // -ENOSYS
        };

        match result {
            Ok(ret) => {
                self.riscv_mut().iregs[10] = ret as u64;
                // ECALL does not advance PC automatically; execute.rs returns
                // Err(EnvironmentCall) before advancing, so we advance here.
                self.riscv_mut().pc = self.riscv().pc.wrapping_add(4);
                #[cfg(feature = "jit")]
                {
                    if matches!(nr, 214 | 215 | 222) {
                        self.invalidate_jit_traces(
                            helm_jit::trace::exit::TraceInvalidationEvent::AddressSpaceChange,
                        );
                    }
                }
                StopReason::Quantum
            }
            Err(HartException::Exit { code }) => StopReason::Exit { code },
            Err(e) => self.handle_exception(e),
        }
    }
}
