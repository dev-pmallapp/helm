use super::helpers::*;
use super::*;

/// One powered-on EL1 vCPU, idle in WFI, with no physical IRQ line asserted.
fn wfi_idle_board(arch: Aarch64ArchState) -> HelmBoard {
    let mut fs = FsState::new();
    fs.wfi_idle = true;
    HelmBoard {
        sys_mem: Box::new(HelmAddressSpace::new(FlatMem::new(0, 0x1000))),
        vcpus: vec![HelmVcpu {
            arch,
            fs,
            powered_on: true,
        }],
        next_vcpu: 0,
        devs: ArmVirtDevices {
            gicd_idx: 0,
            gicc_idx: 0,
            uart_idx: 0,
            fw_cfg_idx: 0,
            rtc_idx: None,
            secure_uart_idx: None,
            smmu_idx: None,
        },
        quirks: QuirkSet::default(),
        irq_lines: vec![Arc::new(AtomicBool::new(false))],
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    }
}

/// #69: only a physical IRQ woke a vCPU idle in WFI, so a guest that its
/// hypervisor signalled with a virtual IRQ stayed asleep. A pending interrupt
/// ends WFI even when PSTATE.I masks it.
#[test]
fn idle_vcpu_with_a_masked_pending_virtual_irq_is_scheduled() {
    let mut arch = Aarch64ArchState::new();
    arch.current_el = 1;
    arch.daif = 0x2; // PSTATE.I: masked
    arch.hcr_el2 = 1 << 4; // IMO
    arch.ich_hcr_el2 = 1; // EN
    arch.ich_vmcr_el2 = (1 << 1) | (0xF0 << 24); // VENG1, VPMR
    arch.ich_lr_el2[0] = (1 << 62) | (1 << 60) | (0xA0 << 48) | 27;
    let mut machine = wfi_idle_board(arch);

    assert_eq!(
        HelmEngine::<VirtualTiming>::pick_next_fs_vcpu(&mut machine),
        Some(0)
    );
    assert!(!machine.vcpus[0].fs.wfi_idle);
}

/// Neighbouring case: with nothing pending the idle vCPU stays asleep.
#[test]
fn idle_vcpu_with_nothing_pending_is_not_scheduled() {
    let mut arch = Aarch64ArchState::new();
    arch.current_el = 1;
    arch.hcr_el2 = 1 << 4; // IMO
    let mut machine = wfi_idle_board(arch);

    assert_eq!(
        HelmEngine::<VirtualTiming>::pick_next_fs_vcpu(&mut machine),
        None
    );
    assert!(machine.vcpus[0].fs.wfi_idle);
}

/// One EL2 vCPU on a GICv3 board with every PPI enabled. Its virtual timer
/// (PPI 27) and hypervisor timer (PPI 26) have expired and are pending, and the
/// periodic timer check is not due. `x1` is 0 and `x2` enables a timer.
fn expired_timers_engine(insn: u32) -> HelmEngine<VirtualTiming> {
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
            1,
            crate::platform::arm_virt::ArmVirtGicVersion::V3,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    engine
        .with_system_memory_mut(|sys| fs_load_words(sys, 0x1000, &[insn, 0xD503_201F]))
        .expect("system memory");
    engine.timer_countdown = crate::TIMER_CHECK_MAX;
    let board = fs_board(&mut engine);
    board.clock = 1_000;
    let vcpu = &mut board.vcpus[0];
    vcpu.powered_on = true;
    vcpu.fs.tick = 1_000;
    vcpu.arch.cntvct_el0 = 1_000;
    vcpu.arch.current_el = 2;
    vcpu.arch.spsel = true;
    vcpu.arch.daif = 0xF;
    vcpu.arch.pc = 0x1000;
    vcpu.arch.write_x(1, 0);
    vcpu.arch.write_x(2, 1);
    vcpu.arch.cntv_ctl_el0 = 1;
    vcpu.arch.cntv_cval_el0 = 500;
    vcpu.arch.cnthp_ctl_el2 = 1;
    vcpu.arch.cnthp_cval_el2 = 500;
    let Some(HelmGic::V3(gic)) = &board.gic else {
        panic!("the board must have a GICv3");
    };
    gic.lock().unwrap().redists[0].sgi_ppi_enabled = !0;
    crate::platform::arm_virt::inject_timers_gicv3(&mut vcpu.arch, &mut vcpu.fs, gic, 0);
    assert_eq!(pending_timer_ppis(&mut engine), (1 << 27) | (1 << 26));
    engine
}

/// The pending hypervisor (26), virtual (27) and physical (30) timer PPIs of vCPU 0.
fn pending_timer_ppis(engine: &mut HelmEngine<VirtualTiming>) -> u32 {
    let Some(HelmGic::V3(gic)) = &fs_board(engine).gic else {
        panic!("the board must have a GICv3");
    };
    let pending = gic.lock().unwrap().redists[0].sgi_ppi_pending;
    pending & ((1 << 26) | (1 << 27) | (1 << 30))
}

/// #79: the engine updated the timer PPIs only in its periodic check, so the
/// interrupt of a timer that software had just disabled stayed pending for up
/// to 4,096 instructions. Fiasco took it with no guest running, returned without
/// an EOI and never got another scheduler tick. The hypervisor timer has
/// expired too and was not written: its interrupt must stay.
#[test]
fn disabling_an_expired_timer_drops_its_interrupt_before_the_next_instruction() {
    for (name, insn) in [
        ("MSR CNTV_CTL_EL0, X1", 0xD51B_E321),
        // A compare value in the future clears the condition as well.
        ("MSR CNTV_TVAL_EL0, X3", 0xD51B_E303),
        ("MSR CNTV_CVAL_EL0, X3", 0xD51B_E343),
    ] {
        let mut engine = expired_timers_engine(insn);
        fs_board(&mut engine).vcpus[0].arch.write_x(3, 1 << 20);
        assert_eq!(engine.run(1), crate::StopReason::Quantum);
        assert_eq!(pending_timer_ppis(&mut engine), 1 << 26, "{name}");

        #[cfg(feature = "jit")]
        {
            let mut engine = expired_timers_engine(insn);
            fs_board(&mut engine).vcpus[0].arch.write_x(3, 1 << 20);
            engine.set_jit(true).unwrap();
            assert_eq!(engine.run_jit(1), crate::StopReason::Quantum);
            assert_eq!(pending_timer_ppis(&mut engine), 1 << 26, "{name}, JIT");
        }
    }
}

/// Neighbouring case for #79: enabling a timer whose deadline has passed raises
/// its interrupt at once, and leaves the other pending ones alone.
#[test]
fn enabling_an_expired_timer_raises_its_interrupt_before_the_next_instruction() {
    let mut engine = expired_timers_engine(0xD51B_E222); // MSR CNTP_CTL_EL0, X2
    assert_eq!(engine.run(1), crate::StopReason::Quantum);
    assert_eq!(
        pending_timer_ppis(&mut engine),
        (1 << 30) | (1 << 27) | (1 << 26)
    );
}

/// Two EL1 vCPUs on a GICv2 board, both idle in WFI with no interrupt pending.
/// The GIC's active CPU is `last`, the vCPU that ran last.
fn idle_gicv2_pair(last: usize) -> HelmEngine<VirtualTiming> {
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
            crate::platform::arm_virt::ArmVirtGicVersion::V2,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    engine
        .with_system_memory_mut(|sys| fs_load_words(sys, 0x1000, &[0xD503_201F, 0xD503_201F]))
        .expect("system memory");
    engine.timer_countdown = crate::TIMER_CHECK_MAX;
    let board = fs_board(&mut engine);
    board.clock = 1_000;
    for vcpu in &mut board.vcpus {
        vcpu.powered_on = true;
        vcpu.fs.wfi_idle = true;
        vcpu.fs.tick = 1_000;
        vcpu.arch.cntvct_el0 = 1_000;
        vcpu.arch.current_el = 1;
        vcpu.arch.pc = 0x1000;
    }
    let Some(HelmGic::V2(gic)) = &board.gic else {
        panic!("the board must have a GICv2");
    };
    gic.lock().unwrap().set_active_cpu(last);
    engine
}

/// The virtual timer PPI (27) pending on `cpu`, and nothing else of the timers.
fn gicv2_pending_timer_ppis(engine: &mut HelmEngine<VirtualTiming>, cpu: usize) -> u32 {
    let Some(HelmGic::V2(gic)) = &fs_board(engine).gic else {
        panic!("the board must have a GICv2");
    };
    let pending = gic.lock().unwrap().private_pending_for_cpu(cpu);
    pending & ((1 << 26) | (1 << 27) | (1 << 30))
}

/// #83: with every vCPU idle the engine injected each vCPU's timers through
/// the GICD pending registers, which are banked by the GIC's active CPU. That
/// was whichever vCPU ran last, so the expired timer's PPI went to (or was
/// cleared on) the wrong CPU and the vCPU that owned it stayed asleep. The
/// mirrored case checks that the fix does not favour one CPU.
#[test]
fn idle_gicv2_vcpu_timer_interrupt_goes_to_its_own_cpu() {
    for (armed, last) in [(1, 0), (0, 1)] {
        let other = 1 - armed;
        let mut engine = idle_gicv2_pair(last);
        {
            let vcpu = &mut fs_board(&mut engine).vcpus[armed];
            vcpu.arch.cntv_ctl_el0 = 1;
            vcpu.arch.cntv_cval_el0 = 500;
        }
        assert_eq!(engine.run(1), crate::StopReason::Quantum);
        assert_eq!(
            gicv2_pending_timer_ppis(&mut engine, armed),
            1 << 27,
            "armed {armed}, last {last}"
        );
        assert_eq!(
            gicv2_pending_timer_ppis(&mut engine, other),
            0,
            "armed {armed}, last {last}"
        );
    }
}

/// Neighbouring case for #83: the GIC's active CPU is the one that ran last
/// and must be the same after the engine has injected for another vCPU.
#[test]
fn injecting_for_an_idle_vcpu_leaves_the_gicv2_active_cpu_alone() {
    let mut engine = idle_gicv2_pair(0);
    {
        let vcpu = &mut fs_board(&mut engine).vcpus[1];
        vcpu.arch.cntv_ctl_el0 = 1;
        vcpu.arch.cntv_cval_el0 = 500;
    }
    let machine = fs_board(&mut engine);
    for i in 0..2 {
        let vcpu = &mut machine.vcpus[i];
        crate::platform::arm_virt::inject_timers_for_vcpu(
            &mut vcpu.arch,
            &mut vcpu.fs,
            machine.gic.as_ref(),
            &mut machine.sys_mem,
            i,
        );
    }
    let Some(HelmGic::V2(gic)) = &machine.gic else {
        panic!("the board must have a GICv2");
    };
    assert_eq!(gic.lock().unwrap().active_cpu_idx, 0);
}

// -- One system counter for the board (#84) ------------------------------------

fn vcpu_counter(engine: &mut HelmEngine<VirtualTiming>, i: usize) -> u64 {
    let vcpu = &fs_board(engine).vcpus[i];
    assert_eq!(
        vcpu.fs.tick, vcpu.arch.cntvct_el0,
        "vCPU {i}: tick and CNTVCT"
    );
    vcpu.arch.cntvct_el0
}

fn arm_virtual_timer(engine: &mut HelmEngine<VirtualTiming>, i: usize, deadline: u64) {
    let arch = &mut fs_board(engine).vcpus[i].arch;
    arch.cntv_ctl_el0 = 1;
    arch.cntv_cval_el0 = deadline;
}

/// One vCPU: K instructions advance the counter by exactly K. The single-CPU
/// timing must not change with the shared counter.
#[test]
fn single_vcpu_counter_advances_one_per_instruction() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE]]);
        smp_run(&mut engine, jit, 1_000);
        let counter = vcpu_counter(&mut engine, 0);
        if jit {
            assert!((998..=1_002).contains(&counter), "JIT: {counter}");
        } else {
            assert_eq!(counter, 1_000);
        }
    }
}

/// #84: every vCPU kept its own counter, so a vCPU that started late read
/// less than the others for ever, and an idle one read more. After 1,000
/// instructions on vCPU 0 alone and 2,000 more on both, both read 2,000: the
/// first 1,000, then two CPUs in parallel for 1,000 ticks.
#[test]
fn a_vcpu_that_starts_late_reads_the_same_counter() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[ADD_X0_X0_1, B_BACK_ONE]]);
        fs_board(&mut engine).vcpus[1].powered_on = false;
        smp_run(&mut engine, jit, 1_000);
        fs_board(&mut engine).vcpus[1].powered_on = true;
        smp_run(&mut engine, jit, 2_000);
        for i in 0..2 {
            let counter = vcpu_counter(&mut engine, i);
            assert!(
                (1_990..=2_010).contains(&counter),
                "vCPU {i}, jit {jit}: {counter}"
            );
        }
    }
}

/// Neighbouring case for #84: two busy vCPUs are two CPUs in parallel, so
/// 2K instructions in all is K ticks. Not 0, and not 2K.
#[test]
fn two_busy_vcpus_advance_the_counter_by_half_the_instructions() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[ADD_X0_X0_1, B_BACK_ONE]]);
        smp_run(&mut engine, jit, 2_000);
        for i in 0..2 {
            let counter = vcpu_counter(&mut engine, i);
            assert!(
                (990..=1_010).contains(&counter),
                "vCPU {i}, jit {jit}: {counter}"
            );
        }
    }
}

/// #84: `WFI` jumped the vCPU's own counter to its next deadline at once,
/// also while another vCPU could still run. Here the deadline is a million
/// ticks away and nobody may reach it by waiting.
#[test]
fn wfi_does_not_move_time_while_another_vcpu_runs() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[WFI, B_BACK_ONE]]);
        arm_virtual_timer(&mut engine, 1, 1_000_000);
        smp_run(&mut engine, jit, 100);
        assert!(fs_board(&mut engine).vcpus[1].fs.wfi_idle, "vCPU 1 sleeps");
        for i in 0..2 {
            let counter = vcpu_counter(&mut engine, i);
            assert!(counter <= 100, "vCPU {i}, jit {jit}: {counter}");
        }
        let counter = vcpu_counter(&mut engine, 0);
        assert!(counter >= 90, "the running vCPU's time grows: {counter}");
    }
}

/// #84: only the vCPU that ran checked its timers, so an idle vCPU's timer
/// never fired while another ran. It must fire once the shared counter
/// reaches the deadline, and not before.
#[test]
fn an_idle_vcpus_timer_fires_when_the_counter_reaches_its_deadline() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[ADD_X0_X0_1, B_BACK_ONE]]);
        fs_board(&mut engine).vcpus[1].fs.wfi_idle = true;
        arm_virtual_timer(&mut engine, 1, 5_000);
        smp_run(&mut engine, jit, 4_000);
        assert_eq!(vcpu_timer_ppis(&mut engine, 1), 0, "early, jit {jit}");
        assert!(fs_board(&mut engine).vcpus[1].fs.wfi_idle);
        smp_run(&mut engine, jit, 1_200);
        assert_eq!(vcpu_timer_ppis(&mut engine, 1), 1 << 27, "jit {jit}");
    }
}

/// #84: with every vCPU idle each one jumped to its own deadline. Time must
/// go to the earliest deadline of all of them, and that vCPU wakes.
#[test]
fn all_idle_time_jumps_to_the_earliest_deadline_of_any_vcpu() {
    let mut engine = smp_engine(&[&[WFI, B_BACK_ONE], &[WFI, B_BACK_ONE]]);
    for (i, deadline) in [(0, 5_000), (1, 2_000)] {
        fs_board(&mut engine).vcpus[i].fs.wfi_idle = true;
        arm_virtual_timer(&mut engine, i, deadline);
    }
    engine.run(1);
    assert_eq!(vcpu_counter(&mut engine, 0), 2_000);
    assert_eq!(vcpu_counter(&mut engine, 1), 2_000);
    assert_eq!(vcpu_timer_ppis(&mut engine, 1), 1 << 27);
    assert_eq!(vcpu_timer_ppis(&mut engine, 0), 0);
}

/// Two vCPUs idle in WFI at counter 3,000. vCPU 1's timer expired at 2,000,
/// after the last periodic check, so its interrupt is not raised yet. vCPU 0's
/// is due at 50,000. `deliverable`: whether vCPU 1's interrupt can reach it.
fn idle_pair_with_an_overdue_timer(deliverable: bool) -> HelmEngine<VirtualTiming> {
    let mut engine = smp_engine(&[&[WFI, B_BACK_ONE], &[WFI, B_BACK_ONE]]);
    for (i, deadline) in [(0, 50_000), (1, 2_000)] {
        fs_board(&mut engine).vcpus[i].fs.wfi_idle = true;
        arm_virtual_timer(&mut engine, i, deadline);
    }
    let board = fs_board(&mut engine);
    board.clock = 3_000;
    let Some(HelmGic::V3(gic)) = &board.gic else {
        panic!("the board must have a GICv3");
    };
    let mut gic = gic.lock().unwrap();
    gic.dist.ctlr |= 0x3;
    let redist = &mut gic.redists[1];
    redist.waker = 0;
    redist.sgi_ppi_group = !0;
    redist.sgi_ppi_enabled = if deliverable { 1 << 27 } else { 0 };
    redist.cpu_if.icc_igrpen1 = 1;
    redist.cpu_if.icc_pmr = 0xFF;
    drop(gic);
    engine
}

/// #84: the timers are checked only every few thousand instructions, so one may
/// have expired unnoticed when the last vCPU goes idle. Time must not jump to a
/// later deadline first: the overdue interrupt would arrive that much late.
#[test]
fn all_idle_time_does_not_jump_past_an_overdue_timer() {
    let mut engine = idle_pair_with_an_overdue_timer(true);
    engine.run(1);
    assert_eq!(vcpu_counter(&mut engine, 1), 3_000);
    assert_eq!(vcpu_timer_ppis(&mut engine, 1), 1 << 27);
}

/// Neighbouring case: an overdue timer whose interrupt is disabled in the GIC
/// wakes nobody, so it must not stop time from reaching the next deadline.
#[test]
fn all_idle_time_jumps_when_the_overdue_timer_cannot_be_delivered() {
    let mut engine = idle_pair_with_an_overdue_timer(false);
    engine.run(1);
    assert_eq!(vcpu_counter(&mut engine, 0), 50_000);
}

/// #84: scaled time is off while any vCPU has a live timer, and then each
/// instruction is one tick. A compiled block retires several at once; counting
/// it as a single tick made the other vCPU's timer fire late by the block size.
#[test]
fn scaled_time_counts_every_instruction_while_another_vcpu_has_a_live_timer() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[WFI, B_BACK_ONE]]);
        for vcpu in &mut fs_board(&mut engine).vcpus {
            vcpu.fs.tick_scale = 100;
        }
        fs_board(&mut engine).vcpus[1].fs.wfi_idle = true;
        arm_virtual_timer(&mut engine, 1, 1_000_000);
        smp_run(&mut engine, jit, 1_000);
        let counter = vcpu_counter(&mut engine, 0);
        assert!((990..=1_010).contains(&counter), "jit {jit}: {counter}");
    }
}

/// Neighbouring case: with no live timer anywhere, scaled time still applies.
#[test]
fn scaled_time_applies_while_no_vcpu_has_a_live_timer() {
    for jit in smp_modes() {
        let mut engine = smp_engine(&[&[ADD_X0_X0_1, B_BACK_ONE], &[WFI, B_BACK_ONE]]);
        for vcpu in &mut fs_board(&mut engine).vcpus {
            vcpu.fs.tick_scale = 100;
        }
        fs_board(&mut engine).vcpus[1].fs.wfi_idle = true;
        smp_run(&mut engine, jit, 1_000);
        let counter = vcpu_counter(&mut engine, 0);
        assert!(
            (99_000..=101_000).contains(&counter),
            "jit {jit}: {counter}"
        );
    }
}

const PPI_MAINTENANCE: u32 = 1 << 25;

/// One vCPU on a GICv3 board about to run `insn` at `el`, with the virtual CPU
/// interface on and list register 0 holding `lr0`. The next periodic timer
/// check is thousands of instructions away.
fn vgic_engine(insn: u32, el: u8, lr0: u64) -> HelmEngine<VirtualTiming> {
    let mut engine = smp_engine(&[&[insn, B_BACK_ONE]]);
    engine.timer_countdown = crate::TIMER_CHECK_MAX;
    let arch = &mut fs_board(&mut engine).vcpus[0].arch;
    arch.current_el = el;
    arch.hcr_el2 = (1 << 31) | (1 << 4); // RW, IMO
    arch.ich_hcr_el2 = 1; // En
    arch.ich_vmcr_el2 = 0xF040_0002;
    arch.ich_lr_el2[0] = lr0;
    arch.ich_ap1r_el2[0] = 1 << 24;
    arch.write_x(0, 27);
    engine
}

fn maintenance_ppi(engine: &mut HelmEngine<VirtualTiming>) -> u32 {
    let Some(HelmGic::V3(gic)) = &fs_board(engine).gic else {
        panic!("the board must have a GICv3");
    };
    let pending = gic.lock().unwrap().redists[0].sgi_ppi_pending;
    pending & PPI_MAINTENANCE
}

/// `MSR ICC_EOIR1_EL1, X0`.
const MSR_EOIR1_X0: u32 = 0xD518_CC20;
/// `MSR ICH_HCR_EL2, X1`.
const MSR_ICH_HCR_X1: u32 = 0xD51C_CB01;
/// Active, Group 1, priority 0xC0, INTID 27.
const LR_ACTIVE_27: u64 = (0b10 << 62) | (1 << 60) | (0xC0 << 48) | 27;
/// The list register asks for a maintenance interrupt when its EOI comes.
const LR_EOI: u64 = 1 << 41;

/// #87: the maintenance interrupt was raised only by the periodic timer check,
/// up to thousands of instructions after the guest's EOI. A guest that left
/// before it came let the hypervisor reuse a list register it had not finished
/// with, and vm-multi's guests lost their cross-CPU interrupts.
#[test]
fn guest_eoi_raises_the_maintenance_interrupt_at_once() {
    for jit in smp_modes() {
        let mut engine = vgic_engine(MSR_EOIR1_X0, 1, LR_ACTIVE_27 | LR_EOI);
        smp_run(&mut engine, jit, 1);
        assert_eq!(maintenance_ppi(&mut engine), PPI_MAINTENANCE, "jit {jit}");
    }
}

/// Neighbouring case: a list register that asks for no maintenance interrupt.
#[test]
fn guest_eoi_without_a_maintenance_request_raises_nothing() {
    for jit in smp_modes() {
        let mut engine = vgic_engine(MSR_EOIR1_X0, 1, LR_ACTIVE_27);
        smp_run(&mut engine, jit, 1);
        assert_eq!(maintenance_ppi(&mut engine), 0, "jit {jit}");
    }
}

/// #87, the other direction: a hypervisor that turns the virtual CPU interface
/// off removes the condition, so the interrupt must not be taken afterwards.
#[test]
fn disabling_the_virtual_interface_drops_the_maintenance_interrupt_at_once() {
    for jit in smp_modes() {
        let mut engine = vgic_engine(MSR_ICH_HCR_X1, 2, LR_EOI | 27);
        let Some(HelmGic::V3(gic)) = &fs_board(&mut engine).gic else {
            panic!("the board must have a GICv3");
        };
        gic.lock().unwrap().redists[0].sgi_ppi_pending = PPI_MAINTENANCE;
        smp_run(&mut engine, jit, 1);
        assert_eq!(maintenance_ppi(&mut engine), 0, "jit {jit}");
    }
}
