//! Memory interface wrapper that records the accesses of one instruction.

use helm_core::{AccessType, MemFault, MemInterface};
use helm_memory::FlatMem;

// ── InstrumentedMem ──────────────────────────────────────────────────────────

/// Maximum memory accesses recorded per instruction. 16 covers paired
/// load/store and basic SIMD (LD1/ST1 up to 4-register). SVE/SME with
/// wider vectors may exceed this — those accesses are silently dropped
/// since we don't yet instrument SVE element-wise.
pub(crate) const MAX_INSTRUMENTED_ACCESSES: usize = 16;

/// Stack-allocated memory access recorder for the plugin system.
///
/// Wraps `&mut FlatMem`, delegates all accesses, and records up to
/// `MAX_INSTRUMENTED_ACCESSES` entries for post-execute callback dispatch.
pub(crate) struct InstrumentedMem<'a> {
    inner: &'a mut FlatMem,
    records: [MemAccessRecord; MAX_INSTRUMENTED_ACCESSES],
    count: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct MemAccessRecord {
    pub(crate) vaddr: u64,
    pub(crate) size: u8,
    pub(crate) is_store: bool,
    pub(crate) is_atomic: bool,
    pub(crate) value_before: Option<u64>,
    pub(crate) value_after: Option<u64>,
}

impl Default for MemAccessRecord {
    fn default() -> Self {
        Self {
            vaddr: 0,
            size: 0,
            is_store: false,
            is_atomic: false,
            value_before: None,
            value_after: None,
        }
    }
}

impl<'a> InstrumentedMem<'a> {
    pub(crate) fn new(inner: &'a mut FlatMem) -> Self {
        Self {
            inner,
            records: [MemAccessRecord::default(); MAX_INSTRUMENTED_ACCESSES],
            count: 0,
        }
    }

    fn push(&mut self, rec: MemAccessRecord) {
        if self.count < MAX_INSTRUMENTED_ACCESSES {
            self.records[self.count] = rec;
            self.count += 1;
        }
    }

    pub(crate) fn recorded(&self) -> &[MemAccessRecord] {
        &self.records[..self.count]
    }
}

impl<'a> MemInterface for InstrumentedMem<'a> {
    fn read(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let is_atomic = ty == AccessType::Atomic;
        let val = self.inner.read(addr, size, ty)?;
        self.push(MemAccessRecord {
            vaddr: addr,
            size: size as u8,
            is_store: false,
            is_atomic,
            value_before: Some(val),
            value_after: None,
        });
        Ok(val)
    }

    fn write(&mut self, addr: u64, size: usize, val: u64, ty: AccessType) -> Result<(), MemFault> {
        let is_atomic = ty == AccessType::Atomic;
        self.inner.write(addr, size, val, ty)?;
        self.push(MemAccessRecord {
            vaddr: addr,
            size: size as u8,
            is_store: true,
            is_atomic,
            value_before: None,
            value_after: Some(val),
        });
        Ok(())
    }
}
