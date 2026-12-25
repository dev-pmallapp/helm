//! EL0 with `HCR_EL2.{E2H,TGE} = {1,1}` belongs to the EL2&0 translation
//! regime (TTBR0_EL2/TTBR1_EL2/TCR_EL2/SCTLR_EL2), not EL1&0. Issue #177.
//!
//! `active_regime` sent every EL0 access to the EL1 arm whatever HCR_EL2 said,
//! and `mmu_enabled` read SCTLR_EL1.M, so a VHE host's user space (Linux at
//! EL2 with its processes at EL0) ran on the guest-kernel page tables, or on
//! none. Stage 2 never applies to the EL2&0 regime either.

use super::*;

const VA_EL2_ONLY: u64 = 0x1000;
const VA_EL1_ONLY: u64 = 0x2000;
const PA_EL2: u64 = 0x90_0000;
const PA_EL1: u64 = 0xA0_0000;
/// AF, AP[2:1] = 01: read/write at EL1 and EL0.
const LEAF_EL0_RW: u64 = (1 << 10) | (1 << 6);
const HCR_TGE_BIT: u64 = 1 << 27;
const HCR_VM_BIT: u64 = 1;

/// Map one 4 KiB page in a 39-bit-VA table set rooted at `root`.
fn map_page(mem: &mut TestMem, root: u64, va: u64, pa: u64) {
    let (l2, l3) = (root + 0x1000, root + 0x2000);
    mem.store_u64(root + ((va >> 30) & 0x1FF) * 8, l2 | 0x3);
    mem.store_u64(l2 + ((va >> 21) & 0x1FF) * 8, l3 | 0x3);
    mem.store_u64(l3 + ((va >> 12) & 0x1FF) * 8, pa | LEAF_EL0_RW | 0x3);
}

/// An EL0 machine whose EL2&0 tables map only `VA_EL2_ONLY` and whose EL1&0
/// tables map only `VA_EL1_ONLY`. Each regime's MMU enable bit is set, so
/// which tables get walked is decided by the regime alone.
fn el0_machine(hcr: u64) -> (Aarch64ArchState, TestMem) {
    let mut a = Aarch64ArchState::new();
    a.current_el = 0;
    a.hcr_el2 = hcr;
    a.sctlr_el1 = 1;
    a.sctlr_el2 = 1;
    a.tcr_el1 = 25 | (25 << 16);
    a.tcr_el2 = 25 | (25 << 16);
    a.ttbr0_el1 = 0x10_0000;
    a.ttbr0_el2 = 0x20_0000;
    let mut mem = TestMem::new();
    map_page(&mut mem, a.ttbr0_el1, VA_EL1_ONLY, PA_EL1);
    map_page(&mut mem, a.ttbr0_el2, VA_EL2_ONLY, PA_EL2);
    (a, mem)
}

fn pa(a: &Aarch64ArchState, mem: &mut TestMem, va: u64) -> Result<u64, MmuFault> {
    translate(a, va, MmuAccess::Read, mem, None).map(|r| r.pa)
}

#[test]
fn el0_with_e2h_and_tge_walks_the_el2_tables_not_the_el1_ones() {
    let (a, mut mem) = el0_machine(HCR_E2H | HCR_TGE_BIT);
    assert_eq!(pa(&a, &mut mem, VA_EL2_ONLY).unwrap(), PA_EL2);
    let fault = pa(&a, &mut mem, VA_EL1_ONLY).unwrap_err();
    assert_eq!(fault.kind, FaultKind::Translation);
}

#[test]
fn el0_without_tge_or_without_e2h_still_walks_the_el1_tables() {
    for hcr in [0, HCR_E2H, HCR_TGE_BIT] {
        let (a, mut mem) = el0_machine(hcr);
        assert_eq!(pa(&a, &mut mem, VA_EL1_ONLY).unwrap(), PA_EL1, "{hcr:#x}");
        let fault = pa(&a, &mut mem, VA_EL2_ONLY).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Translation, "{hcr:#x}");
    }
}

#[test]
fn el2_e2h_mmu_enable_comes_from_sctlr_el2_for_el0() {
    // EL1&0 MMU off, EL2&0 MMU on: EL0 under E2H+TGE must still translate.
    let (mut a, mut mem) = el0_machine(HCR_E2H | HCR_TGE_BIT);
    a.sctlr_el1 = 0;
    assert!(a.mmu_enabled());
    assert!(MmuConfig::from_arch(&a).mmu_enabled());
    assert_eq!(pa(&a, &mut mem, VA_EL2_ONLY).unwrap(), PA_EL2);
    // EL2&0 MMU off, EL1&0 MMU on: identity-mapped EL2&0 regime.
    a.sctlr_el1 = 1;
    a.sctlr_el2 = 0;
    assert!(!a.mmu_enabled());
    assert!(!MmuConfig::from_arch(&a).mmu_enabled());
    assert_eq!(pa(&a, &mut mem, VA_EL1_ONLY).unwrap(), VA_EL1_ONLY);
}

#[test]
fn el0_mmu_enable_still_comes_from_sctlr_el1_without_the_vhe_host_bits() {
    let (mut a, _mem) = el0_machine(HCR_E2H);
    a.sctlr_el1 = 0;
    a.sctlr_el2 = 1;
    assert!(!a.mmu_enabled());
    assert!(!MmuConfig::from_arch(&a).mmu_enabled());
    a.sctlr_el1 = 1;
    a.sctlr_el2 = 0;
    assert!(a.mmu_enabled());
    assert!(MmuConfig::from_arch(&a).mmu_enabled());
}

#[test]
fn the_el2_and_0_regime_has_no_stage_2_even_with_hcr_vm_set() {
    // With stage 2 wrongly applied, the empty VTTBR_EL2 would fault.
    let (a, mut mem) = el0_machine(HCR_E2H | HCR_TGE_BIT | HCR_VM_BIT);
    assert_eq!(pa(&a, &mut mem, VA_EL2_ONLY).unwrap(), PA_EL2);
    let mut tlb = Tlb::new();
    let cfg = MmuConfig::from_arch(&a);
    for _ in 0..2 {
        // Second pass is a TLB hit; it must agree.
        let got = translate_cfg(&cfg, VA_EL2_ONLY, MmuAccess::Read, &mut mem, Some(&mut tlb));
        assert_eq!(got.unwrap(), PA_EL2);
    }
}

#[test]
fn switching_regime_does_not_hit_the_other_regimes_tlb_entry() {
    let mut tlb = Tlb::new();
    let read = |a: &Aarch64ArchState, mem: &mut TestMem, tlb: &mut Tlb, va| {
        translate_cfg(
            &MmuConfig::from_arch(a),
            va,
            MmuAccess::Read,
            mem,
            Some(tlb),
        )
    };

    // Fill the TLB from the EL2&0 regime, then drop TGE: the same VA must be
    // walked again through the EL1 tables (a fault), not served from the cache.
    let (mut a, mut mem) = el0_machine(HCR_E2H | HCR_TGE_BIT);
    assert_eq!(read(&a, &mut mem, &mut tlb, VA_EL2_ONLY).unwrap(), PA_EL2);
    assert_eq!(read(&a, &mut mem, &mut tlb, VA_EL2_ONLY).unwrap(), PA_EL2);
    a.hcr_el2 = HCR_E2H;
    assert!(read(&a, &mut mem, &mut tlb, VA_EL2_ONLY).is_err());

    // And the other way: fill from EL1&0, then set TGE.
    assert_eq!(read(&a, &mut mem, &mut tlb, VA_EL1_ONLY).unwrap(), PA_EL1);
    a.hcr_el2 = HCR_E2H | HCR_TGE_BIT;
    assert!(read(&a, &mut mem, &mut tlb, VA_EL1_ONLY).is_err());
}
