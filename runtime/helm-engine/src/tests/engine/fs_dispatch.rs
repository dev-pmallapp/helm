use super::helpers::*;
use super::*;

// ── Issue #10: FS dispatch context per block ─────────────────────────────

/// Issue #10: every FS dispatch re-derived the whole JIT context from
/// architectural state -- the flat register image (all X, SP, NZCV and 32 V
/// registers), the vCPU activation (two GIC lock round trips) and the helper
/// addresses pushed into both backends -- although after a plain block exit
/// the flat image *is* the state that was just committed, and nothing but
/// engine bookkeeping ran in between. A two-instruction block paid ~147 ns
/// of host time for that. Name kept for the issue's acceptance command
/// (`cargo test -p helm-engine --features jit-tiered,stats fs_block_overhead`).
#[cfg(feature = "jit")]
#[test]
fn fs_block_overhead_one_vcpu_does_not_rebuild_the_context_per_block() {
    const BLOCKS: u64 = 2_000;
    let code = fs_dispatch_per_block_loop(1);
    let mut engine = smp_engine(&[&code]);
    fs_board(&mut engine).vcpus[0].arch.write_x(5, 0x1000);
    engine.set_jit(true).unwrap();
    crate::jit::FS_JIT_CONTEXT_REBUILDS.with(|n| n.set(0));

    assert_eq!(engine.run_jit(2 * BLOCKS), crate::StopReason::Quantum);

    let ran = fs_board(&mut engine).vcpus[0].arch.read_x(0);
    assert!(ran >= BLOCKS - 2, "the loop ran only {ran} blocks");
    let rebuilds = crate::jit::FS_JIT_CONTEXT_REBUILDS.with(|n| n.get());
    assert!(
        rebuilds * 10 < ran,
        "{rebuilds} context rebuilds for {ran} dispatched blocks on one vCPU"
    );
}

/// Issue #10: after #110 carried the dispatch context across plain block
/// exits, every FS block still wrote the whole flat image -- 31 X, SP, PC,
/// NZCV and 32 V registers -- back into architectural state, although the
/// next block reads the flat image, not that state. It was a quarter of the
/// dispatch cost even at 17 instructions per block. Nothing outside compiled
/// code reads those registers between two plain blocks on one vCPU, so the
/// write-back can wait until something does.
#[cfg(feature = "jit")]
#[test]
fn fs_plain_blocks_on_one_vcpu_do_not_write_registers_back_per_block() {
    const BLOCKS: u64 = 2_000;
    let code = fs_dispatch_per_block_loop(1);
    let mut engine = smp_engine(&[&code]);
    fs_board(&mut engine).vcpus[0].arch.write_x(5, 0x1000);
    engine.set_jit(true).unwrap();
    crate::jit::FS_JIT_COMMITS.with(|n| n.set(0));

    assert_eq!(engine.run_jit(2 * BLOCKS), crate::StopReason::Quantum);

    let commits = crate::jit::FS_JIT_COMMITS.with(|n| n.get());
    let ran = fs_board(&mut engine).vcpus[0].arch.read_x(0);
    assert!(ran >= BLOCKS - 2, "the loop ran only {ran} blocks");
    assert!(
        commits * 10 < ran,
        "{commits} register write-backs for {ran} plain blocks on one vCPU"
    );
}

/// The neighbour of the test above, issue #10: a write-back that waits must
/// still happen before anything else reads the registers. Here every block
/// ends at an `MSR TPIDRRO_EL0, X0` the dispatcher interprets alone, and that
/// instruction must see the X0 the block before it just incremented, not the
/// value of some earlier write-back.
#[cfg(feature = "jit")]
#[test]
fn fs_interpreted_instruction_sees_the_registers_the_block_before_it_wrote() {
    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        0xD51B_D060,                   // MSR TPIDRRO_EL0, X0 (interpreted)
        0xD61F_00A0,                   // BR X5
    ];
    let mut engine = smp_engine(&[&code]);
    fs_board(&mut engine).vcpus[0].arch.write_x(5, 0x1000);
    engine.set_jit(true).unwrap();

    assert_eq!(engine.run_jit(3_000), crate::StopReason::Quantum);

    let arch = &fs_board(&mut engine).vcpus[0].arch;
    let (x0, tpidrro) = (arch.read_x(0), arch.tpidrro_el0);
    assert!(x0 >= 900, "the loop ran only {x0} times");
    assert!(
        x0 - tpidrro <= 1,
        "MSR stored X0 = {tpidrro} while the guest had counted to {x0}"
    );
}

/// Issue #10: with the write-back deferred, an interrupt taken after a plain
/// block must still be entered with that block's registers -- the exception
/// entry saves PC and NZCV, and the handler reads the X registers. The block
/// sets X1 and NZCV, then unmasks a pending IRQ, so the interrupt follows it
/// directly.
#[cfg(feature = "jit")]
#[test]
fn fs_interrupt_after_a_plain_block_is_entered_with_its_registers() {
    let code = [
        0xB100_0421,   // ADDS X1, X1, #1   (X1 = -1: result 0, Z and C set)
        MSR_DAIFCLR_2, // unmask IRQ: ends the block, the IRQ is pending
        encode_add_imm(1, 0, 1, 0, 0),
        encode_b(-1),
    ];
    let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
        // IRQ from the current EL with SP_ELx: VBAR + 0x280.
        fs_load_words(m, 0x1280, &[encode_b(0)]);
    };
    let mut engine = build_fs_mmu_engine(true, &code, setup);
    {
        let a = fs_a64(&mut engine);
        a.vbar_el1 = 0x1000;
        a.daif = 0xF;
        a.write_x(1, u64::MAX);
    }
    let line = Arc::new(AtomicBool::new(true));
    fs_board(&mut engine).irq_lines.push(Arc::clone(&line));

    assert_eq!(engine.run_jit(50), crate::StopReason::Quantum);
    let a = fs_a64(&mut engine);
    assert!((0x1280..0x1284).contains(&a.pc), "pc = {:#x}", a.pc);
    assert_eq!(a.elr_el1, 0x1008, "the IRQ returns past the unmask");
    assert_eq!(a.read_x(1), 0, "the handler sees the block's X1");
    assert_eq!(
        a.spsr_el1 >> 28,
        0b0110,
        "the IRQ saved stale flags: SPSR_EL1 = {:#x}",
        a.spsr_el1
    );
}

/// Issue #10: an engine event gets the whole engine between two blocks, so a
/// deferred write-back must land before it runs, and what the event writes
/// must not be overwritten by the flat image afterwards. The event copies X0
/// into X7 and adds a million to X0; the loop keeps counting in X0.
#[cfg(feature = "jit")]
#[test]
fn fs_event_between_plain_blocks_reads_and_writes_the_current_registers() {
    const BUMP: u64 = 1_000_000;
    let code = fs_dispatch_per_block_loop(1);
    for jit in [false, true] {
        let mut engine = smp_engine(&[&code]);
        fs_board(&mut engine).vcpus[0].arch.write_x(5, 0x1000);
        if jit {
            engine.set_jit(true).unwrap();
        }
        engine.post_callback_after(1_000, |e: &mut HelmEngine<VirtualTiming>| {
            let a = &mut fs_board(e).vcpus[0].arch;
            let x0 = a.read_x(0);
            a.write_x(7, x0);
            a.write_x(0, x0 + BUMP);
        });
        let stop = if jit {
            engine.run_jit(4_000)
        } else {
            engine.run(4_000)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = &fs_board(&mut engine).vcpus[0].arch;
        let (x0, x7) = (a.read_x(0), a.read_x(7));
        assert!(
            (400..=600).contains(&x7),
            "jit={jit}: the event saw X0 = {x7} after ~1000 instructions"
        );
        assert!(
            x0 > x7 + BUMP && x0 - x7 - BUMP <= 1_600,
            "jit={jit}: the event's write to X0 was lost or the count is off: X0 = {x0}, X7 = {x7}"
        );
    }
}

/// The neighbour of the test above, issue #10: what lets a dispatch keep its
/// context is that nothing but compiled code touched the vCPU since the last
/// block. An engine event that runs between two blocks may change anything --
/// here it moves TTBR0_EL1 to page tables that map the data page to another
/// frame -- and the very next block must see it, as the interpreter does.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_mmu_change_made_between_blocks_is_honoured_by_the_next_block() {
    const L1B: u64 = 0x14000;
    const L2B: u64 = 0x15000;
    const L3B: u64 = 0x16000;
    let code = [
        0xF940_0022, // LDR X2, [X1]
        0xD61F_00A0, // BR X5
    ];
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, |m, a| {
            fs_test_map(m, 0x20000, 0x30000);
            m.ram.load_bytes(0x30000, &0xAAAAu64.to_le_bytes());
            m.ram.load_bytes(0x40000, &0xBBBBu64.to_le_bytes());
            // A second set of tables: same code mapping, data at 0x40000.
            m.ram.load_bytes(L1B, &(L2B | 0x3).to_le_bytes());
            m.ram.load_bytes(L2B, &(L3B | 0x3).to_le_bytes());
            let l3 = |va: u64| L3B + ((va >> 12) & 0x1FF) * 8;
            m.ram
                .load_bytes(l3(0x1000), &fs_test_leaf(0x1000).to_le_bytes());
            m.ram
                .load_bytes(l3(0x20000), &fs_test_leaf(0x40000).to_le_bytes());
            a.write_x(1, 0x20000);
            a.write_x(5, 0x1000);
        });
        engine.post_callback_after(1_000, |e: &mut HelmEngine<VirtualTiming>| {
            let board = fs_board(e);
            board.vcpus[0].arch.ttbr0_el1 = L1B;
            board.vcpus[0].fs.tlb.flush();
        });
        let stop = if jit {
            engine.run_jit(4_000)
        } else {
            engine.run(4_000)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        fs_board(&mut engine).vcpus[0].arch.read_x(2)
    };
    assert_eq!(
        run(false),
        0xBBBB,
        "the interpreter must see the new mapping"
    );
    assert_eq!(
        run(true),
        0xBBBB,
        "a block after the change read the old frame"
    );
}

/// The other neighbour, issue #10: with two vCPUs the scheduler alternates
/// between them every dispatch, and each block must run on the registers and
/// memory view of the vCPU it was dispatched for -- never on the image the
/// previous block (another vCPU's) left behind.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_alternating_vcpus_each_run_on_their_own_registers() {
    const BLOCKS: u64 = 2_000;
    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        0xF900_00C0,                   // STR X0, [X6]
        0xD61F_00A0,                   // BR X5
    ];
    let mut engine = smp_engine(&[&code, &code]);
    const SLOT: [u64; 2] = [0x4000_8000, 0x4000_9000];
    const MARK: [u64; 2] = [0x1111, 0x2222];
    for (i, vcpu) in fs_board(&mut engine).vcpus.iter_mut().enumerate() {
        vcpu.arch.write_x(0, 0);
        vcpu.arch.write_x(5, 0x1000 * (i as u64 + 1));
        vcpu.arch.write_x(6, SLOT[i]);
        vcpu.arch.write_x(7, MARK[i]);
    }
    engine.set_jit(true).unwrap();

    assert_eq!(engine.run_jit(3 * BLOCKS), crate::StopReason::Quantum);

    let mut total = 0;
    for i in 0..2 {
        let x0 = fs_board(&mut engine).vcpus[i].arch.read_x(0);
        let x7 = fs_board(&mut engine).vcpus[i].arch.read_x(7);
        let stored = peek_u64(&mut engine, SLOT[i]);
        assert!(x0 > BLOCKS / 4, "vCPU {i} ran only {x0} blocks");
        assert_eq!(x7, MARK[i], "vCPU {i} ran on another vCPU's registers");
        assert!(
            stored == x0 || stored + 1 == x0,
            "vCPU {i} stored {stored} but counted {x0}: its store went elsewhere"
        );
        total += x0;
    }
    assert!(total >= BLOCKS - 4, "{total} blocks in all");
}

// ── Issue #111: lone system-register fallbacks in FS ─────────────────────

/// `TLBI VMALLE1` (a `Sys` instruction).
#[cfg(feature = "jit")]
const TLBI_VMALLE1: u32 = 0xD508_871F;

/// Issue #111: FS compiled code cannot contain `MRS`, `MSR` or `SYS`, so each
/// one is a block start the JIT refuses and the dispatcher interprets alone.
/// Around that one interpreted instruction it committed the flat register
/// image the vCPU's state already held, rebuilt it twice afterwards, and
/// re-derived the vCPU activation and the whole dispatch context, although a
/// system-register access that retires normally changes none of what they
/// hold that a check cannot see. An idle L4Re guest interprets ~20 of these
/// per timer tick, ~800 ns of host time each.
#[cfg(feature = "jit")]
#[test]
fn fs_lone_sysreg_fallback_does_not_rebuild_the_dispatch_context() {
    const ITERS: u64 = 1_000;
    for (name, insn) in [
        ("MRS X1, TPIDR_EL1", encode_mrs(1, 1, 0, 13, 0, 4)),
        ("MSR TPIDR_EL1, X0", encode_msr(0, 1, 0, 13, 0, 4)),
        ("MSR DAIFSet, #2", MSR_DAIFSET_2),
        ("TLBI VMALLE1", TLBI_VMALLE1),
    ] {
        // The refused instruction, then a block of its own: ADD, BR back.
        let code = [insn, encode_add_imm(1, 0, 1, 0, 0), 0xD61F_00A0];
        let mut engine = smp_engine(&[&code]);
        {
            let arch = &mut fs_board(&mut engine).vcpus[0].arch;
            arch.write_x(5, 0x1000);
            arch.tpidr_el1 = 0x1234;
        }
        engine.set_jit(true).unwrap();
        crate::jit::FS_JIT_CONTEXT_REBUILDS.with(|n| n.set(0));

        // Three instructions per iteration.
        assert_eq!(engine.run_jit(3 * ITERS), crate::StopReason::Quantum);

        let (ran, x1) = {
            let arch = &fs_board(&mut engine).vcpus[0].arch;
            (arch.read_x(0), arch.read_x(1))
        };
        assert!(ran >= ITERS - 2, "{name}: the loop ran only {ran} times");
        if name.starts_with("MRS") {
            assert_eq!(
                x1, 0x1234,
                "{name}: the interpreted MRS read the wrong value"
            );
        }
        let rebuilds = crate::jit::FS_JIT_CONTEXT_REBUILDS.with(|n| n.get());
        assert!(
            rebuilds * 10 < ran,
            "{name}: {rebuilds} context rebuilds for {ran} interpreted instructions"
        );
    }
}

/// The neighbours of the test above, issue #111: what lets the dispatcher keep
/// its context after an interpreted system-register access is that the access
/// retired normally and changed nothing the context was derived from. One
/// that traps enters another EL: here `HCR_EL2.TVM` sends EL1's write of
/// `TTBR0_EL1` to EL2, and the JIT must arrive where the interpreter does.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_trapped_msr_enters_el2_like_the_interpreter() {
    let code = [
        encode_msr(3, 1, 0, 2, 0, 0),  // MSR TTBR0_EL1, X3  (traps: HCR_EL2.TVM)
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1     (never reached)
        encode_b(-1),
    ];
    let run = |jit: bool| {
        let mut engine = smp_engine(&[&code]);
        engine
            .with_system_memory_mut(|sys| fs_load_words(sys, 0x1400, &[encode_b(0)]))
            .expect("system memory");
        {
            let arch = &mut fs_board(&mut engine).vcpus[0].arch;
            arch.hcr_el2 = 1 << 26; // TVM
            arch.vbar_el2 = 0x1000; // lower EL, AArch64, sync: + 0x400
            arch.write_x(3, 0xDEAD_0000);
        }
        let stop = if jit {
            engine.set_jit(true).unwrap();
            engine.run_jit(50)
        } else {
            engine.run(50)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = &fs_board(&mut engine).vcpus[0].arch;
        (
            a.current_el,
            a.pc,
            a.elr_el2,
            a.esr_el2,
            a.ttbr0_el1,
            a.read_x(0),
        )
    };
    let interp = run(false);
    assert_eq!(
        (interp.0, interp.1, interp.2),
        (2, 0x1400, 0x1000),
        "interpreter: the MSR trapped to EL2"
    );
    assert_eq!(run(true), interp, "EL, PC, ELR_EL2, ESR_EL2, TTBR0_EL1, X0");
}

/// Issue #111, the other side: an interpreted `MSR` that changes the
/// translation regime -- a new `TTBR0_EL1`, then `TLBI` -- must reach the
/// next compiled load, which then reads the frame the new tables map.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_msr_ttbr0_is_honoured_by_the_next_block() {
    const L1B: u64 = 0x14000;
    const L2B: u64 = 0x15000;
    const L3B: u64 = 0x16000;
    let code = [
        0xF940_0022,                  // LDR X2, [X1]       (old tables: 0xAAAA)
        encode_msr(3, 1, 0, 2, 0, 0), // MSR TTBR0_EL1, X3
        TLBI_VMALLE1,                 // TLBI VMALLE1
        0xF940_0024,                  // LDR X4, [X1]       (new tables: 0xBBBB)
        encode_b(0),
    ];
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, |m, a| {
            fs_test_map(m, 0x20000, 0x30000);
            m.ram.load_bytes(0x30000, &0xAAAAu64.to_le_bytes());
            m.ram.load_bytes(0x40000, &0xBBBBu64.to_le_bytes());
            m.ram.load_bytes(L1B, &(L2B | 0x3).to_le_bytes());
            m.ram.load_bytes(L2B, &(L3B | 0x3).to_le_bytes());
            let l3 = |va: u64| L3B + ((va >> 12) & 0x1FF) * 8;
            m.ram
                .load_bytes(l3(0x1000), &fs_test_leaf(0x1000).to_le_bytes());
            m.ram
                .load_bytes(l3(0x20000), &fs_test_leaf(0x40000).to_le_bytes());
            a.write_x(1, 0x20000);
            a.write_x(3, L1B);
        });
        let stop = if jit {
            engine.run_jit(200)
        } else {
            engine.run(200)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = fs_a64(&mut engine);
        (a.read_x(2), a.read_x(4), a.ttbr0_el1)
    };
    assert_eq!(run(false), (0xAAAA, 0xBBBB, L1B), "interpreter");
    assert_eq!(run(true), (0xAAAA, 0xBBBB, L1B), "JIT");
}

/// Issue #111: an interpreted `MSR DAIFClr` that unmasks an interrupt already
/// pending must have it taken before the next instruction, as on every other
/// dispatch: the instruction after the `MSR` must not run first.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_daifclr_takes_a_pending_irq_before_the_next_instruction() {
    let code = [
        MSR_DAIFCLR_2,                 // MSR DAIFClr, #2
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_b(-1),
    ];
    let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
        // IRQ from the current EL with SP_ELx: VBAR + 0x280.
        fs_load_words(m, 0x1280, &[encode_b(0)]);
    };
    let mut engine = build_fs_mmu_engine(true, &code, setup);
    {
        let a = fs_a64(&mut engine);
        a.vbar_el1 = 0x1000;
        a.daif = 0xF;
    }
    let line = Arc::new(AtomicBool::new(true));
    fs_board(&mut engine).irq_lines.push(Arc::clone(&line));

    assert_eq!(engine.run_jit(50), crate::StopReason::Quantum);
    let a = fs_a64(&mut engine);
    assert_eq!(
        a.elr_el1, 0x1004,
        "the IRQ must be taken right after the MSR"
    );
    assert_eq!(a.read_x(0), 0, "the ADD after the MSR ran before the IRQ");
    assert!((0x1280..0x1284).contains(&a.pc), "pc = {:#x}", a.pc);
}

/// Issue #111: an interpreted write of a timer's compare value that makes it
/// fire raises its interrupt at once (#79), before the next instruction --
/// in the JIT as in the interpreter. The JIT then keeps running on that
/// vCPU, and the interrupt must still be there, not lost to a stale view.
#[cfg(feature = "jit")]
#[test]
fn fs_jit_timer_cval_write_raises_its_interrupt_before_the_next_instruction() {
    let code = [
        0xD51B_E343,                   // MSR CNTV_CVAL_EL0, X3  (X3 = 0: expired)
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_b(-1),
    ];
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&code]);
        {
            let arch = &mut fs_board(&mut engine).vcpus[0].arch;
            arch.cntv_ctl_el0 = 1;
            arch.cntv_cval_el0 = u64::MAX;
            arch.write_x(3, 0);
        }
        let run = |engine: &mut HelmEngine<VirtualTiming>, n: u64| {
            let stop = if jit {
                engine.set_jit(true).unwrap();
                engine.run_jit(n)
            } else {
                engine.run(n)
            };
            assert_eq!(stop, crate::StopReason::Quantum);
        };
        run(&mut engine, 1);
        assert_eq!(fs_board(&mut engine).vcpus[0].arch.pc, 0x1004, "jit={jit}");
        assert_ne!(
            vcpu_timer_ppis(&mut engine, 0) & (1 << 27),
            0,
            "jit={jit}: the timer's interrupt is not pending after the MSR"
        );
        run(&mut engine, 100);
        assert_ne!(
            vcpu_timer_ppis(&mut engine, 0) & (1 << 27),
            0,
            "jit={jit}: the timer's interrupt was lost"
        );
    }
}

// ── Issue #113: guest time ───────────────────────────────────────────────

/// Issue #113: virt.py divided the engine's ticks by a hard-coded 1 GHz,
/// while the guest counts time with its generic counter at `CNTFRQ_EL0`
/// (62.5 MHz on this board), so it reported 16x less time than the guest saw.
/// The engine now reports the counter itself and the frequency the guest is
/// told: 125M ticks at 62.5 MHz are 2 s, and a different CNTFRQ is honoured,
/// not assumed.
#[test]
fn guest_seconds_are_the_counter_over_cntfrq() {
    let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE]]);
    fs_board(&mut engine).clock = 125_000_000;
    let counter = engine.guest_counter().expect("FS has a guest counter");
    assert_eq!(counter.ticks, 125_000_000);
    assert_eq!(counter.frequency_hz, 62_500_000);
    assert_eq!(counter.seconds(), Some(2.0));

    fs_board(&mut engine).vcpus[0].arch.cntfrq_el0 = 25_000_000;
    assert_eq!(engine.guest_counter().and_then(|c| c.seconds()), Some(5.0));

    // The counter is what the guest reads as CNTVCT_EL0.
    fs_board(&mut engine).vcpus[0].arch.cntfrq_el0 = 62_500_000;
    assert_eq!(engine.run(1_000), crate::StopReason::Quantum);
    let ticks = engine.guest_counter().expect("counter").ticks;
    assert_eq!(ticks, fs_board(&mut engine).vcpus[0].arch.cntvct_el0);

    let se = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    assert_eq!(se.guest_counter(), None, "SE has no generic counter");
}

// ── FS vCPU pick (#127) ─────────────────────────────────────────────────
//
// `pick_next_fs_vcpu` runs before every FS JIT dispatch and every
// interpreter FS step: 1.34 times per dispatch on an idle L4Re guest,
// ~246M calls in 1.35G instructions. Its round-robin wrapped the index with
// `%` three times per call -- three hardware divisions, where most of its
// samples landed -- although the index is always below the vCPU count. These
// tests pin the scheduling the cheaper wrap must keep: the order, the wrap,
// skipping WFI-idle and powered-off vCPUs, the runnable count that paces
// the shared counter (#84), and a start index out of range.

fn picks(engine: &mut HelmEngine<VirtualTiming>, n: usize) -> Vec<Option<usize>> {
    let board = fs_board(engine);
    (0..n)
        .map(|_| HelmEngine::<VirtualTiming>::pick_next_fs_vcpu(board))
        .collect()
}

#[test]
fn fs_vcpu_pick_round_robins_over_runnable_vcpus_and_wraps() {
    let spin: &[u32] = &[B_BACK_ONE];
    let mut engine = smp_engine(&[spin, spin, spin]);
    assert_eq!(
        picks(&mut engine, 7),
        [0, 1, 2, 0, 1, 2, 0].map(Some),
        "every vCPU runnable: plain round robin"
    );
    assert_eq!(fs_board(&mut engine).running, 3);

    // vCPU 1 asleep in WFI with nothing pending is skipped, and stops
    // counting as runnable for the shared counter.
    fs_board(&mut engine).vcpus[1].fs.wfi_idle = true;
    assert_eq!(picks(&mut engine, 4), [2, 0, 2, 0].map(Some));
    assert_eq!(fs_board(&mut engine).running, 2);

    // vCPU 2 powered off as well, with the next start pointing at it: the
    // pick wraps past the end to vCPU 0.
    let board = fs_board(&mut engine);
    board.vcpus[2].powered_on = false;
    board.next_vcpu = 2;
    assert_eq!(picks(&mut engine, 3), [0, 0, 0].map(Some));
    assert_eq!(fs_board(&mut engine).next_vcpu, 1);
    assert_eq!(fs_board(&mut engine).running, 1);
}

#[test]
fn fs_vcpu_pick_starts_from_an_out_of_range_index_as_its_remainder() {
    let spin: &[u32] = &[B_BACK_ONE];
    let mut engine = smp_engine(&[spin, spin, spin]);
    // Nothing keeps `next_vcpu` below the count by construction: 7 starts
    // at 7 % 3 = 1, as it always has.
    fs_board(&mut engine).next_vcpu = 7;
    assert_eq!(picks(&mut engine, 3), [1, 2, 0].map(Some));
}

#[test]
fn fs_vcpu_pick_on_one_vcpu_returns_it_until_it_sleeps() {
    let spin: &[u32] = &[B_BACK_ONE];
    let mut engine = smp_engine(&[spin]);
    assert_eq!(picks(&mut engine, 3), [Some(0); 3]);
    assert_eq!(fs_board(&mut engine).next_vcpu, 0);
    assert_eq!(fs_board(&mut engine).running, 1);

    // Asleep with nothing pending: nobody to run, and the counter still
    // moves at the pace of one vCPU.
    fs_board(&mut engine).vcpus[0].fs.wfi_idle = true;
    assert_eq!(picks(&mut engine, 2), [None; 2]);
    assert_eq!(fs_board(&mut engine).running, 1);

    // Its IRQ line rising is synced into `irq_pending` and wakes it.
    fs_board(&mut engine).irq_lines[0].store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(picks(&mut engine, 1), [Some(0)]);
    let board = fs_board(&mut engine);
    assert!(board.vcpus[0].fs.irq_pending && !board.vcpus[0].fs.wfi_idle);
    board.irq_lines[0].store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(picks(&mut engine, 1), [Some(0)]);
    assert!(!fs_board(&mut engine).vcpus[0].fs.irq_pending);

    // Powered off, it is never picked, and the start index stays put.
    let board = fs_board(&mut engine);
    board.vcpus[0].powered_on = false;
    board.next_vcpu = 5;
    assert_eq!(picks(&mut engine, 2), [None; 2]);
    assert_eq!(fs_board(&mut engine).next_vcpu, 5);
}

// ── Issue #296: the CPU model's architecture version sets PAuth ─────────

/// `set_cpu_model` took only a model name, so what pointer authentication a
/// machine advertised could not follow an architecture version or pick an
/// algorithm. Every vCPU must get the same fields. Issue #296.
#[test]
fn set_cpu_model_with_an_arch_version_programs_pauth_on_every_vcpu() {
    use crate::platform::arm_virt::ArmVirtGicVersion;
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0x4000_0000,
        64 << 20,
    );
    engine
        .install_arm_virt_board(
            64,
            2,
            ArmVirtGicVersion::V3,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    let mut sim = HelmSim::VirtualTiming(engine);
    // (ISAR1 APA, ISAR1 GPA, ISAR2 APA3, ISAR2 GPA3) of every vCPU.
    let fields = |sim: &mut HelmSim| -> Vec<(u64, u64, u64, u64)> {
        let HelmSim::VirtualTiming(e) = sim else {
            unreachable!()
        };
        fs_board(e)
            .vcpus
            .iter()
            .map(|v| {
                let (i1, i2) = (v.arch.id_aa64isar1_el1, v.arch.id_aa64isar2_el1);
                (i1 >> 4 & 0xF, i1 >> 24 & 0xF, i2 >> 12 & 0xF, i2 >> 8 & 0xF)
            })
            .collect()
    };

    sim.set_cpu_model("cortex-a55").unwrap();
    assert_eq!(fields(&mut sim), vec![(0, 0, 0, 0); 2], "Armv8.2: no PAuth");

    sim.set_cpu_model_with("cortex-a55", Some("v8.6"), None)
        .unwrap();
    assert_eq!(
        fields(&mut sim),
        vec![(5, 1, 0, 0); 2],
        "QARMA5 level 5 (#296 user decision)"
    );

    sim.set_cpu_model_with("cortex-a55", Some("v8.7"), Some("qarma3"))
        .unwrap();
    assert_eq!(fields(&mut sim), vec![(0, 0, 5, 1); 2], "QARMA3 level 5");

    // QARMA3 is selectable from Armv8.3 (user decision recorded on #296).
    sim.set_cpu_model_with("cortex-a55", Some("v8.3"), Some("qarma3"))
        .unwrap();
    assert_eq!(fields(&mut sim), vec![(0, 0, 1, 1); 2], "QARMA3 at v8.3");
    assert!(sim
        .set_cpu_model_with("cortex-a55", Some("v8.2"), Some("qarma3"))
        .is_err());
    assert!(sim
        .set_cpu_model_with("cortex-a55", Some("v7.0"), None)
        .is_err());
    assert!(sim
        .set_cpu_model_with("cortex-a55", None, Some("impdef"))
        .is_err());
}
