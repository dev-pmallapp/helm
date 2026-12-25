use super::helpers::*;
use super::*;

/// `ADD X0, X0, #1` then a branch back to it: the smallest compiled loop.
#[cfg(feature = "jit")]
const FS_COUNTING_LOOP: [u32; 2] = [
    0x9100_0400, // ADD X0, X0, #1
    0x17FF_FFFF, // B .-4
];

/// Two powered-on vCPUs that each count in a compiled loop must both make
/// progress, each in its own registers. The old dispatcher ran whichever vCPU
/// was active when `run_jit` was called and never asked the scheduler again,
/// so the secondary stayed where it was; and it would have written the loop's
/// registers back to the wrong vCPU had it ever switched. Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_secondary_vcpu_is_not_starved() {
    use crate::platform::arm_virt::ArmVirtGicVersion;
    const BASE: [u64; 2] = [0x1111_0000_0000, 0x2222_0000_0000];
    const MARK: [u64; 2] = [0xAAAA_AAAA_AAAA_AAAA, 0xBBBB_BBBB_BBBB_BBBB];
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0x4000_0000,
        2 * 1024 * 1024,
    );
    engine
        .install_arm_virt_board(
            2,
            2,
            ArmVirtGicVersion::V2,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    engine.set_jit(true).unwrap();
    engine
        .with_system_memory_mut(|sys| {
            fs_load_words(sys, 0x1000, &FS_COUNTING_LOOP);
            fs_load_words(sys, 0x2000, &FS_COUNTING_LOOP);
        })
        .expect("system memory");
    {
        let board = fs_board(&mut engine);
        for (i, vcpu) in board.vcpus.iter_mut().enumerate() {
            vcpu.powered_on = true;
            vcpu.arch.current_el = 1;
            vcpu.arch.spsel = true;
            vcpu.arch.daif = 0xF;
            vcpu.arch.pc = 0x1000 * (i as u64 + 1);
            vcpu.arch.write_x(0, BASE[i]);
            vcpu.arch.write_x(1, MARK[i]);
        }
    }

    assert_eq!(engine.run_jit(40_000), crate::StopReason::Quantum);

    let board = fs_board(&mut engine);
    for i in 0..2 {
        let a = &board.vcpus[i].arch;
        let counted = a.read_x(0).wrapping_sub(BASE[i]);
        assert!(
            (1..0x1_0000_0000).contains(&counted),
            "vCPU {i} did not run its own loop: x0 = {:#x}",
            a.read_x(0)
        );
        assert_eq!(a.read_x(1), MARK[i], "vCPU {i} lost its own register");
        assert!(
            (0x1000 * (i as u64 + 1)..0x1000 * (i as u64 + 1) + 8).contains(&a.pc),
            "vCPU {i} left its own loop: pc = {:#x}",
            a.pc
        );
    }
}

/// With dynasm built, FS compiles with it: forms the stencil backend refuses
/// (register-offset loads, shifted-register arithmetic) run as compiled code
/// instead of one interpreter call per instruction. The old FS dispatcher
/// compiled with stencil only, because dynasm's FS memory path was not wired.
/// Issue #30.
#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
#[test]
fn jit_fs_compiles_with_dynasm_when_available() {
    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        0xF862_6824,                   // LDR X4, [X1, X2]
        0x8B03_0445,                   // ADD X5, X2, X3, LSL #1
        encode_b(-3),                  // B .-12
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        fs_test_map(m, 0x20000, 0x30000);
        m.ram.load_bytes(0x30008, &0x1234u64.to_le_bytes());
        a.write_x(1, 0x20000);
        a.write_x(2, 8);
        a.write_x(3, 4);
    };
    let mut run = run_fs_mmu_guest(true, &code, 100, setup);
    assert_eq!(run.x(4), 0x1234, "the register-offset load");
    assert_eq!(run.x(5), 16, "the shifted-register add");
    assert_eq!(
        run.engine.jit_perf_stats().fallback_count.get(),
        0,
        "an instruction the stencil backend refuses fell back to the interpreter"
    );
    assert_eq!(
        jit_cached_block_tier(&mut run.engine, 0x1000, Some(1)),
        Some(helm_jit::cache::JitTier::Dynasm)
    );
}

/// One instruction only the interpreter can run must cost one interpreter
/// step, not the 256-instruction batch of the SE fallback: in FS every
/// instruction run that way also skips the scheduler, interrupt and timer
/// checks. Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_unsupported_instruction_interprets_only_itself() {
    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_mrs(2, 1, 0, 0, 0, 0),  // MRS X2, MIDR_EL1  (interpreter only)
        encode_add_imm(1, 0, 1, 5, 5), // ADD X5, X5, #1
        encode_b(-3),                  // B .-12
    ];
    let engine = build_fs_mmu_engine(true, &code, |_, _| {});
    let mut engine = engine;
    // Leave the interpreter its default batch: the config must not matter.
    engine.set_jit_runtime_config(DEFAULT_RUNTIME_CONFIG);
    assert_eq!(engine.run_jit(3000), crate::StopReason::Quantum);
    let (x5, pc) = {
        let a = fs_a64(&mut engine);
        (a.read_x(5), a.pc)
    };
    // X5 counts the instructions after each MRS; a run can stop between the two.
    let mrs_executions = x5 + u64::from(pc == 0x1008);
    assert!(mrs_executions > 10, "the loop did not run: x5 = {x5}");
    let stats = engine.jit_perf_stats();
    assert_eq!(
        stats.fallback_insns.get(),
        mrs_executions,
        "only the MRS itself may be interpreted"
    );
}

/// An IRQ that goes up while compiled code loops was only looked at every
/// `IRQ_POLL_INTERVAL` blocks, and with 4096-instruction chained blocks that
/// is never in a bounded run. The vCPU is now picked, and its line sampled,
/// before every block. Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_pending_irq_is_delivered_between_blocks() {
    let setup = |m: &mut HelmAddressSpace, _: &mut Aarch64ArchState| {
        // IRQ from the current EL with SP_ELx: VBAR + 0x280.
        fs_load_words(m, 0x1280, &[encode_b(0)]);
    };
    let mut engine = build_fs_mmu_engine(true, &FS_COUNTING_LOOP, setup);
    {
        let a = fs_a64(&mut engine);
        a.vbar_el1 = 0x1000;
        a.daif = 0;
    }
    let line = Arc::new(AtomicBool::new(false));
    fs_board(&mut engine).irq_lines.push(Arc::clone(&line));

    assert_eq!(engine.run_jit(100), crate::StopReason::Quantum);
    assert!(engine.jit_perf_stats().blocks_executed.get() >= 1);
    assert_eq!(fs_a64(&mut engine).elr_el1, 0, "no interrupt yet");

    let x0_before = fs_a64(&mut engine).read_x(0);
    line.store(true, std::sync::atomic::Ordering::Relaxed);
    // One instruction of budget: the interrupt must be taken before any
    // further block runs, not after the next one.
    assert_eq!(engine.run_jit(1), crate::StopReason::Quantum);
    let a = fs_a64(&mut engine);
    assert_eq!(a.read_x(0), x0_before, "a block ran before the interrupt");
    assert!(
        (0x1000..0x1008).contains(&a.elr_el1),
        "the interrupt must return into the loop: ELR_EL1 = {:#x}",
        a.elr_el1
    );
    assert!(
        (0x1280..0x1284).contains(&a.pc),
        "the interrupt must reach the IRQ vector: pc = {:#x}",
        a.pc
    );
}

/// Compiled code never ran the event queue, so an event posted for tick N
/// stayed pending however long the guest ran; UART receive polling hangs off
/// that queue. Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_runs_timed_events() {
    let fired = Arc::new(AtomicBool::new(false));
    let mut engine = build_fs_mmu_engine(true, &FS_COUNTING_LOOP, |_, _| {});
    let seen = Arc::clone(&fired);
    let class = engine.register_event_handler_auto(move |_, _, _| {
        seen.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    engine.post_event_after(1000, class, 0, 0u8);

    assert_eq!(engine.run_jit(20_000), crate::StopReason::Quantum);
    assert!(
        engine.insns_retired > 1000,
        "the loop did not run long enough to prove anything"
    );
    assert!(
        fired.load(std::sync::atomic::Ordering::Relaxed),
        "the event due at tick 1000 never ran"
    );
}

/// A block that ends in a data abort retires the instructions before the
/// fault; their ticks (and so CNTVCT) were lost, because that exit skipped
/// the bookkeeping the other exits ran. Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_faulting_block_still_advances_the_counter() {
    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_ldr_x_uimm(0, 1, 2),    // LDR X2, [X1]   (unmapped)
        encode_b(0),
    ];
    let setup = |m: &mut HelmAddressSpace, a: &mut Aarch64ArchState| {
        a.write_x(1, 0x7000);
        // Synchronous exception from the current EL with SP_ELx: VBAR + 0x200.
        fs_load_words(m, 0x1200, &[encode_b(0)]);
    };
    let run = |jit: bool| {
        let mut engine = build_fs_mmu_engine(jit, &code, setup);
        fs_a64(&mut engine).vbar_el1 = 0x1000;
        // Exactly the two ADDs and the faulting load.
        let stop = if jit {
            engine.run_jit(3)
        } else {
            engine.run(3)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let tick = fs_board(&mut engine).vcpus[0].fs.tick;
        let a = fs_a64(&mut engine);
        (tick, a.cntvct_el0, a.elr_el1, a.far_el1, a.pc, a.read_x(0))
    };
    let interp = run(false);
    assert_eq!(interp.2, 0x1008, "interpreter: the load faulted");
    assert!(interp.0 >= 2, "interpreter: ticks advanced");
    assert_eq!(run(true), interp, "tick, CNTVCT, ELR, FAR, PC, X0");
}

/// The guest workload (sort, CRC, copy, list walk, ALU loop) ends in a spin,
/// so the compiled and the interpreted run must end in the same state.
/// Issue #30.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_matches_interpreter_on_the_guest_workload() {
    use crate::platform::arm_virt::ArmVirtGicVersion;
    const IMAGE: &[u8] = include_bytes!("../../../tests/guest/workload_fs.bin");
    const ENTRY: u64 = 0x4020_0000;
    const CHUNK: u64 = 99_991;
    let build = |jit: bool| {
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
                1,
                ArmVirtGicVersion::V2,
                Box::new(helm_devices::NullCharBackend),
            )
            .expect("install board");
        engine
            .with_system_memory_mut(|mem| mem.ram.load_bytes(ENTRY, IMAGE))
            .expect("system memory");
        engine
            .with_a64_state_mut(|cpu| {
                cpu.pc = ENTRY;
                cpu.current_el = 1;
                cpu.spsel = true;
                cpu.daif = 0xF;
                cpu.write_x(0, 1); // one round
            })
            .expect("cpu state");
        if jit {
            engine.set_jit(true).unwrap();
        }
        engine
    };
    let run = |jit: bool| {
        let mut engine = build(jit);
        // Run until the guest spins in `done`: the same PC after three chunks.
        let mut last = (u64::MAX, 0);
        loop {
            let stop = if jit {
                engine.run_jit(CHUNK)
            } else {
                engine.run(CHUNK)
            };
            assert_eq!(stop, crate::StopReason::Quantum);
            let pc = engine.with_a64_state_mut(|a| a.pc).expect("cpu state");
            last = if last.0 == pc {
                (pc, last.1 + 1)
            } else {
                (pc, 0)
            };
            if last.1 >= 3 {
                break;
            }
            assert!(
                engine.insns_retired < 20_000_000,
                "the guest never finished"
            );
        }
        let regs = engine
            .with_a64_state_mut(|a| {
                let mut v: Vec<u64> = (0..31).map(|i| a.read_x(i)).collect();
                v.push(a.current_sp());
                v.push(u64::from(a.nzcv));
                v.push(a.pc);
                v
            })
            .expect("cpu state");
        let ram = engine
            .with_system_memory_mut(|mem| {
                (0..0x4_0000u64 / 8)
                    .map(|i| {
                        mem.read(ENTRY + i * 8, 8, AccessType::Load)
                            .expect("read guest ram")
                    })
                    .collect::<Vec<u64>>()
            })
            .expect("system memory");
        (regs, ram)
    };
    let (interp_regs, interp_ram) = run(false);
    let (jit_regs, jit_ram) = run(true);
    assert_eq!(jit_regs, interp_regs, "x0..x30, SP, NZCV, PC");
    let first_difference = jit_ram.iter().zip(&interp_ram).position(|(j, i)| j != i);
    assert_eq!(
        first_difference, None,
        "guest RAM differs (index of the first differing 8 bytes)"
    );
}

/// With an architected PAC algorithm advertised, PACIASP must sign LR in
/// compiled code exactly as the interpreter does. The dynasm backend emitted
/// every PAC hint as a NOP, which was only right while helm ran pointer
/// authentication as identity. Issue #295.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_paciasp_signs_lr_like_the_interpreter_when_qarma5_is_advertised() {
    const LR: u64 = 0x1234_5670;
    let code = [
        0xD503_233F,                   // PACIASP
        encode_add_imm(1, 0, 1, 5, 5), // ADD X5, X5, #1
        encode_b(0),                   // B .
    ];
    let run = |jit: bool, isar1: u64| {
        let mut engine = build_fs_mmu_engine(jit, &code, |_, _| {});
        {
            let a = fs_a64(&mut engine);
            a.id_aa64isar1_el1 = isar1;
            a.apia_key = [0xec28_02d4_e0a4_88e9, 0x84be_85ce_9804_e94b];
            a.sctlr_el1 |= 1 << 31; // EnIA
            a.x[30] = LR;
        }
        let stop = if jit {
            engine.run_jit(64)
        } else {
            engine.run(64)
        };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = fs_a64(&mut engine);
        (a.x[30], a.read_x(5))
    };
    const QARMA5_FPACCOMBINE: u64 = (5 << 4) | (1 << 24);
    let interp = run(false, QARMA5_FPACCOMBINE);
    assert_ne!(interp.0, LR, "the interpreter must sign LR");
    assert_eq!(interp.1, 1);
    assert_eq!(run(true, QARMA5_FPACCOMBINE), interp);
    // The neighbouring case: the IMPLEMENTATION DEFINED advertisement keeps
    // PACIASP an identity, compiled or not.
    const IMPDEF: u64 = (1 << 8) | (1 << 28);
    assert_eq!(run(true, IMPDEF), (LR, 1));
    assert_eq!(run(false, IMPDEF), (LR, 1));
}

/// Switching the CPU model to one that advertises pointer authentication must
/// not leave a block compiled under the old model running: PACIASP was built
/// as a NOP while the vCPU advertised no PAuth, and the compiled block kept
/// running that NOP after `set_cpu_model_with` made PACIASP sign LR, so the
/// JIT diverged from the interpreter. Issue #296.
#[cfg(feature = "jit")]
#[test]
fn jit_fs_cpu_model_change_to_pauth_recompiles_a_paciasp_compiled_as_a_nop() {
    const LR: u64 = 0x1234_5670;
    let code = [
        0xD503_233F,                   // PACIASP
        encode_add_imm(1, 0, 1, 5, 5), // ADD X5, X5, #1
        encode_b(0),                   // B .
    ];
    let prepare = |sim: &mut HelmSim| {
        let HelmSim::VirtualTiming(e) = sim else {
            unreachable!()
        };
        let a = fs_a64(e);
        a.apia_key = [0xec28_02d4_e0a4_88e9, 0x84be_85ce_9804_e94b];
        a.sctlr_el1 |= 1 << 31; // EnIA
        a.x[30] = LR;
        a.x[5] = 0;
        a.pc = 0x1000;
    };
    let run = |sim: &mut HelmSim, jit: bool| {
        let HelmSim::VirtualTiming(e) = sim else {
            unreachable!()
        };
        let stop = if jit { e.run_jit(64) } else { e.run(64) };
        assert_eq!(stop, crate::StopReason::Quantum);
        let a = fs_a64(e);
        (a.x[30], a.read_x(5))
    };
    // What the interpreter makes of PACIASP under Armv8.3.
    let mut interp = HelmSim::VirtualTiming(build_fs_mmu_engine(false, &code, |_, _| {}));
    interp
        .set_cpu_model_with("generic", Some("v8.3"), None)
        .unwrap();
    prepare(&mut interp);
    let expected = run(&mut interp, false);
    assert_ne!(expected.0, LR, "the interpreter must sign LR");

    let mut jit = HelmSim::VirtualTiming(build_fs_mmu_engine(true, &code, |_, _| {}));
    jit.set_cpu_model_with("cortex-a55", Some("v8.2"), None)
        .unwrap();
    prepare(&mut jit);
    // The neighbouring case: with no model change the compiled NOP stays one.
    assert_eq!(run(&mut jit, true), (LR, 1));
    prepare(&mut jit);
    assert_eq!(run(&mut jit, true), (LR, 1), "no model change: still a NOP");

    jit.set_cpu_model_with("generic", Some("v8.3"), None)
        .unwrap();
    prepare(&mut jit);
    assert_eq!(
        run(&mut jit, true),
        expected,
        "must sign LR like the interpreter"
    );
}
