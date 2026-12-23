//! Tests for the JIT runtime boundary, grouped by topic.

use super::*;
use crate::arena::{CodeArena, CodeMemory};
use crate::backend::JitBackend;
use crate::block::{CompiledBlock, JitBlockFn, EXIT_END_OF_BLOCK};
use crate::cache::{BlockKey, JitCache, JitTier, PROMOTE_THRESHOLD};
use crate::helpers::{self, JitSeTlb};
use crate::regs::{REG_JIT_MEM_READ, REG_JIT_MEM_WRITE, REG_JIT_SE_TLB, REG_PC};
use crate::trace::compiler::EXIT_GUARD_BASE;
use crate::trace::compiler::{CompiledTrace, GuardExit};
use crate::trace::exit::TraceCache;
use crate::trace::recorder::TraceRecorder;
use helm_arch::aarch64::insn::{Instruction, Opcode};
use helm_arch::Aarch64Insn;
use helm_memory::FlatMem;
use helm_stats::JitPerfStats;
use std::sync::Arc;

/// Assert a `PerfCounter` value — no-op without `stats` feature because
/// `PerfCounter::get()` always returns 0 in noop mode.
macro_rules! assert_stat_eq {
    ($counter:expr, $expected:expr) => {{
        #[cfg(feature = "stats")]
        assert_eq!($counter.get(), $expected);
        #[cfg(not(feature = "stats"))]
        let _ = $expected;
    }};
}

mod config;
mod dispatch;
mod fallback;
mod promotion;
mod trace;

#[allow(unsafe_code)]
unsafe extern "C" fn test_block(_regs: *mut u64, _mem: *mut u8) -> u64 {
    EXIT_END_OF_BLOCK
}

#[allow(unsafe_code)]
unsafe extern "C" fn test_guard_block(_regs: *mut u64, _mem: *mut u8) -> u64 {
    EXIT_GUARD_BASE
}

fn make_test_block(pc: u64, insn_count: u32) -> CompiledBlock {
    #[allow(unsafe_code)]
    unsafe {
        let entry: JitBlockFn = test_block;
        CompiledBlock::new((), entry, pc, insn_count)
    }
}

fn make_test_guard_block(pc: u64, insn_count: u32) -> CompiledBlock {
    #[allow(unsafe_code)]
    unsafe {
        let entry: JitBlockFn = test_guard_block;
        CompiledBlock::new((), entry, pc, insn_count)
    }
}

fn make_test_trace(pc: u64, insn_count: u32) -> CompiledTrace {
    CompiledTrace {
        block: make_test_block(pc, insn_count),
        start_pc: pc,
        guards: vec![GuardExit {
            guard_id: 0,
            exit_pc: pc + 4,
            retired_guest_insns: insn_count,
            miss_count: 0,
        }],
        insn_count,
    }
}

fn make_test_guard_trace(pc: u64, insn_count: u32, miss_count: u32) -> CompiledTrace {
    CompiledTrace {
        block: make_test_guard_block(pc, insn_count),
        start_pc: pc,
        guards: vec![GuardExit {
            guard_id: 0,
            exit_pc: pc + 0x20,
            retired_guest_insns: insn_count,
            miss_count,
        }],
        insn_count,
    }
}

fn make_add(pc: u64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::AddImm;
    insn.pc = pc;
    insn
}

fn make_bcond(pc: u64, target_pc: u64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::BCond;
    insn.pc = pc;
    insn.imm = target_pc.wrapping_sub(pc) as i64;
    insn
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Quantum,
    Exit,
}

struct MockHost {
    stats: JitPerfStats,
    retired: u64,
    batch_result: Stop,
    batch_consumed: u64,
    last_batch_limit: Option<u64>,
    prepare_calls: u32,
    restore_calls: u32,
    restore_result: Result<(), Stop>,
}

impl JitRuntimeHost for MockHost {
    type StopReason = Stop;

    fn jit_stats(&self) -> &JitPerfStats {
        &self.stats
    }

    fn insns_retired(&self) -> u64 {
        self.retired
    }

    fn run_interpreter_batch(&mut self, max_insns: u64) -> Self::StopReason {
        self.last_batch_limit = Some(max_insns);
        self.retired = self
            .retired
            .saturating_add(self.batch_consumed.min(max_insns));
        self.batch_result
    }

    fn is_resumable_stop(stop: &Self::StopReason) -> bool {
        matches!(stop, Stop::Quantum)
    }

    fn prepare_interpreter_fallback(&mut self, flat_regs: &mut [u64], retired_insns: u64) {
        self.prepare_calls = self.prepare_calls.saturating_add(1);
        self.retired = self.retired.saturating_add(retired_insns);
        flat_regs[0] = 0xCAFE;
    }

    fn restore_jit_state_after_interpreter(
        &mut self,
        flat_regs: &mut [u64],
    ) -> Result<(), Self::StopReason> {
        self.restore_calls = self.restore_calls.saturating_add(1);
        if self.restore_result.is_ok() {
            flat_regs[0] = 0xBEEF;
        }
        self.restore_result
    }

    fn record_interpreter_fallback(&mut self, _consumed: u64, _reason: Option<&'static str>) {}
}

struct MockBackend {
    result: Option<CompiledBlock>,
}

impl JitBackend for MockBackend {
    fn compile_block(&mut self, _pc: u64, _insns: &[Aarch64Insn]) -> Option<CompiledBlock> {
        self.result.take()
    }

    fn name(&self) -> &str {
        "mock"
    }
}
