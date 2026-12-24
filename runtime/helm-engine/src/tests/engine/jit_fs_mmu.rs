use super::helpers::*;
use super::*;

/// With dynasm as the only backend the memory instructions under test must
/// have been compiled, not interpreted through the fallback; only the
/// `interpreted_insns` the test deliberately leaves uncompilable may fall back.
#[cfg(feature = "jit")]
fn assert_ran_as_compiled_code(run: &FsMmuRun, interpreted_insns: u64) {
    // Only the dynasm-only build can promise that nothing falls back; with the
    // stencil backend present the fallback count is not pinned, so the figure
    // has nothing to be compared against.
    #[cfg(not(all(feature = "jit-dynasm", not(feature = "jit-stencil"))))]
    let _ = interpreted_insns;
    let stats = run.engine.jit_perf_stats();
    assert!(
        stats.blocks_executed.get() >= 1,
        "no compiled block ran; the test would only exercise the interpreter"
    );
    #[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
    assert_eq!(
        stats.fallback_count.get(),
        interpreted_insns,
        "a memory instruction fell back to the interpreter"
    );
}

/// The old FS helper translated only the first address of an access, so an
/// 8-byte store whose bytes straddle two pages wrote all of them into the
/// frame of the first page and none into the second. Issue #27.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_store_across_a_page_boundary_reaches_both_frames() {
    // Adjacent virtual pages, non-adjacent frames.
    const VA: u64 = 0x20FFC;
    let code = [
        encode_str_x_uimm(0, 1, 0), // STR X0, [X1]
        encode_ldr_x_uimm(0, 1, 2), // LDR X2, [X1]
        encode_b(0),                // B .
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        fs_test_map(m, 0x20000, 0x30000);
        fs_test_map(m, 0x21000, 0x50000);
        a.write_x(0, 0x8877_6655_4433_2211);
        a.write_x(1, VA);
    };
    let mut jit = run_fs_mmu_guest(true, &code, 30, setup);
    assert_ran_as_compiled_code(&jit, 0);
    assert_eq!(
        jit.mem(0x30FFC) & 0xFFFF_FFFF,
        0x4433_2211,
        "low half, first frame"
    );
    assert_eq!(
        jit.mem(0x50000) & 0xFFFF_FFFF,
        0x8877_6655,
        "high half, second frame"
    );
    assert_eq!(
        jit.mem(0x31000),
        0,
        "the old helper spilled into the next physical page"
    );
    assert_eq!(
        jit.x(2),
        0x8877_6655_4433_2211,
        "straddling load reads both frames"
    );
}

/// A compiled store to a page-table page left the TLB holding the old
/// translation, so the next load still read the old frame; the interpreter
/// flushes the TLB on such a store. Issue #27.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_store_to_a_page_table_takes_effect_for_the_next_load() {
    let entry_pa = FS_TEST_L3 + ((0x20000u64 >> 12) & 0x1FF) * 8;
    let code = [
        encode_ldr_x_uimm(0, 1, 2), // LDR X2, [X1]   (TLB now holds VA 0x20000)
        encode_str_x_uimm(0, 4, 3), // STR X3, [X4]   (new leaf -> 0x50000)
        encode_ldr_x_uimm(0, 1, 5), // LDR X5, [X1]
        encode_b(0),                // B .
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        fs_test_map(m, 0x20000, 0x30000);
        m.ram.load_bytes(0x30000, &0x1111u64.to_le_bytes());
        m.ram.load_bytes(0x50000, &0x2222u64.to_le_bytes());
        a.write_x(1, 0x20000);
        a.write_x(3, fs_test_leaf(0x50000));
        a.write_x(4, entry_pa);
    };
    let interp = run_fs_mmu_guest(false, &code, 30, setup);
    assert_eq!(interp.x(2), 0x1111);
    assert_eq!(interp.x(5), 0x2222, "interpreter sees the new frame");

    let jit = run_fs_mmu_guest(true, &code, 30, setup);
    assert_ran_as_compiled_code(&jit, 0);
    assert_eq!(jit.x(2), 0x1111);
    assert_eq!(jit.x(5), 0x2222, "compiled code must see the new frame too");
}

/// A compiled plain store did not drop the exclusive reservation, so the
/// following STXR succeeded where the interpreter makes it fail. Issue #27.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_store_clears_the_exclusive_reservation_like_the_interpreter() {
    let code = [
        0xC85F_7C22,                // LDXR X2, [X1]
        encode_str_x_uimm(0, 1, 3), // STR X3, [X1]
        0xC804_7C25,                // STXR W4, X5, [X1]
        encode_ldr_x_uimm(0, 1, 6), // LDR X6, [X1]
        encode_b(0),                // B .
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        fs_test_map(m, 0x20000, 0x30000);
        m.ram.load_bytes(0x30000, &0x1u64.to_le_bytes());
        a.write_x(1, 0x20000);
        // Same value as in memory: STXR's value check would pass, so only the
        // cleared reservation can make it fail.
        a.write_x(3, 0x1);
        a.write_x(5, 0x99);
    };
    let interp = run_fs_mmu_guest(false, &code, 30, setup);
    assert_eq!(
        interp.x(4),
        1,
        "interpreter: STXR fails after a plain store"
    );
    assert_eq!(interp.x(6), 0x1, "the failed STXR must not store");

    let jit = run_fs_mmu_guest(true, &code, 30, setup);
    assert_ran_as_compiled_code(&jit, 2);
    assert_eq!(jit.x(4), interp.x(4), "STXR status");
    assert_eq!(jit.x(6), interp.x(6), "memory after STXR");
}

// -- JIT code cache: compiled blocks must never outlive the code they came from ---

#[cfg(feature = "jit")]
fn encode_bl(imm26: i32) -> u32 {
    0x9400_0000 | ((imm26 as u32) & 0x03FF_FFFF)
}

/// `IC IVAU, Xt`.
#[cfg(feature = "jit")]
fn encode_ic_ivau(rt: u32) -> u32 {
    0xD50B_7520 | rt
}

#[cfg(feature = "jit")]
const ENCODE_DSB_ISH: u32 = 0xD503_3B9F;
#[cfg(feature = "jit")]
const ENCODE_ISB: u32 = 0xD503_3FDF;
#[cfg(feature = "jit")]
const ENCODE_RET: u32 = 0xD65F_03C0;
/// `STR W3, [X1]`.
#[cfg(feature = "jit")]
const ENCODE_STR_W3_X1: u32 = 0xB900_0023;

/// Main code at VA 0x1000 calls `f` (VA 0x2000, a page of its own: `MOVZ X0,
/// #1; RET`), overwrites `f`'s first instruction with `MOVZ X0, #2`, runs
/// `IC IVAU` for it and, if `call_again`, calls `f` a second time.
#[cfg(feature = "jit")]
fn patching_guest(call_again: bool) -> Vec<u32> {
    let mut code = vec![
        encode_bl(0x400),                   // BL f
        encode_orr_reg(1, 0, 0, 0, 31, 10), // MOV X10, X0   (first result)
        ENCODE_STR_W3_X1,                   // STR W3, [X1]  (patch f)
        encode_ic_ivau(1),                  // IC IVAU, X1
        ENCODE_DSB_ISH,
        ENCODE_ISB,
    ];
    if call_again {
        code.push(encode_bl(0x3FA)); // BL f   (from 0x1018)
    }
    code.push(encode_b(0)); // B .
    code
}

#[cfg(feature = "jit")]
fn patching_guest_setup(m: &mut HelmAddressSpace, a: &mut Aarch64ArchState) {
    fs_test_map(m, 0x2000, 0x2000);
    fs_load_words(m, 0x2000, &[encode_movz(0, 1, 0), ENCODE_RET]);
    a.write_x(1, 0x2000);
    a.write_x(3, encode_movz(0, 2, 0) as u64);
}

/// The block cache was keyed by virtual PC alone, so after the guest changed
/// the page-table entry of an address the old frame's block still ran there.
/// Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_remapped_address_runs_the_new_code() {
    const VA: u64 = 0x20000;
    let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
        fs_test_map(m, VA, 0x30000);
        fs_load_words(m, 0x30000, &[encode_movz(0, 1, 0), encode_b(0)]);
        fs_load_words(m, 0x40000, &[encode_movz(0, 2, 0), encode_b(0)]);
    };
    let mut engine = build_fs_mmu_engine(true, &[encode_b(0)], setup);
    fs_a64(&mut engine).pc = VA;
    assert_eq!(engine.run_jit(20), crate::StopReason::Quantum);
    assert!(engine.jit_perf_stats().blocks_executed.get() >= 1);
    let mut run = FsMmuRun { engine };
    assert_eq!(run.x(0), 1, "first frame's code");

    {
        let board = run
            .engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .expect("system board");
        fs_test_map(&mut board.sys_mem, VA, 0x40000);
        board.vcpus[0].fs.tlb.flush();
    }
    fs_a64(&mut run.engine).pc = VA;
    assert_eq!(run.engine.run_jit(20), crate::StopReason::Quantum);
    assert_eq!(run.x(0), 2, "the remapped address must run the new frame");
}

/// `IC IVAU` was a silent no-op, so a function the guest patched and
/// invalidated kept running its compiled, pre-patch body. Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_patched_code_runs_after_ic_ivau() {
    let code = patching_guest(true);
    let interp = run_fs_mmu_guest(false, &code, 60, patching_guest_setup);
    assert_eq!((interp.x(10), interp.x(0)), (1, 2), "interpreter");

    let jit = run_fs_mmu_guest(true, &code, 60, patching_guest_setup);
    assert_eq!(jit.x(10), 1, "first call runs the original code");
    assert_eq!(jit.x(0), 2, "second call must run the patched code");
}

/// Over-correction check: `IC IVAU` for one page must drop only the blocks of
/// that page. (The block of `f` going away is what shows the IC took effect.)
/// Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_ic_ivau_keeps_blocks_on_other_pages() {
    let code = patching_guest(false);
    let jit = run_fs_mmu_guest(true, &code, 60, patching_guest_setup);
    assert_eq!(jit.x(10), 1);
    assert!(
        jit_cached_block_insns(&jit.engine, 0x1000, Some(1)).is_some(),
        "the block of the calling page must survive an IC for another page"
    );
    assert!(
        jit_cached_block_insns(&jit.engine, 0x2000, Some(2)).is_none(),
        "the block of the invalidated page must be gone"
    );
}

/// A block read straight on across a page boundary would be keyed by the
/// physical page of its first instruction while holding the next virtual
/// page's code, which sits in an unrelated frame. Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_block_stops_at_the_page_end() {
    // Adjacent virtual pages, non-adjacent frames.
    let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
        fs_test_map(m, 0x20000, 0x30000);
        fs_test_map(m, 0x21000, 0x50000);
        fs_load_words(m, 0x30FF0, &[encode_add_imm(1, 0, 1, 0, 0); 4]);
        fs_load_words(
            m,
            0x50000,
            &[
                encode_add_imm(1, 0, 10, 0, 0),
                encode_add_imm(1, 0, 10, 0, 0),
                encode_b(0),
            ],
        );
    };
    let start = |engine: &mut HelmEngine<VirtualTiming>| fs_a64(engine).pc = 0x20FF0;
    let mut interp_engine = build_fs_mmu_engine(false, &[encode_b(0)], setup);
    start(&mut interp_engine);
    assert_eq!(interp_engine.run(30), crate::StopReason::Quantum);
    let interp = FsMmuRun {
        engine: interp_engine,
    };
    assert_eq!(interp.x(0), 24);

    let mut engine = build_fs_mmu_engine(true, &[encode_b(0)], setup);
    start(&mut engine);
    assert_eq!(engine.run_jit(30), crate::StopReason::Quantum);
    let jit = FsMmuRun { engine };
    assert_eq!(jit.x(0), interp.x(0), "result of the straight-line code");
    let first = jit_cached_block_insns(&jit.engine, 0x20FF0, Some(0x30))
        .expect("block at the end of the first page");
    assert!(
        first <= 4,
        "block holds {first} instructions; only 4 fit before the page end"
    );
}

/// A jump into an unmapped page must raise the instruction abort the
/// interpreter raises, not be compiled from whatever the fetch returned.
/// Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_jump_to_an_unmapped_page_takes_the_instruction_abort() {
    let code = [0xD61F_0020u32]; // BR X1
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        a.write_x(1, 0x7000);
        // Vector for a synchronous exception from EL1 with SPx: VBAR + 0x200.
        fs_load_words(m, 0x1200, &[encode_b(0)]);
    };
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, setup);
        fs_a64(&mut engine).vbar_el1 = 0x1000;
        let stop = if jit {
            engine.run_jit(20)
        } else {
            engine.run(20)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = fs_a64(&mut engine);
        (a.elr_el1, a.esr_el1, a.far_el1, a.pc)
    };
    let interp = run(false);
    assert_eq!(interp.0, 0x7000, "interpreter: ELR_EL1");
    assert_eq!(interp.3, 0x1200, "interpreter: PC at the vector");
    assert_eq!(run(true), interp, "ELR_EL1, ESR_EL1, FAR_EL1, PC");
}

/// SE-mode engine with `code` at 0x1000 and `f` at 0x2000, compiled code only
/// (one interpreted instruction at a time).
#[cfg(feature = "jit")]
fn se_patching_engine(call_again: bool) -> HelmEngine<VirtualTiming> {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        interp_fallback_batch_insns: 1,
        ..DEFAULT_RUNTIME_CONFIG
    });
    let bytes = |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };
    engine.load_bytes(0x1000, &bytes(&patching_guest(call_again)));
    engine.load_bytes(0x2000, &bytes(&[encode_movz(0, 1, 0), ENCODE_RET]));
    engine.set_pc(0x1000);
    let a64 = fs_a64(&mut engine);
    a64.write_x(1, 0x2000);
    a64.write_x(3, encode_movz(0, 2, 0) as u64);
    engine
}

/// Same defect as the FS test, in SE mode where blocks are keyed by virtual
/// PC: `IC IVAU` did not reach the block cache. Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_se_patched_code_runs_after_ic_ivau() {
    let mut engine = se_patching_engine(true);
    assert_eq!(engine.run_jit(60), crate::StopReason::Quantum);
    let a64 = fs_a64(&mut engine);
    assert_eq!(a64.read_x(10), 1, "first call runs the original code");
    assert_eq!(a64.read_x(0), 2, "second call must run the patched code");
}

/// `munmap` frees guest memory a later `mmap` may reuse for different code,
/// yet the blocks compiled from the old contents stayed in the cache.
/// Issue #26.
#[cfg(feature = "jit")]
#[test]
fn jit_se_munmap_drops_compiled_blocks() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    let mut state = Aarch64ArchState::new();
    state.pc = 0x1000;
    engine
        .session
        .replace_primary(HelmCore::Aarch64(Aarch64Core::Syscall {
            state,
            handler: crate::se::linux_aarch64::LinuxAarch64SyscallHandler::new(0x3000),
        }));
    engine.set_jit(true).unwrap();
    // Two blocks on different pages that branch to each other.
    let words = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    engine.load_bytes(
        0x1000,
        &words(&[encode_add_imm(1, 0, 1, 5, 5), encode_b(0x3FF)]),
    );
    engine.load_bytes(
        0x2000,
        &words(&[encode_add_imm(1, 0, 1, 6, 6), encode_b(-0x401)]),
    );
    assert_eq!(engine.run_jit(40), crate::StopReason::Quantum);
    assert!(jit_cached_block_insns(&engine, 0x1000, None).is_some());
    assert!(jit_cached_block_insns(&engine, 0x2000, None).is_some());

    {
        let a64 = fs_a64(&mut engine);
        a64.write_x(0, 0x1000);
        a64.write_x(1, 0x1000);
    }
    let stop = engine.dispatch_aarch64_syscall(crate::se::linux_aarch64::nr::MUNMAP);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert!(
        jit_cached_block_insns(&engine, 0x1000, None).is_none(),
        "the block inside the unmapped range must be gone"
    );
    assert!(
        jit_cached_block_insns(&engine, 0x2000, None).is_some(),
        "a block outside the unmapped range must stay"
    );
}

/// LDTR at EL1 must check the page as EL0 would (issue #38): on a page only
/// EL1 may read, the privileged LDUR beside it succeeds and the LDTR takes a
/// permission fault. The JIT copies the interpreter's decode, which folded
/// LDTR into LDUR, so a compiled block would have read the page the same way;
/// it must end up where the interpreter does.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_ldtr_at_el1_faults_on_an_el1_only_page_like_the_interpreter() {
    const DATA_VA: u64 = 0x20000;
    const SENTINEL: u64 = 0xDEAD_BEEF_0BAD_F00D;
    let code = [
        0xF840_0041u32, // LDUR X1, [X2]
        0xF840_0843u32, // LDTR X3, [X2]
        encode_b(0),    // B .
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        // AP[2:1] = 0b00: read/write at EL1, no access at EL0.
        fs_test_map(m, DATA_VA, 0x30000);
        m.ram
            .load_bytes(0x30000, &0x1122_3344_5566_7788u64.to_le_bytes());
        // Vector for a synchronous exception from EL1 with SPx: VBAR + 0x200.
        fs_load_words(m, 0x1200, &[encode_b(0)]);
        a.write_x(2, DATA_VA);
        a.write_x(3, SENTINEL);
    };
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, setup);
        fs_a64(&mut engine).vbar_el1 = 0x1000;
        let stop = if jit {
            engine.run_jit(20)
        } else {
            engine.run(20)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = fs_a64(&mut engine);
        (
            a.read_x(1),
            a.read_x(3),
            a.elr_el1,
            a.esr_el1,
            a.far_el1,
            a.pc,
        )
    };
    let interp = run(false);
    assert_eq!(
        interp.0, 0x1122_3344_5566_7788,
        "interpreter: LDUR reads the page"
    );
    assert_eq!(
        interp.1, SENTINEL,
        "interpreter: the faulting LDTR leaves X3"
    );
    assert_eq!(interp.2, 0x1004, "interpreter: ELR_EL1 is the LDTR");
    assert_eq!(
        interp.3 & 0x3F,
        0b00_1111,
        "interpreter: permission fault, level 3"
    );
    assert_eq!(interp.4, DATA_VA, "interpreter: FAR_EL1");
    assert_eq!(interp.5, 0x1200, "interpreter: PC at the vector");
    assert_eq!(run(true), interp, "X1, X3, ELR_EL1, ESR_EL1, FAR_EL1, PC");
}
