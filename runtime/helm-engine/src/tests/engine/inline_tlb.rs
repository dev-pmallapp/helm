use super::helpers::*;
use super::*;

/// A loop of `LDR`/`STR` on one RAM page, `X0` iterations of it, `X1` the page.
#[cfg(feature = "jit-dynasm")]
const FS_ONE_PAGE_LOOP: [u32; 5] = [
    0xF940_0022, // LDR X2, [X1]
    0xF900_0422, // STR X2, [X1, #8]
    0xF100_0400, // SUBS X0, X0, #1
    0x54FF_FFA1, // B.NE .-12
    B_BACK_ONE,
];

/// Issue #33: every compiled guest load and store in full-system mode called
/// the host helper for a full VA->PA translation, because the inline TLB slot
/// was left at zero ("inline disabled") and the dynasm hit path therefore
/// always branched to the helper. A loop on one RAM page paid that call 2,000
/// times, which is why FS JIT ran at 5x the interpreter instead of the 10x SE
/// reaches. Once the page is known to be plain RAM the access must not leave
/// compiled code.
#[cfg(feature = "jit-dynasm")]
#[test]
fn fs_jit_repeated_accesses_to_one_ram_page_skip_the_memory_helper() {
    const PAGE: u64 = 0x4000_8000;
    const ITERATIONS: u64 = 1_000;
    let mut engine = smp_engine(&[&FS_ONE_PAGE_LOOP]);
    {
        let arch = &mut fs_board(&mut engine).vcpus[0].arch;
        arch.write_x(0, ITERATIONS);
        arch.write_x(1, PAGE);
    }
    engine.set_jit(true).unwrap();
    crate::fs::FS_JIT_HELPER_CALLS.with(|calls| calls.set(0));

    assert_eq!(engine.run_jit(5 * ITERATIONS), crate::StopReason::Quantum);

    assert_eq!(
        fs_board(&mut engine).vcpus[0].arch.read_x(0),
        0,
        "loop done"
    );
    let helper_calls = crate::fs::FS_JIT_HELPER_CALLS.with(|calls| calls.get());
    assert!(
        helper_calls <= 4,
        "{helper_calls} of {} accesses to one RAM page went through the host helper",
        2 * ITERATIONS
    );
}

// ── Issue #33 guard tests ─────────────────────────────────────────────────
//
// The inline FS TLB lets compiled code skip the memory helper, and with it the
// work the helper does around an access. Each test below is one thing the
// helper does that a hit must not lose. They run the interpreter and, where
// built, the JIT, and expect the same answer from both.

const SPIN: u32 = 0x1400_0000; // B .
const DATA_PAGE: u64 = 0x4000_8000;

fn load_u64(engine: &mut HelmEngine<VirtualTiming>, pa: u64, value: u64) {
    engine
        .with_system_memory_mut(|sys| sys.ram.load_bytes(pa, &value.to_le_bytes()))
        .expect("system memory");
}

fn guest_x(engine: &mut HelmEngine<VirtualTiming>, n: u32) -> u64 {
    fs_board(engine).vcpus[0].arch.read_x(n)
}

fn set_guest_x(engine: &mut HelmEngine<VirtualTiming>, n: u32, value: u64) {
    fs_board(engine).vcpus[0].arch.write_x(n, value);
}

/// Stage-1 tables for a 39-bit TTBR0 space, one L3 table: `root` (L1), `l2`,
/// `l3`, each a RAM page. Returns nothing; map pages with [`map_page`].
fn init_tables(engine: &mut HelmEngine<VirtualTiming>, root: u64, l2: u64, l3: u64) {
    load_u64(engine, root, l2 | 0x3);
    load_u64(engine, l2, l3 | 0x3);
}

/// Map `va` to `pa` read-write at EL1 in the tables made by [`init_tables`].
fn map_page(engine: &mut HelmEngine<VirtualTiming>, l3: u64, va: u64, pa: u64) {
    load_u64(engine, l3 + ((va >> 12) & 0x1FF) * 8, pa | (1 << 10) | 0x3);
}

fn enable_mmu(engine: &mut HelmEngine<VirtualTiming>, root: u64) {
    let arch = &mut fs_board(engine).vcpus[0].arch;
    arch.sctlr_el1 = 1;
    arch.tcr_el1 = 25 | (25 << 16);
    arch.ttbr0_el1 = root;
}

/// What a store to a page table does: the guest changes a mapping with an
/// ordinary store, and the next load through it must see the new page, also
/// when an earlier load had put the old translation in the inline TLB. The
/// helper's store flushes the software TLB when it hits a table; a store that
/// skipped the helper would not, and neither would the inline TLB entry go.
/// Issue #33.
#[test]
fn a_store_to_a_page_table_drops_the_inline_translation_of_the_page_it_maps() {
    const ROOT: u64 = 0x4001_0000;
    const L2: u64 = 0x4001_1000;
    const L3: u64 = 0x4001_2000;
    const OLD: u64 = 0x4002_0000;
    const NEW: u64 = 0x4003_0000;
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[
            0xF940_0023, // LDR X3, [X1]     warms the translation of 0x6000
            0xF940_0025, // LDR X5, [X1]     served inline once warm
            0xF900_0040, // STR X0, [X2]     rewrites the L3 entry of 0x6000
            0xF940_0024, // LDR X4, [X1]     must see the new page
            SPIN,
        ]]);
        init_tables(&mut engine, ROOT, L2, L3);
        map_page(&mut engine, L3, 0x1000, 0x1000);
        map_page(&mut engine, L3, 0x6000, OLD);
        map_page(&mut engine, L3, 0x7000, L3); // the table, writable through 0x7000
        load_u64(&mut engine, OLD, 0x1111);
        load_u64(&mut engine, NEW, 0x2222);
        enable_mmu(&mut engine, ROOT);
        set_guest_x(&mut engine, 0, NEW | (1 << 10) | 0x3);
        set_guest_x(&mut engine, 1, 0x6000);
        set_guest_x(&mut engine, 2, 0x7000 + ((0x6000 >> 12) & 0x1FF) * 8);

        smp_run(&mut engine, jit, 24);

        assert_eq!(guest_x(&mut engine, 3), 0x1111, "jit {jit}");
        assert_eq!(guest_x(&mut engine, 5), 0x1111, "jit {jit}");
        assert_eq!(
            guest_x(&mut engine, 4),
            0x2222,
            "stale translation, jit {jit}"
        );
    }
}

/// A store through a device mapping has side effects, so it must reach the
/// device every time: no entry may be made for an MMIO page, for reads or for
/// writes. The UART's data register is the visible case; its flag register
/// is read back in between. Issue #33.
#[cfg(feature = "jit-dynasm")]
#[test]
fn mmio_accesses_under_the_jit_always_reach_the_device() {
    const UART: u64 = 0x0900_0000;
    const ROUNDS: u64 = 50;
    let mut engine = smp_engine(&[&[
        0x3900_0022, // STRB W2, [X1]        UARTDR
        0xB940_1823, // LDR  W3, [X1, #24]   UARTFR
        0xF100_0400, // SUBS X0, X0, #1
        0x54FF_FFA1, // B.NE .-12
        SPIN,
    ]]);
    set_guest_x(&mut engine, 0, ROUNDS);
    set_guest_x(&mut engine, 1, UART);
    set_guest_x(&mut engine, 2, u64::from(b'x'));
    engine.set_jit(true).unwrap();
    crate::fs::FS_JIT_HELPER_CALLS.with(|calls| calls.set(0));

    assert_eq!(engine.run_jit(6 * ROUNDS), crate::StopReason::Quantum);

    assert_eq!(guest_x(&mut engine, 0), 0, "loop done");
    let helper_calls = crate::fs::FS_JIT_HELPER_CALLS.with(|calls| calls.get());
    assert_eq!(
        helper_calls,
        2 * ROUNDS,
        "every UART access must call the helper"
    );
}

/// `LDXR`, then an ordinary store to the reserved granule, then `STXR`: the
/// store drops the reservation, so the `STXR` must fail. The helper's store
/// does that; an inline store would not, which is why no page is tagged for
/// writes while a reservation is held, and why taking one clears the TLB. The
/// page was written before the `LDXR`, so it had a write entry. Issue #33.
#[test]
fn stxr_fails_after_an_ordinary_store_to_the_reserved_granule() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[
            0xF900_0022, // STR   X2, [X1]       warms the page for stores
            0xC85F_7C23, // LDXR  X3, [X1]
            0xF900_0022, // STR   X2, [X1]       drops the reservation
            0xC804_7C25, // STXR  W4, X5, [X1]
            SPIN,
        ]]);
        load_u64(&mut engine, DATA_PAGE, 7);
        set_guest_x(&mut engine, 1, DATA_PAGE);
        set_guest_x(&mut engine, 2, 9);
        set_guest_x(&mut engine, 5, 0x55);

        smp_run(&mut engine, jit, 24);

        assert_eq!(guest_x(&mut engine, 4), 1, "STXR must fail, jit {jit}");
        assert_eq!(peek_u64(&mut engine, DATA_PAGE), 9, "jit {jit}");
    }
}

/// The neighbour: with nothing in between, the same `STXR` succeeds, so the
/// fix is not "never let a store through". Issue #33.
#[test]
fn stxr_succeeds_when_no_store_intervenes() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[
            0xF900_0022, // STR   X2, [X1]
            0xC85F_7C23, // LDXR  X3, [X1]
            0xC804_7C25, // STXR  W4, X5, [X1]
            SPIN,
        ]]);
        load_u64(&mut engine, DATA_PAGE, 7);
        set_guest_x(&mut engine, 1, DATA_PAGE);
        set_guest_x(&mut engine, 2, 9);
        set_guest_x(&mut engine, 5, 0x55);

        smp_run(&mut engine, jit, 24);

        assert_eq!(guest_x(&mut engine, 4), 0, "STXR must succeed, jit {jit}");
        assert_eq!(peek_u64(&mut engine, DATA_PAGE), 0x55, "jit {jit}");
    }
}

/// A new TTBR0 is a new address space: the same VA must resolve through the
/// new tables on the next run, not through the entry the last run left in the
/// inline TLB. Issue #33.
#[test]
fn a_new_ttbr_is_not_served_from_the_previous_address_spaces_entries() {
    const ROOT_A: u64 = 0x4001_0000;
    const ROOT_B: u64 = 0x4001_3000;
    const L2: [u64; 2] = [0x4001_1000, 0x4001_4000];
    const L3: [u64; 2] = [0x4001_2000, 0x4001_5000];
    const PAGE: [u64; 2] = [0x4002_0000, 0x4003_0000];
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[
            0xF940_0023, // LDR X3, [X1]
            0xF940_0025, // LDR X5, [X1]
            SPIN,
        ]]);
        for (root, i) in [(ROOT_A, 0), (ROOT_B, 1)] {
            init_tables(&mut engine, root, L2[i], L3[i]);
            map_page(&mut engine, L3[i], 0x1000, 0x1000);
            map_page(&mut engine, L3[i], 0x6000, PAGE[i]);
            load_u64(&mut engine, PAGE[i], 0xA0 + i as u64);
        }
        enable_mmu(&mut engine, ROOT_A);
        set_guest_x(&mut engine, 1, 0x6000);
        smp_run(&mut engine, jit, 16);
        assert_eq!(guest_x(&mut engine, 5), 0xA0, "first space, jit {jit}");

        fs_board(&mut engine).vcpus[0].arch.ttbr0_el1 = ROOT_B;
        fs_board(&mut engine).vcpus[0].arch.pc = 0x1000;
        smp_run(&mut engine, jit, 16);
        assert_eq!(guest_x(&mut engine, 3), 0xA1, "second space, jit {jit}");
        assert_eq!(guest_x(&mut engine, 5), 0xA1, "second space, jit {jit}");
    }
}

/// `TLBI` drops translations; compiled code must not keep using one. The
/// mapping of 0x6000 is changed behind the guest's back and only the `TLBI`
/// makes the guest look again. Issue #33.
///
/// The audit behind `jit-tlb-verify` rightly calls an edit of a live mapping
/// with no invalidation a stale entry, so this test, which makes exactly that
/// edit from outside the guest, cannot run under it.
#[cfg_attr(
    feature = "jit-tlb-verify",
    ignore = "edits a live mapping without invalidating it, which the audit rejects"
)]
#[test]
fn tlbi_drops_the_inline_translation() {
    const ROOT: u64 = 0x4001_0000;
    const L2: u64 = 0x4001_1000;
    const L3: u64 = 0x4001_2000;
    const OLD: u64 = 0x4002_0000;
    const NEW: u64 = 0x4003_0000;
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[
            0xF940_0023, // LDR X3, [X1]
            0xF940_0025, // LDR X5, [X1]
            SPIN,
        ]]);
        init_tables(&mut engine, ROOT, L2, L3);
        map_page(&mut engine, L3, 0x1000, 0x1000);
        map_page(&mut engine, L3, 0x6000, OLD);
        load_u64(&mut engine, OLD, 0x1111);
        load_u64(&mut engine, NEW, 0x2222);
        enable_mmu(&mut engine, ROOT);
        set_guest_x(&mut engine, 1, 0x6000);
        smp_run(&mut engine, jit, 16);
        assert_eq!(guest_x(&mut engine, 5), 0x1111, "before, jit {jit}");

        map_page(&mut engine, L3, 0x6000, NEW);
        engine
            .with_system_memory_mut(|sys| {
                // Fresh code, not a rewrite of what already ran: patching
                // compiled code takes an IC, which this test is not about.
                fs_load_words(
                    sys,
                    0x1100,
                    &[
                        0xD508_871F, // TLBI VMALLE1
                        0xD503_3F9F, // DSB SY
                        0xF940_0024, // LDR X4, [X1]
                        SPIN,
                    ],
                )
            })
            .expect("system memory");
        fs_board(&mut engine).vcpus[0].arch.pc = 0x1100;
        smp_run(&mut engine, jit, 16);
        assert_eq!(guest_x(&mut engine, 4), 0x2222, "after TLBI, jit {jit}");
    }
}

/// Misaligned and page-crossing accesses never match a page-aligned tag, so
/// compiled code sends them to the helper, which splits them across pages. A
/// page that is warm for aligned accesses must not change that. The JIT and
/// the interpreter must leave the same registers and memory. Issue #33.
#[test]
fn misaligned_and_page_crossing_accesses_match_the_interpreter_on_warm_pages() {
    const BASE: u64 = DATA_PAGE + 0xFF8;
    let run = |jit: bool| {
        let mut engine = smp_engine(&[&[
            0xF940_0025, // LDR  X5, [X1]          aligned, warms page 8
            0xF840_8026, // LDUR X6, [X1, #8]      aligned, warms page 9
            0xF840_1023, // LDUR X3, [X1, #1]      crosses into page 9
            0xF840_5024, // LDUR X4, [X1, #5]      crosses into page 9
            0xF800_1027, // STUR X7, [X1, #1]      crosses into page 9
            0xF840_1028, // LDUR X8, [X1, #1]      reads it back
            0xF841_D02A, // LDUR X10, [X1, #-3]    misaligned, inside page 8
            0xF800_D027, // STUR X7, [X1, #-3]     misaligned, inside page 8
            0xF840_D029, // LDUR X9, [X1, #-3]
            SPIN,
        ]]);
        for i in 0..4 {
            load_u64(
                &mut engine,
                DATA_PAGE + 0xFE0 + 8 * i,
                0x0102_0304_0506_0708 * (i + 1),
            );
            load_u64(
                &mut engine,
                DATA_PAGE + 0x1000 + 8 * i,
                0x1112_1314_1516_1718 * (i + 1),
            );
        }
        set_guest_x(&mut engine, 1, BASE);
        set_guest_x(&mut engine, 7, 0xDEAD_BEEF_CAFE_F00D);
        smp_run(&mut engine, jit, 40);
        let regs: Vec<u64> = [3, 4, 5, 6, 8, 9, 10]
            .iter()
            .map(|&n| guest_x(&mut engine, n))
            .collect();
        let mem: Vec<u64> = (0..8)
            .map(|i| peek_u64(&mut engine, DATA_PAGE + 0xFE0 + 8 * i))
            .collect();
        (regs, mem)
    };
    let expected = run(false);
    for jit in smp_modes() {
        assert_eq!(run(jit), expected, "jit {jit}");
    }
}

/// Run the one-page loop under the JIT and return the engine, whose inline TLB
/// now holds entries for the data page.
#[cfg(feature = "jit-dynasm")]
fn engine_with_a_warm_inline_tlb() -> HelmEngine<VirtualTiming> {
    let mut engine = smp_engine(&[&FS_ONE_PAGE_LOOP]);
    set_guest_x(&mut engine, 0, 100);
    set_guest_x(&mut engine, 1, 0x4000_8000);
    engine.set_jit(true).unwrap();
    assert_eq!(engine.run_jit(500), crate::StopReason::Quantum);
    engine
}

#[cfg(feature = "jit-dynasm")]
fn audit_inline_tlb(engine: &mut HelmEngine<VirtualTiming>) {
    let board = fs_board(engine);
    let arch = &board.vcpus[0].arch;
    let cfg = helm_arch::aarch64::mmu::MmuConfig::from_arch(arch);
    crate::fs::audit_jit_tlb(&cfg, &board.vcpus[0].fs.jit_tlb, &mut board.sys_mem);
}

/// The audit that `jit-tlb-verify` runs on every dispatch accepts what the
/// engine itself filled. Issue #33.
#[cfg(feature = "jit-dynasm")]
#[test]
fn the_audit_accepts_the_entries_the_engine_filled() {
    let mut engine = engine_with_a_warm_inline_tlb();
    assert_eq!(
        fs_board(&mut engine).vcpus[0]
            .fs
            .jit_tlb
            .entries
            .iter()
            .filter(|e| e.write_tag != helm_jit::helpers::JIT_FS_TLB_INVALID)
            .count(),
        1,
        "the loop's page should be tagged for stores"
    );
    audit_inline_tlb(&mut engine);
}

/// ... and refuses an entry that points at the wrong host page, so that a
/// stale translation is a crash in a verify run, not a silent wrong answer.
#[cfg(feature = "jit-dynasm")]
#[test]
#[should_panic(expected = "stale")]
fn the_audit_rejects_an_entry_that_no_longer_matches_the_page_tables() {
    let mut engine = engine_with_a_warm_inline_tlb();
    for e in fs_board(&mut engine).vcpus[0].fs.jit_tlb.entries.iter_mut() {
        e.addend = e.addend.wrapping_add(0x1000);
    }
    audit_inline_tlb(&mut engine);
}

/// Run the 3-instruction countdown loop `x1 += 3; x0 -= 1; b.ne` for the
/// first `insns` instructions and return (x0, x1, pc). `jit` selects the
/// engine and `split_wx` the code arena mapping.
#[cfg(feature = "jit")]
fn run_countdown(jit: bool, split_wx: bool, insns: u64) -> (u64, u64, u64) {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    if jit {
        engine.set_jit_split_wx(split_wx);
        engine.set_jit(true).unwrap();
    }
    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 3, 1, 1),  // ADD X1, X1, #3
        encode_subs_imm(1, 0, 1, 0, 0), // SUBS X0, X0, #1
        encode_b_cond(1, -2),           // B.NE back to 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("functional AArch64 state")
        .write_x(0, 50);
    let stop = if jit {
        engine.run_jit(insns)
    } else {
        engine.run(insns)
    };
    assert_eq!(stop, crate::StopReason::Quantum);
    let a = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    (a.read_x(0), a.read_x(1), a.pc)
}

/// Issue #107: with split-wx the JIT writes code through one mapping and runs
/// it through another. A broken alias (a chain patch or block body that never
/// reaches the executable view) would make the guest diverge from the
/// interpreter; this loop executes both compiled blocks and chained exits.
#[cfg(feature = "jit")]
#[test]
fn split_wx_jit_matches_the_interpreter() {
    let interp = run_countdown(false, false, 150);
    assert_eq!(interp.0, 0, "the loop must have counted down");
    assert_eq!(run_countdown(true, true, 150), interp);
    // The neighbouring configuration keeps working.
    assert_eq!(run_countdown(true, false, 150), interp);
}

/// Issue #107: the mapping kind is fixed when the arena is built, so changing
/// it after the JIT ran must rebuild the runtime state rather than keep
/// blocks that live in the old arena. Results must stay correct across it.
#[cfg(feature = "jit")]
#[test]
fn toggling_split_wx_after_the_jit_ran_rebuilds_the_arena() {
    use helm_jit::arena::CodeMemory;

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 3, 1, 1),
        encode_subs_imm(1, 0, 1, 0, 0),
        encode_b_cond(1, -2),
        encode_b(0), // park here: a chained loop may overshoot the quantum
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("state")
        .write_x(0, 50);

    assert_eq!(engine.run_jit(60), crate::StopReason::Quantum);
    let arena = |e: &mut HelmEngine<VirtualTiming>| e.jit_cache.as_mut().map(|c| c.arena().mode());
    assert_eq!(arena(&mut engine), Some(CodeMemory::Rwx));

    engine.set_jit_split_wx(true);
    assert_eq!(arena(&mut engine), None, "the old arena must be dropped");
    engine.set_jit(true).unwrap();
    assert_eq!(arena(&mut engine), Some(CodeMemory::SplitWx));

    assert_eq!(engine.run_jit(200), crate::StopReason::Quantum);
    let a = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    assert_eq!((a.read_x(0), a.read_x(1)), (0, 150));
}
