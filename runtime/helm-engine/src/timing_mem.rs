//! Timing-model memory hierarchy and per-ISA timing-info builders.

use crate::aarch64_decode_cache::DecodedAarch64Insn;
use crate::timing_operands::{
    aarch64_timing_dst_regs, aarch64_timing_src_regs, riscv_timing_dst_regs, riscv_timing_src_regs,
};
use helm_timing::{MemAccess, TimingInsnClass, TimingInsnInfo, TimingModel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingCacheConfig {
    pub size_bytes: usize,
    pub assoc: usize,
    pub line_size: usize,
}

impl TimingCacheConfig {
    pub const fn new(size_bytes: usize, assoc: usize, line_size: usize) -> Self {
        Self {
            size_bytes,
            assoc,
            line_size,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingMemModelConfig {
    pub l1d: TimingCacheConfig,
    pub l2: TimingCacheConfig,
}

impl Default for TimingMemModelConfig {
    fn default() -> Self {
        Self {
            l1d: TimingCacheConfig::new(32 * 1024, 8, 64),
            l2: TimingCacheConfig::new(256 * 1024, 8, 64),
        }
    }
}

pub(crate) struct TimingCacheLevel {
    tags: Box<[u64]>,
    counts: Box<[u16]>,
    assoc: usize,
    num_sets: usize,
    line_bits: u32,
    set_bits: u32,
}

impl TimingCacheLevel {
    fn new(total_size: usize, assoc: usize, line_size: usize) -> Self {
        let assoc = assoc.max(1);
        let line_size = line_size.next_power_of_two().max(1);
        let num_sets = (total_size / (assoc * line_size))
            .next_power_of_two()
            .max(1);
        Self {
            tags: vec![0; num_sets * assoc].into_boxed_slice(),
            counts: vec![0; num_sets].into_boxed_slice(),
            assoc,
            num_sets,
            line_bits: line_size.trailing_zeros(),
            set_bits: num_sets.trailing_zeros(),
        }
    }

    fn access(&mut self, addr: u64) -> bool {
        let set_idx = ((addr >> self.line_bits) as usize) & (self.num_sets - 1);
        let tag = addr >> (self.line_bits + self.set_bits);
        let count = usize::from(self.counts[set_idx]);
        let base = set_idx * self.assoc;
        let set = &mut self.tags[base..base + self.assoc];

        for pos in 0..count {
            if set[pos] == tag {
                if pos > 0 {
                    set[..=pos].rotate_right(1);
                }
                return true;
            }
        }

        if count < self.assoc {
            if count > 0 {
                set[..=count].rotate_right(1);
            }
            self.counts[set_idx] += 1;
        } else if self.assoc > 1 {
            set.copy_within(0..self.assoc - 1, 1);
        }
        set[0] = tag;
        false
    }
}

pub(crate) struct TimingMemModel {
    l1d: TimingCacheLevel,
    l2: TimingCacheLevel,
}

impl TimingMemModel {
    pub(crate) fn new(config: TimingMemModelConfig) -> Self {
        Self {
            l1d: TimingCacheLevel::new(
                config.l1d.size_bytes,
                config.l1d.assoc,
                config.l1d.line_size,
            ),
            l2: TimingCacheLevel::new(config.l2.size_bytes, config.l2.assoc, config.l2.line_size),
        }
    }

    pub(crate) fn access(
        &mut self,
        addr: u64,
        size: usize,
        is_store: bool,
        is_atomic: bool,
    ) -> MemAccess {
        if is_atomic {
            return MemAccess {
                addr,
                size,
                is_store,
                hit_l1: false,
                hit_l2: false,
            };
        }

        let hit_l1 = self.l1d.access(addr);
        let hit_l2 = !hit_l1 && self.l2.access(addr);
        MemAccess {
            addr,
            size,
            is_store,
            hit_l1,
            hit_l2,
        }
    }
}

#[inline(always)]
pub(crate) fn estimate_timing_mem_access(
    timing_mem_model: &mut TimingMemModel,
    addr: u64,
    size: usize,
    is_store: bool,
    is_atomic: bool,
) -> MemAccess {
    timing_mem_model.access(addr, size, is_store, is_atomic)
}

#[inline(always)]
pub(crate) fn aarch64_timing_info_for<T: TimingModel>(
    decoded: &DecodedAarch64Insn,
    pc: u64,
) -> TimingInsnInfo {
    let mut info = TimingInsnInfo::new_basic(
        pc,
        decoded.timing_class,
        decoded.is_branch,
        decoded.timing_is_load,
        decoded.timing_is_store,
        decoded.timing_is_fp,
    );

    if T::model_caps().needs_operand_timing {
        let (src_regs, src_reg_count) = aarch64_timing_src_regs(&decoded.insn);
        let (dst_regs, dst_reg_count) = aarch64_timing_dst_regs(&decoded.insn);
        info.src_regs = src_regs;
        info.src_reg_count = src_reg_count;
        info.dst_regs = dst_regs;
        info.dst_reg_count = dst_reg_count;
    }

    info
}

#[inline(always)]
pub(crate) fn riscv_timing_info_for<T: TimingModel>(
    insn: &helm_arch::riscv::Instruction,
    timing_class: TimingInsnClass,
    pc: u64,
) -> TimingInsnInfo {
    let mut info = TimingInsnInfo::new_basic(
        pc,
        timing_class,
        insn.is_control_flow(),
        matches!(timing_class, TimingInsnClass::Load),
        matches!(timing_class, TimingInsnClass::Store),
        matches!(
            timing_class,
            TimingInsnClass::FpAlu | TimingInsnClass::SimdAlu
        ),
    );

    if T::model_caps().needs_operand_timing {
        let (src_regs, src_reg_count) = riscv_timing_src_regs(insn);
        let (dst_regs, dst_reg_count) = riscv_timing_dst_regs(insn);
        info.src_regs = src_regs;
        info.src_reg_count = src_reg_count;
        info.dst_regs = dst_regs;
        info.dst_reg_count = dst_reg_count;
    }

    info
}
