use super::regime::HCR_E2H;
use super::stage2::stage2_permissions;
use super::*;
use helm_core::{AccessType, MemFault, MemInterface};

// -----------------------------------------------------------------------
// Test memory: sparse physical memory backed by a HashMap.
// -----------------------------------------------------------------------

struct TestMem {
    data: std::collections::HashMap<u64, u64>,
}

impl TestMem {
    fn new() -> Self {
        Self {
            data: std::collections::HashMap::new(),
        }
    }

    /// Store a u64 at the given physical address (8-byte aligned).
    fn store_u64(&mut self, addr: u64, val: u64) {
        self.data.insert(addr, val);
    }
}

impl MemInterface for TestMem {
    fn read(&mut self, addr: u64, size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        if size == 8 {
            Ok(*self.data.get(&addr).unwrap_or(&0))
        } else {
            Ok(0)
        }
    }

    fn write(
        &mut self,
        _addr: u64,
        _size: usize,
        _val: u64,
        _ty: AccessType,
    ) -> Result<(), MemFault> {
        Ok(())
    }
}

// -----------------------------------------------------------------------
// Helpers to construct arch state with MMU on / off.
// -----------------------------------------------------------------------

fn make_state_mmu_off() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.sctlr_el1 = 0; // MMU off
    a
}

fn make_state_mmu_on() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.sctlr_el1 = 1; // MMU on (bit 0 = M)
    a.current_el = 1;
    a
}

fn map_lower_l3_page(
    a: &mut Aarch64ArchState,
    mem: &mut TestMem,
    va: u64,
    page_pa: u64,
    leaf_extra: u64,
) {
    a.tcr_el1 = (a.tcr_el1 & !((0x3Fu64 << 16) | 0x3F)) | 25 | (25 << 16);
    let l1_base: u64 = 0x1_0000;
    let l2_table: u64 = 0x2_0000;
    let l3_table: u64 = 0x3_0000;
    a.ttbr0_el1 = l1_base;

    let l1_index = ((va >> 30) & 0x1FF) * 8;
    let l2_index = ((va >> 21) & 0x1FF) * 8;
    let l3_index = ((va >> 12) & 0x1FF) * 8;

    mem.store_u64(l1_base + l1_index, l2_table | 0x3);
    mem.store_u64(l2_table + l2_index, l3_table | 0x3);
    mem.store_u64(l3_table + l3_index, (page_pa & !0xFFF) | leaf_extra | 0x3);
}

fn map_stage2_l3_page(
    mem: &mut TestMem,
    vttbr: u64,
    l3_table: u64,
    ipa: u64,
    pa: u64,
    leaf_extra: u64,
) {
    let l2_index = ((ipa >> 21) & 0x1FF) * 8;
    let l3_index = ((ipa >> 12) & 0x1FF) * 8;
    mem.store_u64(vttbr + l2_index, l3_table | 0x3);
    mem.store_u64(l3_table + l3_index, (pa & !0xFFF) | leaf_extra | 0x3);
}

/// Map the stage-1 tables of `map_lower_l3_page` (IPA `0x1_0000`, `0x2_0000`,
/// `0x3_0000`) at stage 2, `offset` bytes away from their IPA.
fn map_stage1_tables_at_stage2(mem: &mut TestMem, vttbr: u64, l3_table: u64, offset: u64) {
    for ipa in [0x1_0000u64, 0x2_0000, 0x3_0000] {
        map_stage2_l3_page(
            mem,
            vttbr,
            l3_table,
            ipa,
            ipa + offset,
            (1 << 10) | (0b11 << 6),
        );
    }
}

mod el0_el2_regime;
mod regime;
mod stage1;
mod stage2;
mod tbi;
mod tlb;
