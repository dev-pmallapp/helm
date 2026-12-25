#[cfg(test)]
use super::FS_JIT_FETCH_TRANSLATIONS;
use crate::session::Aarch64Core;
use crate::ExecMode;
use crate::HelmEngine;
use helm_arch::aarch64::mmu;
use helm_arch::aarch64::mmu::MmuAccess;
use helm_arch::aarch64::mmu::MmuConfig;
use helm_arch::aarch64_decode;
use helm_core::AccessType;
use helm_core::MemInterface;
use helm_timing::TimingModel;
impl<T: TimingModel> HelmEngine<T> {
    /// Start loading the block-cache lines the dispatch of `next_pc` will
    /// probe (#126). `last` is the key of the previous block start: on its
    /// virtual page the code comes from the same physical page, elsewhere the
    /// fetch cache is asked. A wrong guess, such as a PC an interrupt is about
    /// to replace, only wastes the loads; nothing a lookup returns changes.
    #[inline]
    pub(super) fn prefetch_next_dispatch(
        &self,
        last: Option<helm_jit::cache::BlockKey>,
        next_pc: u64,
    ) {
        let (Some(cache), Some(last)) = (self.jit_cache.as_ref(), last) else {
            return;
        };
        let page =
            if last.page == helm_jit::cache::BlockKey::UNTAGGED || (next_pc ^ last.pc) >> 12 == 0 {
                Some(last.page)
            } else {
                self.peek_aarch64_jit_fetch_page(next_pc)
            };
        if let Some(page) = page {
            cache.prefetch(helm_jit::cache::BlockKey::tagged(next_pc, page));
        }
    }

    /// The physical page the active vCPU's fetch cache maps `va` to, if it
    /// holds `va`'s page: a guess for prefetching, not a translation (#126).
    /// Before `build_aarch64_jit_dispatch_context` the cache may still be
    /// keyed for an earlier translation regime; a stale answer only makes the
    /// guess wrong.
    #[inline]
    pub(super) fn peek_aarch64_jit_fetch_page(&self, va: u64) -> Option<u64> {
        let board = self.session.aarch64()?.machine()?;
        let vcpu = board.vcpus.get(self.active_fs_vcpu)?;
        vcpu.fs.jit_fetch.lookup(va).map(|pa| pa >> 12)
    }

    /// Translate `va` for instruction fetch through the active vCPU's TLB, as
    /// the interpreter's fetch does. Identity while the MMU is off; `None` when
    /// the translation faults.
    /// The physical address a dispatch at `va` fetches from, for its block key.
    /// Answered from the vCPU's [`crate::fs::JitFetchCache`] when it holds the
    /// page; that is sound only here, after `build_aarch64_jit_dispatch_context`
    /// has brought the cache's key up to date for this dispatch.
    pub(super) fn translate_aarch64_jit_dispatch_fetch(&mut self, va: u64) -> Option<u64> {
        self.translate_aarch64_jit_fetch_with(va, true)
    }

    pub(super) fn translate_aarch64_jit_fetch(&mut self, va: u64) -> Option<u64> {
        self.translate_aarch64_jit_fetch_with(va, false)
    }

    /// Translate an instruction fetch at `va`. With `cached`, consult and fill
    /// the vCPU's fetch cache, except while an MMU probe is listening: it must
    /// see every translation.
    #[inline]
    pub(super) fn translate_aarch64_jit_fetch_with(
        &mut self,
        va: u64,
        cached: bool,
    ) -> Option<u64> {
        let active_fs_vcpu = self.active_fs_vcpu;
        let mmu_probed = self.probes.mmu.has_listeners();
        let cached = cached && !mmu_probed;
        let (pa, mmu_stats) = {
            let board = self
                .session
                .aarch64_mut()
                .and_then(Aarch64Core::machine_mut)?;
            let vcpu_idx = active_fs_vcpu.min(board.vcpus.len().saturating_sub(1));
            let vcpu = &mut board.vcpus[vcpu_idx];
            if cached {
                if let Some(pa) = vcpu.fs.jit_fetch.lookup(va) {
                    return Some(pa);
                }
            }
            let mmu_cfg = MmuConfig::from_arch(&vcpu.arch);
            if mmu_cfg.mmu_enabled() {
                let before = mmu_probed.then(|| vcpu.fs.tlb.stats());
                #[cfg(test)]
                FS_JIT_FETCH_TRANSLATIONS.with(|n| n.set(n.get() + 1));
                let result = mmu::translate_cfg(
                    &mmu_cfg,
                    va,
                    MmuAccess::Execute,
                    board.sys_mem.as_mut(),
                    Some(&mut vcpu.fs.tlb),
                )
                .ok();
                let after = before.map(|_| vcpu.fs.tlb.stats());
                let pa = result?;
                if cached {
                    vcpu.fs.jit_fetch.insert(va, pa);
                }
                (pa, before.zip(after))
            } else {
                (va, None)
            }
        };
        if let Some((before, after)) = mmu_stats {
            self.emit_mmu_translate_event(va, MmuAccess::Execute, before, after);
        }
        Some(pa)
    }

    pub(super) fn fetch_aarch64_jit_word(&mut self, pc: u64) -> Option<u32> {
        if self.active_mode() != ExecMode::System {
            return self.memory.fetch32(pc).ok();
        }

        let pa = self.translate_aarch64_jit_fetch(pc)?;
        let board = self
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)?;
        board
            .sys_mem
            .read(pa, 4, AccessType::Load)
            .ok()
            .map(|word| word as u32)
    }

    pub(super) fn decode_aarch64_jit_block(&mut self, pc: u64) -> Vec<helm_arch::Aarch64Insn> {
        // Reuse the decode buffer to avoid per-miss or per-promotion allocation.
        let mut insns = std::mem::take(&mut self.jit_decode_buf);
        insns.clear();
        let mut decode_pc = pc;
        let fs_mode = self.active_mode() == ExecMode::System;
        // The compiled backends treat a PAC hint as a NOP, which is right only
        // when no architected PAC algorithm is advertised (#295).
        let pac_hints_are_nops = self
            .aarch64_state_for_current_context()
            .is_none_or(|a| !helm_arch::aarch64::pauth::PauthFeatures::of(a).is_architected());
        for _ in 0..helm_jit::block::MAX_BLOCK_INSNS {
            // An FS block is keyed by the physical page of its first
            // instruction, and the next virtual page may sit in any frame.
            if fs_mode && decode_pc != pc && decode_pc & 0xFFF == 0 {
                break;
            }
            let Some(raw) = self.fetch_aarch64_jit_word(decode_pc) else {
                break;
            };
            match aarch64_decode(raw, decode_pc) {
                // LDTR/STTR check EL0 permissions at EL1 (issue #38); the
                // compiled memory paths check only the current level's, so
                // the block ends before one and the interpreter takes it.
                Ok(insn) if fs_mode && insn.unprivileged => break,
                // An architected PAC hint signs or authenticates: interpret it.
                Ok(insn)
                    if !pac_hints_are_nops
                        && insn.opcode == helm_arch::aarch64::insn::Opcode::PacHint =>
                {
                    break
                }
                Ok(insn) => {
                    let terminates_block = if self.active_mode() == ExecMode::System {
                        Self::is_aarch64_jit_fs_block_terminator(&insn)
                    } else {
                        Self::is_aarch64_jit_block_terminator(&insn)
                    };
                    insns.push(insn);
                    decode_pc += 4;
                    if terminates_block {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        insns
    }
}
