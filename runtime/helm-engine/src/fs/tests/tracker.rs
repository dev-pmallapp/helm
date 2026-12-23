//! Page-table tracker and TLB-invalidation-on-table-write tests.

use super::*;

/// The page filter in front of the exact check may only skip work: missing
/// a store to a page table leaves stale translations in the TLB. Issue #32.
#[test]
fn page_table_writes_are_detected_exactly_whatever_the_filter_says() {
    let alias = PAGE_FILTER_BITS << 12;
    let bases = [0x4000_0000u64, 0x4000_3000, 0x4000_3000 + 5 * alias];
    let mut tracker = PageTableTracker::default();
    for base in bases {
        tracker.spans.push(PageTableSpan { base, size: 4096 });
    }
    tracker.build_filter();

    for base in bases.into_iter().chain([0x4000_0000 + alias, 0x4800_0000]) {
        for offset in -20i64..4120 {
            for size in [1, 4, 8, 16] {
                let addr = base.wrapping_add_signed(offset);
                let exact = tracker.spans.iter().any(|s| s.intersects(addr, size));
                assert_eq!(tracker.is_table(addr, size), exact, "{addr:#x}+{size}");
            }
        }
    }
}

// ── #112: one tracker for every recently used translation regime ────────
//
// Layout shared by the tests below (39-bit VAs, 4 KiB granule, start level 1):
// the EL1 regime's tables at 0x10_000 (L1), 0x11_000 (L2), 0x12_000 (L3),
// mapping EL1_VA to EL1_OLD_PA; the EL2 regime's tables at 0x20_000..,
// mapping EL2_ALIAS_VA onto the EL1 L3 table, as a hypervisor maps its
// guest's memory; DATA_PA is ordinary RAM.
const EL1_ROOT: u64 = 0x10_000;
const EL1_L2: u64 = 0x11_000;
const EL1_L3: u64 = 0x12_000;
const EL1_VA: u64 = 0x1000_0000;
const EL1_OLD_PA: u64 = 0x130_000;
const EL1_NEW_PA: u64 = 0x140_000;
const EL2_ROOT: u64 = 0x20_000;
// A different direct-mapped TLB slot from EL1_VA, so EL2's own accesses do
// not evict the EL1 entry the test is about.
const EL2_ALIAS_VA: u64 = 0x7000_5000;
const DATA_PA: u64 = 0x200_000;
const AF: u64 = 1 << 10;

fn two_regime_env() -> (HelmAddressSpace, MmuConfig, MmuConfig) {
    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x40_0000));
    map_l3_page(
        &mut sys_mem,
        EL1_ROOT,
        EL1_L2,
        EL1_L3,
        EL1_VA,
        EL1_OLD_PA,
        AF,
    );
    map_l3_page(
        &mut sys_mem,
        EL2_ROOT,
        0x21_000,
        0x22_000,
        EL2_ALIAS_VA,
        EL1_L3,
        AF,
    );
    store_u64(&mut sys_mem, EL1_OLD_PA, 0x1111_2222_3333_4444);
    store_u64(&mut sys_mem, EL1_NEW_PA, 0xAAAA_BBBB_CCCC_DDDD);

    let mut a64 = Aarch64ArchState::new();
    a64.sctlr_el1 = 1;
    a64.tcr_el1 = 25 | (1 << 23); // T0SZ=25, TTBR1 walks disabled
    a64.ttbr0_el1 = EL1_ROOT;
    a64.sctlr_el2 = 1;
    a64.tcr_el2 = 25;
    a64.ttbr0_el2 = EL2_ROOT;
    a64.current_el = 1;
    let el1 = MmuConfig::from_arch(&a64);
    a64.current_el = 2;
    let el2 = MmuConfig::from_arch(&a64);
    (sys_mem, el1, el2)
}

/// Issue #112: the tracker held the tables of one regime only, so every
/// switch between a hypervisor at EL2 and its guest at EL1 threw the other
/// regime's tables away and walked them again on the first store after the
/// switch back: 6.3% of host time on an idle L4Re guest.
#[test]
fn tracker_walks_each_regime_once_however_often_the_guest_switches() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    let mut tracker = PageTableTracker::default();
    for _ in 0..10 {
        assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
    }
    assert!(
        tracker.walks <= 2,
        "{} page-table walks for 20 stores in two regimes",
        tracker.walks
    );
}

/// Issue #112: while EL2 was active only EL2's tables were tracked, so a
/// hypervisor store into its guest's page table did not flush the TLB and
/// the guest kept translating through the old descriptor.
#[test]
fn a_store_at_el2_into_an_el1_page_table_reaches_the_next_el1_access() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    let mut tlb = Tlb::new();
    let mut decode_cache = Aarch64DecodeCache::new();
    let mut tracker = PageTableTracker::default();
    let mut access = |cfg: MmuConfig, write: Option<(u64, u64)>, read: u64| {
        let mut mem = TranslatingMem::new(
            &mut sys_mem,
            cfg,
            &mut tlb,
            &mut decode_cache,
            &mut tracker,
            None,
            None,
        );
        if let Some((va, val)) = write {
            mem.write(va, 8, val, AccessType::Store).unwrap();
        }
        mem.read(read, 8, AccessType::Load).unwrap()
    };

    // The guest runs (it stores, which is when the tracker learns its
    // regime) and reads through the descriptor, caching it in the TLB.
    let data_va = EL1_VA + 8;
    assert_eq!(
        access(el1, Some((data_va, 7)), EL1_VA),
        0x1111_2222_3333_4444
    );
    // The hypervisor stores to the guest's table: EL1 data in the
    // descriptor for EL1_VA now points at EL1_NEW_PA.
    let desc_alias = EL2_ALIAS_VA + ((EL1_VA >> 12) & 0x1FF) * 8;
    access(el2, Some((desc_alias, EL1_NEW_PA | AF | 0x3)), desc_alias);
    assert_eq!(access(el1, None, EL1_VA), 0xAAAA_BBBB_CCCC_DDDD);
}

/// Neighbouring case to the one above: ordinary data stores in either regime
/// must not count as page-table writes (each one would flush the TLB).
#[test]
fn data_stores_in_either_regime_are_not_page_table_writes() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    let mut tracker = PageTableTracker::default();
    assert!(tracker.note_write(&mut sys_mem, &el1, EL1_L3, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el1, EL1_OLD_PA, 8));
}

/// Issue #112 guard: a new table base programmed while its regime is not
/// running (a hypervisor switching its guest's address space) is a regime
/// the tracker has not seen; its tables must be walked before they count.
#[test]
fn a_table_base_changed_while_its_regime_is_inactive_is_tracked() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    map_l3_page(
        &mut sys_mem,
        0x30_000,
        0x31_000,
        0x32_000,
        EL1_VA,
        EL1_OLD_PA,
        AF,
    );
    let mut el1_b = el1;
    el1_b.ttbr0_el1 = 0x30_000;
    let mut tracker = PageTableTracker::default();
    assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
    assert!(tracker.note_write(&mut sys_mem, &el1_b, 0x32_000, 8));
    assert!(tracker.note_write(&mut sys_mem, &el1_b, 0x31_000, 8));
}

/// Issue #112 guard: a table the running regime links into its own tree is
/// tracked once that regime is entered again, as when every switch walked.
#[test]
fn a_table_a_regime_links_itself_is_tracked_after_a_switch_back() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    let mut tracker = PageTableTracker::default();
    assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
    // EL1 links a new L3 table at 0x13_000 for the next 2 MiB.
    let next_l2_slot = EL1_L2 + (((EL1_VA >> 21) & 0x1FF) + 1) * 8;
    store_u64(&mut sys_mem, next_l2_slot, 0x13_000 | 0x3);
    assert!(tracker.note_write(&mut sys_mem, &el1, next_l2_slot, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
    assert!(tracker.note_write(&mut sys_mem, &el1, 0x13_000, 8));
}

/// Issue #112: while EL2 was active only EL2's tables were tracked, so a
/// hypervisor store that links a new table into its guest's tree was not
/// seen as a page-table write at all (no TLB flush). Once the guest runs
/// again, its new table must be tracked too.
#[test]
fn a_table_el2_links_into_the_el1_tree_is_tracked_back_at_el1() {
    let (mut sys_mem, el1, el2) = two_regime_env();
    let mut tracker = PageTableTracker::default();
    assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
    assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
    let next_l2_slot = EL1_L2 + (((EL1_VA >> 21) & 0x1FF) + 1) * 8;
    store_u64(&mut sys_mem, next_l2_slot, 0x13_000 | 0x3);
    assert!(tracker.note_write(&mut sys_mem, &el2, next_l2_slot, 8));
    assert!(tracker.note_write(&mut sys_mem, &el1, 0x13_000, 8));
}

/// Issue #112: an `MSR` to a translation register asks for a full TLB
/// flush, and the flush made the tracker forget every regime. Fiasco writes
/// `TTBR0_EL2` on every switch, so the tables were walked again on every
/// timer tick even with the regimes cached. A new register value is a new
/// regime anyway; only a `TLBI` of everything (the neighbouring case
/// below) should make the tracker forget.
#[test]
fn a_translation_register_write_does_not_make_the_tracker_forget() {
    let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
    let kernel_va = 0xFFFF_FF80_0000_1000u64;
    let kernel_pa = 0x100_000u64;
    let data_va = 0xFFFF_FF80_0000_2000u64;
    let (ttbr_a, ttbr_b) = (0x50_000u64, 0x60_000u64); // empty user trees
    a64.pc = kernel_va;
    a64.current_el = 1;
    a64.spsel = true;
    a64.sctlr_el1 = 1;
    a64.tcr_el1 = 25 | (25 << 16);
    a64.ttbr1_el1 = 0x10_000;
    a64.ttbr0_el1 = ttbr_a;
    a64.x[1] = data_va;
    a64.x[5] = ttbr_b;
    a64.x[6] = ttbr_a;
    map_l3_page(
        &mut sys_mem,
        a64.ttbr1_el1,
        0x11_000,
        0x12_000,
        kernel_va,
        kernel_pa,
        AF,
    );
    map_l3_leaf(&mut sys_mem, 0x12_000, data_va, 0x200_000, AF);
    let program = [
        0xF900_0020u32, // STR X0, [X1]          regime A: walked
        0xD518_2005,    // MSR TTBR0_EL1, X5
        0xF900_0020,    // STR X0, [X1]          regime B: walked
        0xD518_2006,    // MSR TTBR0_EL1, X6
        0xF900_0020,    // STR X0, [X1]          regime A again: known
        0xD508_871F,    // TLBI VMALLE1
        0xF900_0020,    // STR X0, [X1]          forgotten: walked
    ];
    for (idx, insn) in program.iter().enumerate() {
        sys_mem
            .ram
            .load_bytes(kernel_pa + idx as u64 * 4, &insn.to_le_bytes());
    }
    for _ in 0..5 {
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    }
    assert_eq!(
        fs.page_table_tracker.walks, 2,
        "walks after two regimes and a switch back"
    );
    for _ in 0..2 {
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    }
    assert_eq!(
        fs.page_table_tracker.walks, 3,
        "a TLBI of everything must still forget"
    );
}

#[test]
fn fs_step_page_table_write_invalidates_stale_tlb_translation() {
    let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
    let kernel_va = 0xFFFF_FF80_0000_1000u64;
    let kernel_pa = 0x100_000u64;
    let target_va = 0xFFFF_FF80_0001_0000u64;
    let old_pa = 0x130_000u64;
    let new_pa = 0x140_000u64;
    let l2_table = 0x11_000u64;
    let l3_table = 0x12_000u64;
    let pte_alias_va = 0xFFFF_FF80_0000_8000u64;

    a64.pc = kernel_va;
    a64.x[1] = target_va;
    a64.x[2] = pte_alias_va + (((target_va >> 12) & 0x1FF) * 8);
    a64.x[0] = (new_pa & !0xFFF) | (1 << 10) | 0x3;
    a64.current_el = 1;
    a64.spsel = true;
    a64.sctlr_el1 = 1;
    a64.tcr_el1 = 25 | (25 << 16);
    a64.ttbr1_el1 = 0x10_000;

    map_l3_page(
        &mut sys_mem,
        a64.ttbr1_el1,
        l2_table,
        l3_table,
        kernel_va,
        kernel_pa,
        1 << 10,
    );
    map_l3_leaf(&mut sys_mem, l3_table, target_va, old_pa, 1 << 10);
    map_l3_leaf(&mut sys_mem, l3_table, pte_alias_va, l3_table, 1 << 10);

    let program = [
        0xF940_0023u32, // LDR X3, [X1]
        0xF900_0040u32, // STR X0, [X2]
        0xF940_0024u32, // LDR X4, [X1]
    ];
    for (idx, insn) in program.iter().enumerate() {
        sys_mem
            .ram
            .load_bytes(kernel_pa + (idx as u64 * 4), &insn.to_le_bytes());
    }
    sys_mem
        .ram
        .load_bytes(old_pa, &0x1111_2222_3333_4444u64.to_le_bytes());
    sys_mem
        .ram
        .load_bytes(new_pa, &0xAAAA_BBBB_CCCC_DDDDu64.to_le_bytes());

    assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    assert_eq!(a64.x[3], 0x1111_2222_3333_4444);
    assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    assert_eq!(
        sys_mem
            .read(
                l3_table + (((target_va >> 12) & 0x1FF) * 8),
                8,
                AccessType::Load
            )
            .unwrap(),
        a64.x[0]
    );
    assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    assert_eq!(a64.x[4], 0xAAAA_BBBB_CCCC_DDDD);
}
