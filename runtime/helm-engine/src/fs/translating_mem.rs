//! `TranslatingMem`: the MMU-translating `MemInterface` for FS mode, and its
//! recording wrapper.

use helm_arch::aarch64::mmu::MmuFault;
use helm_arch::aarch64::mmu::{self, MmuAccess, MmuConfig, Tlb, TlbStats};
use helm_core::{AccessType, MemFault, MemInterface};
use helm_devices::MessageInterruptEmitter;
use helm_probe::{probe, CpuProbes};

use crate::aarch64_decode_cache::Aarch64DecodeCache;
use crate::address_space::{
    drain_all_pci_bus_remaps, process_all_virtio_pci_pending, HelmAddressSpace,
};

use super::*;

/// Memory wrapper that translates VA→PA using a snapshotted MMU config.
pub struct TranslatingMem<'a> {
    pub sys_mem: &'a mut HelmAddressSpace,
    mmu_cfg: MmuConfig,
    pub(super) tlb: &'a mut Tlb,
    decode_cache: &'a mut Aarch64DecodeCache,
    pub(super) page_table_tracker: &'a mut PageTableTracker,
    mmu_probes: Option<&'a CpuProbes>,
    pci_msi: Option<&'a MessageInterruptEmitter>,
}

#[derive(Clone, Copy)]
pub(super) struct MemAccessRecord {
    pub(super) pc: u64,
    pub(super) vaddr: u64,
    pub(super) paddr: u64,
    pub(super) size: u8,
    pub(super) is_store: bool,
    pub(super) is_atomic: bool,
    pub(super) value_before: Option<u64>,
    pub(super) value_after: Option<u64>,
}

impl Default for MemAccessRecord {
    fn default() -> Self {
        Self {
            pc: 0,
            vaddr: 0,
            paddr: 0,
            size: 0,
            is_store: false,
            is_atomic: false,
            value_before: None,
            value_after: None,
        }
    }
}

impl<'a> TranslatingMem<'a> {
    pub(super) fn new(
        sys_mem: &'a mut HelmAddressSpace,
        mmu_cfg: MmuConfig,
        tlb: &'a mut Tlb,
        decode_cache: &'a mut Aarch64DecodeCache,
        page_table_tracker: &'a mut PageTableTracker,
        mmu_probes: Option<&'a CpuProbes>,
        pci_msi: Option<&'a MessageInterruptEmitter>,
    ) -> Self {
        Self {
            sys_mem,
            mmu_cfg,
            tlb,
            decode_cache,
            page_table_tracker,
            mmu_probes,
            pci_msi,
        }
    }

    #[inline]
    pub(super) fn translate_va(&mut self, va: u64, access: MmuAccess) -> Result<u64, MemFault> {
        if !self.mmu_cfg.mmu_enabled() {
            return Ok(va);
        }
        let before = self
            .mmu_probes
            .filter(|probes| probes.mmu.has_listeners())
            .map(|_| self.tlb.stats());
        let result = mmu::translate_cfg(&self.mmu_cfg, va, access, self.sys_mem, Some(self.tlb));
        if let (Some(probes), Some(before)) = (self.mmu_probes, before) {
            emit_mmu_translate_probe(
                probes,
                va,
                access,
                MmuActivityDelta::between(before, self.tlb.stats()),
            );
        }
        result.map_err(|fault| mmu_fault_to_mem_fault(&fault, access))
    }
}

/// Convert an MMU fault to a `MemFault`, preserving the ISS for correct ESR injection.
#[inline]
pub(super) fn mmu_fault_to_mem_fault(fault: &MmuFault, access: MmuAccess) -> MemFault {
    let is_write = access.is_write();
    let iss = fault.iss_data(is_write);
    MemFault::PageFault {
        addr: fault.va,
        iss,
        target_el: fault.target_el,
        ipa: fault.ipa,
    }
}

#[inline]
pub(super) fn hpfar_from_ipa(ipa: u64) -> u64 {
    (ipa >> 12) << 4
}

#[derive(Clone, Copy)]
pub(super) struct MmuActivityDelta {
    pub(super) tlb_hit: bool,
    pub(super) tlb_miss: bool,
    pub(super) stage1_walk: bool,
    pub(super) stage2_walk: bool,
}

impl MmuActivityDelta {
    #[inline]
    pub(super) fn between(before: TlbStats, after: TlbStats) -> Self {
        Self {
            tlb_hit: after.hits > before.hits,
            tlb_miss: after.misses > before.misses,
            stage1_walk: after.stage1_walks > before.stage1_walks,
            stage2_walk: after.stage2_walks > before.stage2_walks,
        }
    }

    #[inline]
    fn is_empty(self) -> bool {
        !self.tlb_hit && !self.tlb_miss && !self.stage1_walk && !self.stage2_walk
    }
}

#[inline]
pub(super) fn mmu_access_kind(access: MmuAccess) -> helm_probe::MmuAccessKind {
    match access {
        MmuAccess::Read | MmuAccess::ReadUnpriv => helm_probe::MmuAccessKind::Read,
        MmuAccess::Write | MmuAccess::WriteUnpriv => helm_probe::MmuAccessKind::Write,
        MmuAccess::Execute => helm_probe::MmuAccessKind::Execute,
    }
}

#[inline]
pub(super) fn emit_mmu_translate_probe(
    probes: &CpuProbes,
    va: u64,
    access: MmuAccess,
    delta: MmuActivityDelta,
) {
    if !probes.mmu.has_listeners() || delta.is_empty() {
        return;
    }
    probe!(
        probes.mmu,
        helm_probe::MmuTranslateEvent {
            va,
            access: mmu_access_kind(access),
            tlb_hit: delta.tlb_hit,
            tlb_miss: delta.tlb_miss,
            stage1_walk: delta.stage1_walk,
            stage2_walk: delta.stage2_walk,
        }
    );
}

#[inline]
pub(super) fn data_abort_ec(source_el: u8, target_el: u8) -> u32 {
    if target_el > source_el {
        EC_DATA_ABORT_EL0
    } else {
        EC_DATA_ABORT_EL1
    }
}

#[inline]
pub(super) fn insn_abort_ec(source_el: u8, target_el: u8) -> u32 {
    if target_el > source_el {
        EC_INSN_ABORT_EL0
    } else {
        EC_INSN_ABORT_EL1
    }
}

impl<'a> MemInterface for TranslatingMem<'a> {
    fn read(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let (mmu_access, ty) = match ty {
            AccessType::Fetch => (MmuAccess::Execute, ty),
            // LDTR family: translated with EL0 permissions where they apply,
            // then an ordinary load to the memory system (issue #38).
            AccessType::Unprivileged => (self.mmu_cfg.unprivileged_access(false), AccessType::Load),
            _ => (MmuAccess::Read, ty),
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        let mut value = 0u64;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.translate_va(cur_addr, mmu_access)?;
            let chunk_val = self.sys_mem.read(pa, chunk, ty)?;
            value |= chunk_val << (shift * 8);
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(value)
    }

    fn write(&mut self, addr: u64, size: usize, val: u64, ty: AccessType) -> Result<(), MemFault> {
        // STTR family: translated with EL0 permissions where they apply, then
        // an ordinary store to the memory system (issue #38).
        let (mmu_access, ty) = if ty == AccessType::Unprivileged {
            (self.mmu_cfg.unprivileged_access(true), AccessType::Store)
        } else {
            (MmuAccess::Write, ty)
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.translate_va(cur_addr, mmu_access)?;
            let chunk_bits = chunk * 8;
            let chunk_mask = if chunk_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << chunk_bits) - 1
            };
            let chunk_val = (val >> (shift * 8)) & chunk_mask;
            self.decode_cache.invalidate_range(pa, chunk);
            let mmio = self.sys_mem.address_map.lookup(pa).is_some();
            self.sys_mem.write(pa, chunk, chunk_val, ty)?;
            if mmio {
                let _ = drain_all_pci_bus_remaps(self.sys_mem);
                let _ = process_all_virtio_pci_pending(self.sys_mem, self.pci_msi);
            }
            if self
                .page_table_tracker
                .note_write(self.sys_mem, &self.mmu_cfg, pa, chunk)
            {
                self.tlb.flush();
            }
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(())
    }
}

pub(super) struct InstrumentedTranslatingMem<'a> {
    inner: TranslatingMem<'a>,
    records: [MemAccessRecord; 8],
    count: usize,
    pc: u64,
}

impl<'a> InstrumentedTranslatingMem<'a> {
    pub(super) fn new(
        sys_mem: &'a mut HelmAddressSpace,
        mmu_cfg: MmuConfig,
        tlb: &'a mut Tlb,
        decode_cache: &'a mut Aarch64DecodeCache,
        page_table_tracker: &'a mut PageTableTracker,
        pc: u64,
        mmu_probes: Option<&'a CpuProbes>,
        pci_msi: Option<&'a MessageInterruptEmitter>,
    ) -> Self {
        Self {
            inner: TranslatingMem::new(
                sys_mem,
                mmu_cfg,
                tlb,
                decode_cache,
                page_table_tracker,
                mmu_probes,
                pci_msi,
            ),
            records: [MemAccessRecord::default(); 8],
            count: 0,
            pc,
        }
    }

    fn push(&mut self, rec: MemAccessRecord) {
        if self.count < self.records.len() {
            self.records[self.count] = rec;
            self.count += 1;
        }
    }

    pub(super) fn recorded(&self) -> &[MemAccessRecord] {
        &self.records[..self.count]
    }
}

impl<'a> MemInterface for InstrumentedTranslatingMem<'a> {
    fn read(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let (mmu_access, ty) = match ty {
            AccessType::Fetch => (MmuAccess::Execute, ty),
            // LDTR family: translated with EL0 permissions where they apply,
            // then an ordinary load to the memory system (issue #38).
            AccessType::Unprivileged => (
                self.inner.mmu_cfg.unprivileged_access(false),
                AccessType::Load,
            ),
            _ => (MmuAccess::Read, ty),
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        let mut value = 0u64;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.inner.translate_va(cur_addr, mmu_access)?;
            let chunk_val = self.inner.sys_mem.read(pa, chunk, ty)?;
            self.push(MemAccessRecord {
                pc: self.pc,
                vaddr: cur_addr,
                paddr: pa,
                size: chunk as u8,
                is_store: false,
                is_atomic: ty == AccessType::Atomic,
                value_before: Some(chunk_val),
                value_after: None,
            });
            value |= chunk_val << (shift * 8);
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(value)
    }

    fn write(&mut self, addr: u64, size: usize, val: u64, ty: AccessType) -> Result<(), MemFault> {
        // STTR family: translated with EL0 permissions where they apply, then
        // an ordinary store to the memory system (issue #38).
        let (mmu_access, ty) = if ty == AccessType::Unprivileged {
            (
                self.inner.mmu_cfg.unprivileged_access(true),
                AccessType::Store,
            )
        } else {
            (MmuAccess::Write, ty)
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.inner.translate_va(cur_addr, mmu_access)?;
            let old = self
                .inner
                .sys_mem
                .read(pa, chunk, AccessType::Load)
                .unwrap_or(0);
            let chunk_bits = chunk * 8;
            let chunk_mask = if chunk_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << chunk_bits) - 1
            };
            let chunk_val = (val >> (shift * 8)) & chunk_mask;
            self.inner.decode_cache.invalidate_range(pa, chunk);
            let mmio = self.inner.sys_mem.address_map.lookup(pa).is_some();
            self.inner.sys_mem.write(pa, chunk, chunk_val, ty)?;
            if mmio {
                let _ = drain_all_pci_bus_remaps(self.inner.sys_mem);
                let _ = process_all_virtio_pci_pending(self.inner.sys_mem, self.inner.pci_msi);
            }
            if self.inner.page_table_tracker.note_write(
                self.inner.sys_mem,
                &self.inner.mmu_cfg,
                pa,
                chunk,
            ) {
                self.inner.tlb.flush();
            }
            self.push(MemAccessRecord {
                pc: self.pc,
                vaddr: cur_addr,
                paddr: pa,
                size: chunk as u8,
                is_store: true,
                is_atomic: ty == AccessType::Atomic,
                value_before: Some(old),
                value_after: Some(chunk_val),
            });
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(())
    }
}
