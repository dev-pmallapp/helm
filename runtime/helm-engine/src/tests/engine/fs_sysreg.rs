use super::helpers::*;
use super::*;

// ── Issue #111 option 1: plain system-register accesses compiled in FS ───

#[cfg(feature = "jit")]
const MRS_DAIF_X1: u32 = 0xD53B_4221;
#[cfg(feature = "jit")]
const ERET: u32 = 0xD69F_03E0;

/// `(op1, CRn, CRm, op2)` of the registers the FS JIT compiles (op0 = 3).
#[cfg(feature = "jit")]
mod sr {
    #[cfg(feature = "jit-dynasm")]
    pub const NZCV: (u32, u32, u32, u32) = (3, 4, 2, 0);
    pub const DAIF: (u32, u32, u32, u32) = (3, 4, 2, 1);
    pub const SP_EL0: (u32, u32, u32, u32) = (0, 4, 1, 0);
    pub const TPIDR_EL0: (u32, u32, u32, u32) = (3, 13, 0, 2);
    pub const TPIDR_EL1: (u32, u32, u32, u32) = (0, 13, 0, 4);
    pub const ELR_EL1: (u32, u32, u32, u32) = (0, 4, 0, 1);
    pub const SPSR_EL1: (u32, u32, u32, u32) = (0, 4, 0, 0);
    pub const ELR_EL2: (u32, u32, u32, u32) = (4, 4, 0, 1);
    pub const SPSR_EL2: (u32, u32, u32, u32) = (4, 4, 0, 0);
}

#[cfg(feature = "jit")]
fn mrs(rt: u32, r: (u32, u32, u32, u32)) -> u32 {
    encode_mrs(rt, 1, r.0, r.1, r.2, r.3)
}

#[cfg(feature = "jit")]
fn msr(rt: u32, r: (u32, u32, u32, u32)) -> u32 {
    encode_msr(rt, 1, r.0, r.1, r.2, r.3)
}

/// The architectural state a system-register test compares between the
/// interpreter and the JIT, by name so a mismatch says which field.
#[cfg(feature = "jit")]
fn fs_sysreg_snapshot(a: &Aarch64ArchState) -> Vec<(&'static str, u64)> {
    let mut s = vec![
        ("pc", a.pc),
        ("current_el", u64::from(a.current_el)),
        ("spsel", u64::from(a.spsel)),
        ("daif", u64::from(a.daif)),
        ("nzcv", u64::from(a.nzcv)),
        ("sp_el0", a.sp),
        ("sp_el1", a.sp_el1),
        ("sp_el2", a.sp_el2),
        ("elr_el1", a.elr_el1),
        ("elr_el2", a.elr_el2),
        ("spsr_el1", u64::from(a.spsr_el1)),
        ("spsr_el2", u64::from(a.spsr_el2)),
        ("esr_el1", u64::from(a.esr_el1)),
        ("esr_el2", u64::from(a.esr_el2)),
        ("tpidr_el0", a.tpidr_el0),
        ("tpidr_el1", a.tpidr_el1),
    ];
    const X: [&str; 11] = [
        "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10",
    ];
    for (i, name) in X.iter().enumerate() {
        s.push((name, a.read_x(i as u32)));
    }
    s
}

/// Run `code` at 0x1000 on the one-vCPU SMP board (MMU off), with `extra`
/// words placed elsewhere and the vCPU prepared by `setup`, through the
/// interpreter or the JIT. Returns the final state and the JIT's fallback
/// count (0 for the interpreter).
#[cfg(feature = "jit")]
fn fs_sysreg_run(
    jit: bool,
    code: &[u32],
    extra: &[(u64, &[u32])],
    setup: &dyn Fn(&mut Aarch64ArchState),
    insns: u64,
) -> (Vec<(&'static str, u64)>, u64) {
    let mut engine = smp_engine(&[code]);
    engine
        .with_system_memory_mut(|sys| {
            for (pa, words) in extra {
                fs_load_words(sys, *pa, words);
            }
        })
        .expect("system memory");
    setup(&mut fs_board(&mut engine).vcpus[0].arch);
    let stop = if jit {
        engine.set_jit(true).unwrap();
        engine.run_jit(insns)
    } else {
        engine.run(insns)
    };
    assert_eq!(stop, crate::StopReason::Quantum, "jit={jit}");
    let fallbacks = if jit {
        engine.jit_perf_stats().fallback_count.get()
    } else {
        0
    };
    (
        fs_sysreg_snapshot(&fs_board(&mut engine).vcpus[0].arch),
        fallbacks,
    )
}

/// Assert that the JIT leaves the vCPU exactly as the interpreter does.
#[cfg(feature = "jit")]
fn assert_fs_sysreg_matches(
    name: &str,
    code: &[u32],
    extra: &[(u64, &[u32])],
    setup: &dyn Fn(&mut Aarch64ArchState),
    insns: u64,
) {
    let (interp, _) = fs_sysreg_run(false, code, extra, setup, insns);
    let (jit, _) = fs_sysreg_run(true, code, extra, setup, insns);
    for ((field, want), (_, got)) in interp.iter().zip(&jit) {
        assert_eq!(
            got, want,
            "{name}: {field} is {got:#x} under the JIT, {want:#x} under the interpreter"
        );
    }
}

/// Issue #111: in FS every `MRS`/`MSR` ended the compiled block and was
/// interpreted alone, even for registers no EL that can run the block could
/// trap on and whose access has no side effect beyond the register: DAIF,
/// SP_EL0, TPIDR_ELx and the current EL's ELR/SPSR. An idle L4Re guest's
/// timer tick runs ~15 of them, so a tick was a chain of short blocks and
/// interpreter round trips (7.8% of its instructions interpreted). Run a loop
/// of such accesses at EL1 and at EL2: nothing may fall back.
#[cfg(feature = "jit-dynasm")]
#[test]
fn fs_jit_compiles_plain_sysreg_accesses_without_a_fallback() {
    const ITERS: u64 = 200;
    let body = |elr: (u32, u32, u32, u32), spsr: (u32, u32, u32, u32)| {
        vec![
            MRS_DAIF_X1,
            msr(2, sr::SP_EL0),
            mrs(3, sr::SP_EL0),
            msr(4, sr::TPIDR_EL1),
            mrs(6, sr::TPIDR_EL1),
            msr(7, elr),
            mrs(8, spsr),
            mrs(9, sr::TPIDR_EL0),
            mrs(10, sr::NZCV),
            MSR_DAIFSET_2,
            encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
            0xD61F_00A0,                   // BR X5
        ]
    };
    for (el, code) in [
        (1u8, body(sr::ELR_EL1, sr::SPSR_EL1)),
        (2u8, body(sr::ELR_EL2, sr::SPSR_EL2)),
    ] {
        let setup = move |a: &mut Aarch64ArchState| {
            a.current_el = el;
            a.write_x(2, 0x5000);
            a.write_x(4, 0x4444);
            a.write_x(5, 0x1000);
            a.write_x(7, 0x7777);
            a.spsr_el1 = 0x3C5;
            a.spsr_el2 = 0x3C9;
            a.tpidr_el0 = 0x9999;
        };
        let insns = ITERS * code.len() as u64;
        let (interp, _) = fs_sysreg_run(false, &code, &[], &setup, insns);
        let (jit, fallbacks) = fs_sysreg_run(true, &code, &[], &setup, insns);
        assert_eq!(jit, interp, "EL{el}: JIT and interpreter disagree");
        assert_eq!(
            fallbacks, 0,
            "EL{el}: {fallbacks} system-register accesses fell back to the interpreter"
        );
    }
}

/// The neighbours, issue #111: a compiled access is only right where the
/// interpreter would not trap or UNDEF. Blocks are keyed by physical address,
/// not EL, so the same code can run where an access is not allowed; each of
/// these must end exactly as under the interpreter.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_sysreg_accesses_trap_and_undef_like_the_interpreter() {
    // Two words: an UNDEF raised from inside `read_sysreg`/`write_sysreg` is
    // entered with PC already one past the vector (#117); the JIT hands such
    // accesses to the interpreter, so both agree.
    let park = [encode_b(0), encode_b(0)];
    // VBAR_ELx = 0x2000: synchronous exceptions from the current EL with SP0
    // (+0x000) or SP_ELx (+0x200) and from a lower EL (+0x400) all park.
    let vectors: [(u64, &[u32]); 3] = [(0x2000, &park), (0x2200, &park), (0x2400, &park)];
    let cases: [(&str, Vec<u32>, Box<dyn Fn(&mut Aarch64ArchState)>); 6] = [
        (
            "MRS ELR_EL2 at EL1 (UNDEF)",
            vec![
                encode_add_imm(1, 0, 1, 0, 0),
                mrs(1, sr::ELR_EL2),
                encode_b(0),
            ],
            Box::new(|a| a.vbar_el1 = 0x2000),
        ),
        (
            "MSR SPSR_EL2 at EL1 (UNDEF)",
            vec![
                encode_add_imm(1, 0, 1, 0, 0),
                msr(2, sr::SPSR_EL2),
                encode_b(0),
            ],
            Box::new(|a| {
                a.vbar_el1 = 0x2000;
                a.write_x(2, 0x3C9);
            }),
        ),
        (
            "SP_EL0 with SPSel = 0",
            vec![
                encode_add_imm(1, 0, 1, 0, 0),
                mrs(1, sr::SP_EL0),
                msr(2, sr::SP_EL0),
                encode_b(0),
            ],
            Box::new(|a| {
                a.vbar_el1 = 0x2000;
                a.spsel = false;
                a.sp = 0x6000;
                a.write_x(2, 0x6100);
            }),
        ),
        (
            "DAIF at EL0",
            vec![
                encode_add_imm(1, 0, 1, 0, 0),
                MRS_DAIF_X1,
                MSR_DAIFSET_2,
                mrs(3, sr::TPIDR_EL0),
                encode_b(0),
            ],
            Box::new(|a| {
                a.vbar_el1 = 0x2000;
                a.current_el = 0;
                a.spsel = false;
                a.daif = 0x3;
                a.tpidr_el0 = 0xAB;
            }),
        ),
        (
            "EL1 registers under HCR_EL2.TVM|TRVM",
            vec![
                mrs(1, sr::TPIDR_EL1),
                msr(2, sr::ELR_EL1),
                mrs(3, sr::SPSR_EL1),
                encode_b(0),
            ],
            Box::new(|a| {
                a.vbar_el1 = 0x2000;
                a.vbar_el2 = 0x2000;
                a.hcr_el2 = (1 << 26) | (1 << 30);
                a.tpidr_el1 = 0x11;
                a.write_x(2, 0x22);
                a.spsr_el1 = 0x3C5;
            }),
        ),
        (
            "ELR_EL1 at EL2 with HCR_EL2.E2H (redirected to ELR_EL2)",
            vec![msr(2, sr::ELR_EL1), mrs(3, sr::ELR_EL2), encode_b(0)],
            Box::new(|a| {
                a.current_el = 2;
                a.hcr_el2 = 1 << 34;
                a.write_x(2, 0x3333);
            }),
        ),
    ];
    for (name, code, setup) in &cases {
        assert_fs_sysreg_matches(name, code, &vectors, setup.as_ref(), 40);
    }
}

/// Issue #111: a compiled `MSR DAIFClr` or `MSR DAIF, Xt` can make a pending
/// interrupt deliverable, and it must be taken before the next instruction,
/// as under the interpreter -- also when the write is in the middle of a
/// block, and also when the next instruction is a `WFI`.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_compiled_daif_unmask_takes_a_pending_irq_before_the_next_instruction() {
    let cases: [(&str, [u32; 4], u64); 3] = [
        (
            "MSR DAIFClr mid-block",
            [
                encode_add_imm(1, 0, 1, 1, 1), // ADD X1, X1, #1
                MSR_DAIFCLR_2,
                encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
                encode_b(-1),
            ],
            0x1008,
        ),
        (
            "MSR DAIF, X2 mid-block",
            [
                encode_add_imm(1, 0, 1, 1, 1),
                msr(2, sr::DAIF),
                encode_add_imm(1, 0, 1, 0, 0),
                encode_b(-1),
            ],
            0x1008,
        ),
        (
            "MSR DAIF, X2 then WFI",
            [
                msr(2, sr::DAIF),
                WFI,
                encode_add_imm(1, 0, 1, 0, 0),
                encode_b(-1),
            ],
            0x1004,
        ),
    ];
    for (name, code, elr) in cases {
        let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
            // IRQ from the current EL with SP_ELx: VBAR + 0x280.
            fs_load_words(m, 0x1280, &[encode_b(0)]);
        };
        let mut engine = build_fs_mmu_engine(true, &code, setup);
        {
            let a = fs_a64(&mut engine);
            a.vbar_el1 = 0x1000;
            a.daif = 0xF;
            a.write_x(2, 0); // MSR DAIF, X2 unmasks everything
        }
        let line = Arc::new(AtomicBool::new(true));
        fs_board(&mut engine).irq_lines.push(Arc::clone(&line));

        assert_eq!(engine.run_jit(50), crate::StopReason::Quantum);
        let a = fs_a64(&mut engine);
        assert_eq!(
            a.elr_el1, elr,
            "{name}: the IRQ was not taken right after the write"
        );
        assert_eq!(
            a.read_x(0),
            0,
            "{name}: the instruction after the write ran first"
        );
        assert!((0x1280..0x1284).contains(&a.pc), "{name}: pc = {:#x}", a.pc);
    }
}

/// Issue #111: a hypervisor's exception return writes ELR_EL2 and SPSR_EL2
/// and then `ERET`s. With the writes compiled and the `ERET` interpreted, the
/// return must land where it does under the interpreter.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_compiled_elr_spsr_then_eret_returns_like_the_interpreter() {
    let code = [msr(1, sr::ELR_EL2), msr(2, sr::SPSR_EL2), ERET];
    let target = [encode_add_imm(1, 0, 1, 0, 0), encode_b(0)];
    let setup = |a: &mut Aarch64ArchState| {
        a.current_el = 2;
        a.write_x(1, 0x1800);
        a.write_x(2, 0x3C5); // EL1h, DAIF masked
    };
    assert_fs_sysreg_matches(
        "ELR/SPSR then ERET",
        &code,
        &[(0x1800, &target)],
        &setup,
        20,
    );
    let (state, _) = fs_sysreg_run(true, &code, &[(0x1800, &target)], &setup, 20);
    let get = |k: &str| state.iter().find(|(n, _)| *n == k).unwrap().1;
    assert_eq!((get("current_el"), get("pc"), get("x0")), (1, 0x1804, 1));
}

// ── Issue #116: the fetch translation of every FS dispatch ──────────────

/// `MOVZ X0, #imm` then `BR X5`: a block that says which copy of the code ran.
#[cfg(feature = "jit")]
fn fs_marker_block(imm: u16) -> [u32; 2] {
    [0xD280_0000 | (u32::from(imm) << 5), 0xD61F_00A0]
}

/// Issue #116: FS blocks are keyed by the physical page they were read from,
/// so every dispatch translated its PC: it rebuilt an `MmuConfig` from
/// architectural state and ran the full translation, regime derivation and
/// all, although the PC was on the page the dispatch before it translated and
/// nothing that could change the answer had happened. On an idle L4Re guest
/// that was a sixth of host time.
#[cfg(feature = "jit")]
#[test]
fn fs_dispatches_on_one_code_page_do_not_translate_the_fetch_address_each_time() {
    const BLOCKS: u64 = 2_000;
    let code = fs_dispatch_per_block_loop(1);
    let mut engine = build_fs_mmu_engine(true, &code, |_, a| a.write_x(5, 0x1000));
    crate::jit::FS_JIT_FETCH_TRANSLATIONS.with(|n| n.set(0));

    assert_eq!(engine.run_jit(2 * BLOCKS), crate::StopReason::Quantum);

    let ran = fs_board(&mut engine).vcpus[0].arch.read_x(0);
    assert!(ran >= BLOCKS - 2, "the loop ran only {ran} blocks");
    let translations = crate::jit::FS_JIT_FETCH_TRANSLATIONS.with(|n| n.get());
    assert!(
        translations * 10 < ran,
        "{translations} fetch translations for {ran} dispatches on one code page"
    );
}

/// Run the marker loop at VA 0x1000 (PA 0x1000 says 0xA, PA 0x2000 says 0xB)
/// either compiled or interpreted, with `change` applied to the engine after
/// ~1000 instructions, and return which copy ran last.
#[cfg(feature = "jit")]
fn fs_code_remap_marker(jit: bool, change: fn(&mut HelmEngine<VirtualTiming>)) -> u64 {
    let code = fs_marker_block(0xA);
    let mut engine = build_fs_mmu_engine(jit, &code, |m, a| {
        let other: Vec<u8> = fs_marker_block(0xB)
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        m.ram.load_bytes(0x2000, &other);
        // A second set of tables mapping the code VA to the other copy.
        m.ram.load_bytes(0x14000, &(0x15000u64 | 0x3).to_le_bytes());
        m.ram.load_bytes(0x15000, &(0x16000u64 | 0x3).to_le_bytes());
        m.ram
            .load_bytes(0x16000 + 8, &fs_test_leaf(0x2000).to_le_bytes());
        a.write_x(5, 0x1000);
    });
    engine.post_callback_after(1_000, change);
    let stop = if jit {
        engine.run_jit(4_000)
    } else {
        engine.run(4_000)
    };
    assert_eq!(stop, crate::StopReason::Quantum);
    fs_board(&mut engine).vcpus[0].arch.read_x(0)
}

/// The neighbour of the test above, issue #116: a reused fetch translation
/// must die with everything that can change it. Here the code page is
/// remapped and the TLB flushed between two dispatches at the same PC, and the
/// next dispatch must run the code at the new frame, as the interpreter does.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_fetch_follows_a_code_remap_after_a_tlb_flush() {
    fn remap(e: &mut HelmEngine<VirtualTiming>) {
        let board = fs_board(e);
        fs_test_map(&mut board.sys_mem, 0x1000, 0x2000);
        board.vcpus[0].fs.tlb.flush();
    }
    assert_eq!(fs_code_remap_marker(false, remap), 0xB, "interpreter");
    assert_eq!(
        fs_code_remap_marker(true, remap),
        0xB,
        "JIT ran the old frame"
    );
}

/// Issue #116: moving TTBR0_EL1 to tables that map the PC elsewhere needs no
/// TLB flush -- entries are tagged with the table base -- and the next
/// dispatch must fetch through the new tables.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_fetch_follows_a_ttbr_switch_without_a_tlb_flush() {
    fn switch(e: &mut HelmEngine<VirtualTiming>) {
        fs_board(e).vcpus[0].arch.ttbr0_el1 = 0x14000;
    }
    assert_eq!(fs_code_remap_marker(false, switch), 0xB, "interpreter");
    assert_eq!(
        fs_code_remap_marker(true, switch),
        0xB,
        "JIT fetched through the old tables"
    );
}

/// Issue #116: the guest itself remaps its code page with a store to its own
/// page table. The page-table tracker flushes the TLB on that store, and the
/// next dispatch at the same PC must run the code at the new frame.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_fetch_follows_a_guest_store_to_its_own_page_table() {
    let code = [
        0xD280_0140, // MOVZ X0, #0xA
        0xF900_00C7, // STR X7, [X6]   (the L3 entry for VA 0x1000)
        0xD61F_00A0, // BR X5
    ];
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, |m, a| {
            // The new frame, laid out so that the interpreter, which fetches
            // the instruction after the store through the new mapping, lands
            // on the `BR` too.
            let other: Vec<u8> = [0xD280_0160u32, 0xD503_201F, 0xD61F_00A0] // MOVZ X0, #0xB; NOP; BR X5
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect();
            m.ram.load_bytes(0x2000, &other);
            a.write_x(5, 0x1000);
            a.write_x(6, FS_TEST_L3 + 8);
            a.write_x(7, fs_test_leaf(0x2000));
        });
        let stop = if jit {
            engine.run_jit(4_000)
        } else {
            engine.run(4_000)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        fs_board(&mut engine).vcpus[0].arch.read_x(0)
    };
    assert_eq!(run(false), 0xB, "interpreter");
    assert_eq!(run(true), 0xB, "JIT kept running the old frame");
}

// ── Issue #119: run_jit(n) retires more than n ──────────────────────────────

/// Run `ADD X0, X0, #1` x3; `CBNZ X1, .-12` with X1 = 1 -- one 4-instruction
/// block whose taken exit chains to itself (an unconditional `B` is not a
/// chained exit) -- for `n` instructions on a one-vCPU FS board, compiled or
/// interpreted. Returns (instructions retired, PC, X0).
#[cfg(feature = "jit")]
fn fs_self_chained_loop_run(jit: bool, n: u64) -> (u64, u64, u64) {
    let add = encode_add_imm(1, 0, 1, 0, 0);
    let code = [add, add, add, encode_cbnz(1, -3, 1), encode_b(0)];
    let mut engine = smp_engine(&[&code]);
    fs_board(&mut engine).vcpus[0].arch.write_x(1, 1);
    if jit {
        engine.set_jit(true).unwrap();
    }
    let stop = if jit {
        engine.run_jit(n)
    } else {
        engine.run(n)
    };
    assert_eq!(stop, crate::StopReason::Quantum);
    let retired = engine.insns_retired;
    let a = &fs_board(&mut engine).vcpus[0].arch;
    (retired, a.pc, a.read_x(0))
}

/// Issue #119: a chained exit jumped on to the next block until the
/// instructions retired in that dispatch reached `MAX_CHAIN_BUDGET` (4096),
/// a bound that did not depend on how many the caller had asked for, and the
/// dispatcher only compared its budget between dispatches. So `run_jit(n)`
/// retired up to ~4096 + one block more than `n` (an 800M Alpine run retired
/// 800,011,770), and a JIT run stopped somewhere else in the guest than an
/// interpreter run with the same limit. Each `n` is not a multiple of the
/// block length, so the last block must be cut short; 10,003 also spans more
/// than one chain budget.
#[cfg(feature = "jit")]
#[test]
fn fs_run_jit_n_retires_exactly_n_and_stops_where_the_interpreter_does() {
    for n in [1, 10, 1_001, 10_003] {
        let interp = fs_self_chained_loop_run(false, n);
        assert_eq!(interp.0, n, "the interpreter's own count for n = {n}");
        let jit = fs_self_chained_loop_run(true, n);
        assert_eq!(
            jit, interp,
            "run_jit({n}) vs run({n}): (retired, pc, x0) differ"
        );
    }
}
