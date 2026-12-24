use super::*;

struct TestPciEndpoint {
    config: PciConfigSpace,
    vendor: u16,
    device: u16,
    class: u32,
}

impl TestPciEndpoint {
    fn new(vendor_id: u16, device_id: u16, class_code: u32) -> Self {
        Self {
            config: PciConfigSpace::new(vendor_id, device_id, class_code, 0x00),
            vendor: vendor_id,
            device: device_id,
            class: class_code,
        }
    }

    fn with_bar0(mut self, base: u32, size: u32) -> Self {
        self.config.set_bar_size(0, size);
        self.config.write(0x10, 4, base);
        self
    }
}

impl PciEndpoint for TestPciEndpoint {
    fn config_read(&self, offset: u16, size: usize) -> u32 {
        let off = offset as usize;
        match size {
            1 => self.config.data_ref().get(off).copied().unwrap_or(0) as u32,
            2 => self
                .config
                .data_ref()
                .get(off..off + 2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as u32)
                .unwrap_or(0),
            4 => self
                .config
                .data_ref()
                .get(off..off + 4)
                .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                .unwrap_or(0),
            _ => 0,
        }
    }

    fn config_write(&mut self, offset: u16, size: usize, val: u32) {
        self.config.write(offset, size, val);
    }

    fn vendor_id(&self) -> u16 {
        self.vendor
    }

    fn device_id(&self) -> u16 {
        self.device
    }

    fn class_code(&self) -> u32 {
        self.class
    }

    fn bar_base(&self, bar_index: u8) -> Option<u64> {
        self.config.bar_address(bar_index as usize)
    }

    fn bar_size(&self, bar_index: u8) -> Option<u64> {
        self.config.bar_size(bar_index as usize)
    }
}

struct MockBarDevice {
    last_write_offset: u64,
    last_write_val: u64,
}

impl MockBarDevice {
    fn new() -> Self {
        Self {
            last_write_offset: u64::MAX,
            last_write_val: 0,
        }
    }
}

impl helm_devices::Device for MockBarDevice {
    fn read(&mut self, _offset: u64, _size: usize) -> u64 {
        0
    }

    fn write(&mut self, offset: u64, _size: usize, val: u64) {
        self.last_write_offset = offset;
        self.last_write_val = val;
    }

    fn region_size(&self) -> u64 {
        0x1000
    }
}

#[test]
fn classify_implemented_simd_ops_as_non_stub() {
    for opcode in [
        Opcode::SimdAdd,
        Opcode::SimdSub,
        Opcode::SimdMul,
        Opcode::SimdAnd,
        Opcode::SimdOrr,
        Opcode::SimdEor,
        Opcode::SimdBic,
        Opcode::SimdNot,
        Opcode::SimdNeg,
        Opcode::SimdAbs,
        Opcode::SimdCmeq,
        Opcode::SimdCmgt,
        Opcode::SimdCmge,
        Opcode::SimdCmhi,
        Opcode::SimdCmhs,
        Opcode::SimdUmaxv,
        Opcode::SimdUminv,
    ] {
        let (_, _, is_stub) = classify_aarch64_opcode(opcode);
        assert!(!is_stub, "{opcode:?} should not be classified as a stub");
    }
}

#[test]
fn unimplemented_instruction_tracking_deduplicates_by_site() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        1 << 20,
    );

    assert!(engine.note_unimplemented_instruction(0x1000, 0xDEADBEEF, "SimdOther"));
    assert!(!engine.note_unimplemented_instruction(0x1000, 0xDEADBEEF, "SimdOther"));
    assert!(engine.note_unimplemented_instruction(0x1004, 0xDEADBEEF, "SimdOther"));
    assert_eq!(engine.unimplemented_instruction_count(), 2);
    assert!(engine.has_unimplemented_instructions());
}

#[test]
fn riscv_constructor_syncs_session_mode() {
    let engine = HelmEngine::new(
        Isa::RiscV,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        0x1000,
    );
    assert_eq!(engine.active_mode(), ExecMode::Syscall);
}

#[test]
fn simulator_build_request_constructs_expected_engine() {
    let sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 2.0 },
        0x4000,
        0x8000,
    ));

    match sim {
        HelmSim::VirtualTiming(engine) => {
            assert_eq!(engine.isa, Isa::RiscV);
            assert_eq!(engine.mode, ExecMode::Functional);
        }
        _ => panic!("unexpected simulator variant"),
    }

    let system_request = SimulatorBuildRequest::new(
        Isa::AArch64,
        ExecMode::System,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        BuiltInPlatform::ArmVirt.default_ram_base(),
        0x20_0000,
    )
    .with_platform(BuiltInPlatform::ArmVirt)
    .with_arm_virt_defaults(2, crate::platform::arm_virt::ArmVirtGicVersion::V2);
    assert_eq!(system_request.platform, Some(BuiltInPlatform::ArmVirt));

    let sim = build_simulator_from_request(system_request);
    match sim {
        HelmSim::VirtualTiming(engine) => {
            assert_eq!(engine.isa, Isa::AArch64);
            assert_eq!(engine.active_mode(), ExecMode::System);
            let machine = engine
                .session
                .aarch64()
                .and_then(Aarch64Core::machine)
                .expect("arm-virt system board should be realized");
            assert_eq!(machine.vcpus.len(), 2);
            assert!(matches!(machine.gic, Some(crate::session::HelmGic::V2(_))));
            assert!(machine.sys_mem.address_map.lookup(0x3000_0000).is_some());
        }
        _ => panic!("unexpected simulator variant"),
    }
}

#[test]
fn system_mode_fault_callbacks_do_not_require_riscv_runtime() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    let seen = Arc::new(Mutex::new(None));
    let seen_fault = Arc::clone(&seen);
    engine.plugins.on_fault(Box::new(move |info| {
        *seen_fault.lock().unwrap() = Some(info.context.clone());
    }));

    let stop = engine.handle_exception(HartException::Breakpoint { pc: 0x1000 });

    assert!(matches!(
        stop,
        crate::StopReason::Exception(HartException::Breakpoint { pc: 0x1000 })
    ));
    assert!(matches!(
        seen.lock().unwrap().clone(),
        Some(helm_plugin::runtime::ArchContext::None)
    ));
}

#[test]
fn drain_pci_bus_remaps_projects_ecam_bar_write_onto_live_machine_memory() {
    const ECAM_BASE: u64 = 0x3000_0000;
    const BAR0_BASE: u64 = 0x0A00_0000;
    const NEW_BAR0_BASE: u64 = 0x0B00_0000;

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0));

    let mut pci_bus = PciBus::new("pci0");
    let endpoint =
        TestPciEndpoint::new(0x1AF4, 0x1001, 0x010000).with_bar0(BAR0_BASE as u32, 0x1000);
    pci_bus
        .attach_endpoint(Bdf::new(0, 1, 0), Box::new(endpoint))
        .unwrap();
    let pci_idx = sys_mem.add_device(ECAM_BASE, Box::new(pci_bus));

    let bar_dev_idx = sys_mem.add_device(BAR0_BASE, Box::new(MockBarDevice::new()));
    assert!(sys_mem.register_pci_bar_region(0, 1, 0, 0, bar_dev_idx, BAR0_BASE, 0x1000, 0));

    let ecam_bar0 = ECAM_BASE + (1u64 << 15) + 0x10;
    sys_mem
        .write(ecam_bar0, 4, NEW_BAR0_BASE, AccessType::Store)
        .unwrap();

    let result = drain_pci_bus_remaps(&mut sys_mem, pci_idx);
    assert_eq!(result.drained, 1);
    assert_eq!(result.applied, 1);

    assert!(sys_mem.address_map.lookup(BAR0_BASE).is_none());
    assert!(sys_mem.address_map.lookup(NEW_BAR0_BASE).is_some());

    sys_mem
        .write(NEW_BAR0_BASE + 0x18, 4, 0xCD, AccessType::Store)
        .unwrap();
    let bar_dev = sys_mem.device_as_mut::<MockBarDevice>(bar_dev_idx).unwrap();
    assert_eq!(bar_dev.last_write_offset, 0x18);
    assert_eq!(bar_dev.last_write_val, 0xCD);
}

#[test]
fn psci_cpu_on_powers_secondary_vcpu() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.mpidr_el1 = 0x8000_0000;
    cpu0.sp_el1 = 0x8000_0000;
    cpu0.current_el = 1;
    cpu0.spsel = true;
    cpu0.psci_via_engine = true;

    let mut cpu1 = Aarch64ArchState::new();
    cpu1.mpidr_el1 = 0x8000_0001;
    cpu1.current_el = 1;
    cpu1.psci_via_engine = true;

    let mut machine = HelmBoard {
        sys_mem: Box::new(HelmAddressSpace::new(FlatMem::new(0, 0))),
        vcpus: vec![
            HelmVcpu {
                arch: cpu0,
                fs: FsState::new(),
                powered_on: true,
            },
            HelmVcpu {
                arch: cpu1,
                fs: FsState::new(),
                powered_on: false,
            },
        ],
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
        irq_lines: Vec::new(),
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    HelmEngine::<VirtualTiming>::handle_fs_psci_call(
        &mut machine,
        0,
        "smc",
        0x8400_0003,
        0x8000_0001,
        0x1234_0000,
        0x55AA,
    )
    .unwrap();

    assert!(machine.vcpus[1].powered_on);
    assert_eq!(machine.vcpus[1].arch.pc, 0x1234_0000);
    assert_eq!(machine.vcpus[1].arch.x[0], 0x55AA);
    assert_eq!(machine.vcpus[1].arch.current_el, 1);
    assert_eq!(machine.vcpus[0].arch.x[0], 0);
}

#[test]
fn psci_cpu_on_preserves_el2_for_secondary_vcpu() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.mpidr_el1 = 0x8000_0000;
    cpu0.sp_el2 = 0x9000_0000;
    cpu0.current_el = 2;
    cpu0.spsel = true;
    cpu0.psci_via_engine = true;

    let mut cpu1 = Aarch64ArchState::new();
    cpu1.mpidr_el1 = 0x8000_0001;
    cpu1.psci_via_engine = true;

    let mut machine = HelmBoard {
        sys_mem: Box::new(HelmAddressSpace::new(FlatMem::new(0, 0))),
        vcpus: vec![
            HelmVcpu {
                arch: cpu0,
                fs: FsState::new(),
                powered_on: true,
            },
            HelmVcpu {
                arch: cpu1,
                fs: FsState::new(),
                powered_on: false,
            },
        ],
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
        irq_lines: Vec::new(),
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    HelmEngine::<VirtualTiming>::handle_fs_psci_call(
        &mut machine,
        0,
        "smc",
        0x8400_0003,
        0x8000_0001,
        0x2345_0000,
        0xAA55,
    )
    .unwrap();

    assert!(machine.vcpus[1].powered_on);
    assert_eq!(machine.vcpus[1].arch.current_el, 2);
    assert_eq!(machine.vcpus[1].arch.sp_el2, 0x8FFE_0000);
    assert_eq!((machine.vcpus[1].arch.id_aa64pfr0_el1 >> 8) & 0xF, 1);
}

#[test]
fn psci_system_off_exits_machine() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.mpidr_el1 = 0x8000_0000;
    cpu0.current_el = 1;
    cpu0.spsel = true;
    cpu0.psci_via_engine = true;

    let mut machine = HelmBoard {
        sys_mem: Box::new(HelmAddressSpace::new(FlatMem::new(0, 0))),
        vcpus: vec![HelmVcpu {
            arch: cpu0,
            fs: FsState::new(),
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
        irq_lines: Vec::new(),
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    let err = HelmEngine::<VirtualTiming>::handle_fs_psci_call(
        &mut machine,
        0,
        "smc",
        0x8400_0008,
        0,
        0,
        0,
    )
    .unwrap_err();
    assert!(matches!(err, HartException::Exit { code: 0 }));
}

#[test]
fn psci_system_reset_exits_machine() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.mpidr_el1 = 0x8000_0000;
    cpu0.current_el = 1;
    cpu0.spsel = true;
    cpu0.psci_via_engine = true;

    let mut machine = HelmBoard {
        sys_mem: Box::new(HelmAddressSpace::new(FlatMem::new(0, 0))),
        vcpus: vec![HelmVcpu {
            arch: cpu0,
            fs: FsState::new(),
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
        irq_lines: Vec::new(),
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    let err = HelmEngine::<VirtualTiming>::handle_fs_psci_call(
        &mut machine,
        0,
        "smc",
        0x8400_0009,
        0,
        0,
        0,
    )
    .unwrap_err();
    assert!(matches!(err, HartException::Exit { code: 0 }));
}

#[test]
fn fs_irq_polling_uses_selected_vcpu_irq_line() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.pc = 0;
    cpu0.current_el = 1;
    cpu0.spsel = true;

    let mut cpu1 = Aarch64ArchState::new();
    cpu1.pc = 0;
    cpu1.current_el = 1;
    cpu1.spsel = true;

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1000));
    sys_mem.ram.load_bytes(0, &0xD503_201Fu32.to_le_bytes());

    let machine = HelmBoard {
        sys_mem: Box::new(sys_mem),
        vcpus: vec![
            HelmVcpu {
                arch: cpu0,
                fs: FsState::new(),
                powered_on: false,
            },
            HelmVcpu {
                arch: cpu1,
                fs: FsState::new(),
                powered_on: true,
            },
        ],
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
        irq_lines: vec![
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        ],
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1000,
    );
    engine.session = HelmMachine::new_primary(HelmCore::Aarch64(Aarch64Core::System(machine)));
    engine.irq_poll_countdown = 1;

    engine
        .step_aarch64_system()
        .expect("secondary vCPU should execute a NOP");

    let machine = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::machine)
        .expect("machine should remain present");
    assert!(
        !machine.vcpus[1].fs.irq_pending,
        "CPU1 must not inherit CPU0's IRQ line state"
    );
}

#[test]
fn system_mode_accessors_follow_last_selected_vcpu() {
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.pc = 0x0;
    cpu0.current_el = 1;
    cpu0.spsel = true;

    let mut cpu1 = Aarch64ArchState::new();
    cpu1.pc = 0x1000;
    cpu1.current_el = 1;
    cpu1.spsel = true;

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    sys_mem
        .ram
        .load_bytes(0x1000, &0xD503_201Fu32.to_le_bytes());

    let machine = HelmBoard {
        sys_mem: Box::new(sys_mem),
        vcpus: vec![
            HelmVcpu {
                arch: cpu0,
                fs: FsState::new(),
                powered_on: false,
            },
            HelmVcpu {
                arch: cpu1,
                fs: FsState::new(),
                powered_on: true,
            },
        ],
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
        irq_lines: vec![
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        ],
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.session = HelmMachine::new_primary(HelmCore::Aarch64(Aarch64Core::System(machine)));

    engine
        .step_aarch64_system()
        .expect("secondary vCPU should execute a NOP");

    assert_eq!(engine.active_fs_vcpu, 1);
    assert_eq!(
        engine
            .aarch64_state_for_current_context()
            .map(|state| state.pc),
        Some(0x1004)
    );
    assert_eq!(engine.with_a64_state_mut(|state| state.pc), Some(0x1004));
}

/// Combined multi-vCPU integration test: proves that both the IRQ line and
/// the state accessor path are correctly routed to the *active* vCPU, not
/// always vCPU 0.
///
/// Setup:
///   - CPU 0: powered **off**, IRQ line **asserted**
///   - CPU 1: powered **on**,  IRQ line **deasserted**
///   - CPU 1 at PC 0x1000, CPU 0 at PC 0x0
///
/// This test steps the system twice. After each step:
///   1. `active_fs_vcpu` must be 1 (only CPU 1 is runnable).
///   2. `aarch64_state_for_current_context()` must return CPU 1's state
///      (PC advancing from 0x1000).
///   3. CPU 1's `irq_pending` must be false (its own line is deasserted),
///      proving that the IRQ poll reads from `irq_lines[1]`, not
///      `irq_lines[0]`.
///   4. CPU 0's `irq_pending` reflects its own (asserted) line through
///      `pick_next_fs_vcpu`'s sync pass, but CPU 0 never executes because
///      it is powered off.
#[test]
fn multi_vcpu_irq_and_state_path_combined() {
    // ── Build vCPUs ──────────────────────────────────────────────────────
    let mut cpu0 = Aarch64ArchState::new();
    cpu0.pc = 0x0;
    cpu0.current_el = 1;
    cpu0.spsel = true;

    let mut cpu1 = Aarch64ArchState::new();
    cpu1.pc = 0x1000;
    cpu1.current_el = 1;
    cpu1.spsel = true;

    // ── System memory: NOPs at both PC origins ───────────────────────────
    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let nop = 0xD503_201Fu32;
    for offset in (0..0x100).step_by(4) {
        sys_mem.ram.load_bytes(offset as u64, &nop.to_le_bytes());
    }
    for offset in (0x1000..0x1100).step_by(4) {
        sys_mem.ram.load_bytes(offset as u64, &nop.to_le_bytes());
    }

    // ── IRQ lines: CPU 0 asserted, CPU 1 deasserted ─────────────────────
    let irq0 = Arc::new(AtomicBool::new(true));
    let irq1 = Arc::new(AtomicBool::new(false));

    let machine = HelmBoard {
        sys_mem: Box::new(sys_mem),
        vcpus: vec![
            HelmVcpu {
                arch: cpu0,
                fs: FsState::new(),
                powered_on: false, // CPU 0 OFF
            },
            HelmVcpu {
                arch: cpu1,
                fs: FsState::new(),
                powered_on: true, // CPU 1 ON
            },
        ],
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
        irq_lines: vec![irq0.clone(), irq1.clone()],
        gic: None,
        pci_msi: None,
        clock: 0,
        clock_rem: 0,
        running: 1,
    };

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.session = HelmMachine::new_primary(HelmCore::Aarch64(Aarch64Core::System(machine)));
    // Force IRQ poll on the very next step so we can observe the assignment.
    engine.irq_poll_countdown = 1;

    // ── Step 1 ───────────────────────────────────────────────────────────
    engine
        .step_aarch64_system()
        .expect("CPU 1 should execute a NOP (step 1)");

    // (a) active_fs_vcpu must be CPU 1
    assert_eq!(
        engine.active_fs_vcpu, 1,
        "scheduler should pick CPU 1 (the only powered-on vCPU)"
    );

    // (b) State accessor must return CPU 1's post-step PC
    assert_eq!(
        engine.aarch64_state_for_current_context().map(|s| s.pc),
        Some(0x1004),
        "state accessor must return CPU 1's PC after one NOP"
    );

    // (c) with_a64_state_mut must agree
    assert_eq!(
        engine.with_a64_state_mut(|s| s.pc),
        Some(0x1004),
        "with_a64_state_mut must return CPU 1's PC"
    );

    {
        let machine = engine
            .session
            .aarch64()
            .and_then(Aarch64Core::machine)
            .expect("board must be present");

        // (d) CPU 1's irq_pending must be false (its line is deasserted)
        assert!(
            !machine.vcpus[1].fs.irq_pending,
            "CPU 1 must observe its own (deasserted) IRQ line, not CPU 0's"
        );

        // (e) CPU 0's irq_pending reflects its own asserted line via the
        //     pick_next_fs_vcpu sync pass, but CPU 0 never executes.
        assert!(
            machine.vcpus[0].fs.irq_pending,
            "CPU 0's IRQ line is asserted; its irq_pending should be true from sync"
        );

        // (f) CPU 0's PC must not have advanced (it's powered off).
        assert_eq!(
            machine.vcpus[0].arch.pc, 0x0,
            "CPU 0 is powered off; its PC must not advance"
        );
    }

    // ── Step 2: force IRQ poll again ─────────────────────────────────────
    engine.irq_poll_countdown = 1;
    engine
        .step_aarch64_system()
        .expect("CPU 1 should execute a second NOP (step 2)");

    assert_eq!(
        engine.active_fs_vcpu, 1,
        "scheduler should still pick CPU 1"
    );
    assert_eq!(
        engine.aarch64_state_for_current_context().map(|s| s.pc),
        Some(0x1008),
        "CPU 1's PC must advance to 0x1008 after second NOP"
    );

    {
        let machine = engine
            .session
            .aarch64()
            .and_then(Aarch64Core::machine)
            .expect("board must be present");

        assert!(
            !machine.vcpus[1].fs.irq_pending,
            "CPU 1 must still have no IRQ pending (step 2)"
        );
    }

    // ── Now power on CPU 0 and step both ────────────────────────────────
    // This proves that when CPU 0 becomes runnable, the engine switches to
    // it and reads *its* IRQ line.
    //
    // Deassert CPU 0's IRQ line first so the step executes a NOP instead of
    // taking an exception entry (VBAR_EL1 is 0 → the IRQ vector would land
    // at 0x280, outside the loaded NOP sled).  Then re-assert it after the
    // step to verify the IRQ poll reads the correct per-vCPU line.
    irq0.store(false, std::sync::atomic::Ordering::Relaxed);
    {
        let machine = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .expect("board must be present");
        machine.vcpus[0].powered_on = true;
    }
    engine.irq_poll_countdown = 1;

    // With both CPUs on, the round-robin scheduler will pick the next one
    // after CPU 1.  `next_vcpu` was advanced past CPU 1 in the previous
    // step, so it should wrap to CPU 0.
    engine
        .step_aarch64_system()
        .expect("should execute on one of the powered-on CPUs (step 3)");

    let stepped_vcpu = engine.active_fs_vcpu;
    // The scheduler may pick CPU 0 or CPU 1; what matters is that the
    // state accessor returns the correct PC for whichever was chosen.
    let expected_pc = if stepped_vcpu == 0 {
        0x4 // CPU 0 started at 0, one NOP → 4
    } else {
        0x100C // CPU 1 started at 0x1000, three NOPs → 0x100C
    };
    assert_eq!(
        engine.aarch64_state_for_current_context().map(|s| s.pc),
        Some(expected_pc),
        "state accessor must return correct PC for vCPU {stepped_vcpu}"
    );

    // ── Step 4: re-assert CPU 0's line, deassert CPU 1's, verify ─────
    irq0.store(true, std::sync::atomic::Ordering::Relaxed);
    irq1.store(false, std::sync::atomic::Ordering::Relaxed);
    engine.irq_poll_countdown = 1;

    // Mask IRQs on both CPUs so the IRQ poll sets irq_pending but does
    // not trigger exception entry (we want to observe the flag directly).
    {
        let machine = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .expect("board must be present");
        machine.vcpus[0].arch.daif = 0xF; // mask all
        machine.vcpus[1].arch.daif = 0xF; // mask all
    }

    engine
        .step_aarch64_system()
        .expect("should execute a NOP (step 4)");

    {
        let machine = engine
            .session
            .aarch64()
            .and_then(Aarch64Core::machine)
            .expect("board must be present");

        // After the IRQ poll, each vCPU's irq_pending must match its own
        // line, not the other's.  pick_next_fs_vcpu syncs all lines.
        assert!(
            machine.vcpus[0].fs.irq_pending,
            "CPU 0's irq_pending must be true (its line is asserted)"
        );
        assert!(
            !machine.vcpus[1].fs.irq_pending,
            "CPU 1's irq_pending must be false (its line is deasserted)"
        );
    }
}

#[test]
fn next_timer_countdown_saturates_large_deadlines() {
    let mut a64 = Aarch64ArchState::new();
    let fs = FsState::new();

    a64.cntp_ctl_el0 = 1;
    a64.cntp_cval_el0 = u64::from(u32::MAX) + 1;

    assert_eq!(crate::next_timer_countdown(&a64, &fs), 4096);
}

#[test]
fn aarch64_se_decode_cache_rechecks_raw_after_code_change() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );

    engine.load_bytes(0x100, &0xD503_201Fu32.to_le_bytes()); // nop
    engine.set_pc(0x100);
    assert_eq!(engine.run(1), crate::StopReason::Quantum);

    {
        let a64 = engine
            .session
            .aarch64()
            .and_then(Aarch64Core::state)
            .expect("functional AArch64 state");
        assert_eq!(a64.pc, 0x104);
    }

    engine.load_bytes(0x100, &0x9100_1400u32.to_le_bytes()); // add x0, x0, #5
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.pc = 0x100;
        a64.write_x(0, 2);
    }

    assert_eq!(engine.run(1), crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 7);
}
