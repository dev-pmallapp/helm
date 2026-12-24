use crate::HelmEngine;
use helm_arch::aarch64_decode;
use helm_jit::regs;
use helm_jit::runtime::plan_aarch64_trace_recording;
use helm_jit::runtime::record_aarch64_trace_candidate;
use helm_jit::runtime::TraceRecordPlan;
use helm_probe::probe;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
    #[cfg(feature = "jit")]
    pub(super) fn maybe_note_aarch64_trace_candidate(&mut self, start_pc: u64, next_pc: u64) {
        let should_decode = {
            let recorder = self
                .jit_trace_recorder
                .get_or_insert_with(helm_jit::trace::recorder::TraceRecorder::default);
            plan_aarch64_trace_recording(recorder, start_pc, next_pc)
                == TraceRecordPlan::DecodeCurrentBlock
        };
        if !should_decode {
            return;
        }

        let insns = self.decode_aarch64_jit_block(start_pc);
        let recorder = self
            .jit_trace_recorder
            .as_mut()
            .expect("trace recorder should remain available");
        let trace_result = record_aarch64_trace_candidate(
            recorder,
            self.jit_trace_cache.as_mut(),
            &self.jit_stats,
            &insns,
        );
        if let helm_jit::runtime::TraceRecordResult::Compiled {
            start_pc,
            insn_count,
        } = trace_result
        {
            helm_probe::update_probe_insn_count(self.insns_retired);
            probe!(
                self.jit_probes.trace_compile,
                helm_probe::JitTraceCompileEvent {
                    start_pc,
                    insn_count,
                    guard_count: 0, // not available at this level
                }
            );
        }

        self.jit_decode_buf = insns;
    }

    /// Decode a block for a verification report.
    ///
    /// Re-fetches the raw words through the same path the JIT fetcher uses, so
    /// an FS block is read through the active vCPU's MMU. Returns an empty
    /// vector if the block can no longer be fetched; a report without a
    /// disassembly is still better than no report.
    pub(super) fn describe_aarch64_jit_block(
        &mut self,
        pc: u64,
        insn_count: usize,
    ) -> Vec<helm_probe::JitVerifyInsn> {
        let mut out = Vec::with_capacity(insn_count);
        for i in 0..insn_count {
            let insn_pc = pc + (i as u64) * 4;
            let Some(raw) = self.fetch_aarch64_jit_word(insn_pc) else {
                break;
            };
            let (opcode, sf) = match aarch64_decode(raw, insn_pc) {
                Ok(insn) => (format!("{:?}", insn.opcode), insn.sf),
                Err(_) => ("<undecodable>".to_string(), false),
            };
            out.push(helm_probe::JitVerifyInsn {
                pc: insn_pc,
                raw,
                opcode,
                sf,
            });
        }
        out
    }

    /// Re-run a just-executed JIT block through the interpreter and compare
    /// architectural state. Returns `true` if anything disagreed.
    ///
    /// Restores the JIT's post-block state before returning either way, so a
    /// caller that does not want to stop can carry on exactly as before. Note
    /// the state restored on mismatch is the *JIT's*, i.e. the wrong one —
    /// that is what `verify_stop` exists to avoid.
    ///
    /// Only general-purpose registers, SP, PC and NZCV are compared. A block
    /// that wrote the wrong value to memory is invisible here until something
    /// reads it back.
    pub(super) fn verify_aarch64_jit_block(
        &mut self,
        pc: u64,
        snapshot: [u64; regs::REG_COUNT],
        flat_regs: &mut [u64; regs::REG_COUNT],
        retired_before: u64,
        retired: u64,
        cached_tier: helm_jit::cache::JitTier,
    ) -> bool {
        static REG_NAMES: [&str; 31] = [
            "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
            "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25",
            "x26", "x27", "x28", "x29", "x30",
        ];

        let jit_regs: [u64; 31] = {
            let mut x = [0u64; 31];
            x.copy_from_slice(&flat_regs[regs::REG_X0..regs::REG_X0 + 31]);
            x
        };
        let jit_sp = flat_regs[regs::REG_SP];
        let jit_pc = flat_regs[regs::REG_PC];
        let jit_nzcv = flat_regs[regs::REG_NZCV];
        let blk_insns = retired.saturating_sub(retired_before);

        // Restore pre-block state, then describe the block from there: the
        // fetcher translates through the arch state it finds, and block entry
        // is the context the block was actually compiled under.
        let mut check_regs = snapshot;
        self.commit_aarch64_jit_state(&mut check_regs, 0);
        let insns = self.describe_aarch64_jit_block(pc, blk_insns as usize);

        let _stop = self.run(blk_insns);
        let interp_state = self.rebuild_aarch64_jit_flat_state();

        let mut mismatched = false;
        if let Some(ref interp) = interp_state {
            let mut mismatches = Vec::new();
            for i in 0..31 {
                if jit_regs[i] != interp[regs::REG_X0 + i] {
                    mismatches.push(helm_probe::JitVerifyMismatch {
                        name: REG_NAMES[i],
                        jit_val: jit_regs[i],
                        interp_val: interp[regs::REG_X0 + i],
                    });
                }
            }
            if jit_sp != interp[regs::REG_SP] {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "sp",
                    jit_val: jit_sp,
                    interp_val: interp[regs::REG_SP],
                });
            }
            if jit_pc != interp[regs::REG_PC] {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "pc",
                    jit_val: jit_pc,
                    interp_val: interp[regs::REG_PC],
                });
            }
            if (jit_nzcv & 0xF000_0000) != (interp[regs::REG_NZCV] & 0xF000_0000) {
                mismatches.push(helm_probe::JitVerifyMismatch {
                    name: "nzcv",
                    jit_val: jit_nzcv,
                    interp_val: interp[regs::REG_NZCV],
                });
            }
            if !mismatches.is_empty() {
                mismatched = true;
                let backend_id = match cached_tier {
                    helm_jit::cache::JitTier::Stencil => helm_probe::JitBackendId::Stencil,
                    helm_jit::cache::JitTier::Dynasm => helm_probe::JitBackendId::Dynasm,
                };
                let disasm = if insns.is_empty() {
                    "<block not re-fetchable>".to_string()
                } else {
                    insns
                        .iter()
                        .map(|i| {
                            format!(
                                "{:#x}: {:08x} {}{}",
                                i.pc,
                                i.raw,
                                i.opcode,
                                if i.sf { "" } else { " (W-form)" }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                };
                log::warn!(
                    "jit-verify: {} mismatches at pc={:#x} ({} insns, {:?}): {} | block: {}",
                    mismatches.len(),
                    pc,
                    blk_insns,
                    backend_id,
                    mismatches
                        .iter()
                        .map(|m| format!(
                            "{}=jit:{:#x}/interp:{:#x}",
                            m.name, m.jit_val, m.interp_val
                        ))
                        .collect::<Vec<_>>()
                        .join(", "),
                    disasm
                );
                probe!(
                    self.jit_probes.verify,
                    helm_probe::JitVerifyEvent {
                        pc,
                        insn_count: blk_insns as u32,
                        backend: backend_id,
                        mismatches,
                        insns,
                    }
                );
            }
        }

        // Restore the JIT's post-block state and undo the interpreter's count.
        self.commit_aarch64_jit_state(flat_regs, retired_before);
        self.insns_retired -= blk_insns;
        mismatched
    }
}
