//! `ExecContext` implementation for `HelmEngine`.

use super::HelmEngine;
use crate::timing_mem::estimate_timing_mem_access;
use helm_core::{AccessType, ExecContext, MemFault, MemInterface};
use helm_timing::TimingModel;

// ── ExecContext impl for HelmEngine<T> ───────────────────────────────────────

impl<T: TimingModel> ExecContext for HelmEngine<T> {
    #[inline(always)]
    fn read_int_reg(&self, idx: usize) -> u64 {
        self.riscv().iregs[idx]
    }

    #[inline(always)]
    fn write_int_reg(&mut self, idx: usize, val: u64) {
        if idx != 0 {
            self.riscv_mut().iregs[idx] = val;
        }
    }

    #[inline(always)]
    fn read_float_reg_bits(&self, idx: usize) -> u64 {
        self.riscv().fregs[idx]
    }

    #[inline(always)]
    fn write_float_reg_bits(&mut self, idx: usize, val: u64) {
        self.riscv_mut().fregs[idx] = val;
    }

    #[inline(always)]
    fn read_csr(&self, addr: u16) -> u64 {
        self.riscv().csrs[addr as usize]
    }

    #[inline(always)]
    fn write_csr(&mut self, addr: u16, val: u64) {
        self.riscv_mut().csrs[addr as usize] = val;
    }

    #[inline(always)]
    fn read_pc(&self) -> u64 {
        self.riscv().pc
    }

    #[inline(always)]
    fn write_pc(&mut self, val: u64) {
        self.riscv_mut().pc = val;
    }

    #[inline(always)]
    fn read_mem(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let val = self.memory.read(addr, size, ty)?;
        if matches!(ty, AccessType::Load | AccessType::Atomic) {
            let access = estimate_timing_mem_access(
                &mut self.timing_mem_model,
                addr,
                size,
                false,
                ty == AccessType::Atomic,
            );
            self.timing.on_mem_access(&access);
        }
        Ok(val)
    }

    #[inline(always)]
    fn write_mem(
        &mut self,
        addr: u64,
        size: usize,
        val: u64,
        ty: AccessType,
    ) -> Result<(), MemFault> {
        self.memory.write(addr, size, val, ty)?;
        if matches!(ty, AccessType::Store | AccessType::Atomic) {
            let access = estimate_timing_mem_access(
                &mut self.timing_mem_model,
                addr,
                size,
                true,
                ty == AccessType::Atomic,
            );
            self.timing.on_mem_access(&access);
        }
        Ok(())
    }
}
