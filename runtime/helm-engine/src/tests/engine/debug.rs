use super::*;

// ── Device introspection tests ──────────────────────────────────────────

#[test]
fn gicv2_introspection_queries_live_state() {
    use crate::platform::arm_virt::ArmVirtGicVersion;

    let sim = build_simulator_from_request(
        SimulatorBuildRequest::new(
            Isa::AArch64,
            ExecMode::System,
            TimingChoice::VirtualTiming { ipc: 1.0 },
            BuiltInPlatform::ArmVirt.default_ram_base(),
            0x20_0000,
        )
        .with_platform(BuiltInPlatform::ArmVirt)
        .with_arm_virt_defaults(1, ArmVirtGicVersion::V2),
    );

    // Initially all masks should be zero
    let pending = sim.gic_pending_mask(0, 1).expect("GICv2 should be present");
    assert_eq!(pending, 0);
    let enabled = sim.gic_enabled_mask(0, 1).expect("GICv2 should be present");
    assert_eq!(enabled, 0);
    let active = sim.gic_active_mask(0, 1).expect("GICv2 should be present");
    assert_eq!(active, 0);
}

#[test]
fn uart_introspection_reports_initial_state() {
    use crate::platform::arm_virt::ArmVirtGicVersion;

    let sim = build_simulator_from_request(
        SimulatorBuildRequest::new(
            Isa::AArch64,
            ExecMode::System,
            TimingChoice::VirtualTiming { ipc: 1.0 },
            BuiltInPlatform::ArmVirt.default_ram_base(),
            0x20_0000,
        )
        .with_platform(BuiltInPlatform::ArmVirt)
        .with_arm_virt_defaults(1, ArmVirtGicVersion::V2),
    );

    assert_eq!(sim.uart_tx_count(), Some(0));
    assert_eq!(sim.uart_rx_count(), Some(0));
    assert_eq!(sim.uart_is_tx_full(), Some(false));
    assert_eq!(sim.uart_is_rx_empty(), Some(true));
}

#[test]
fn read_gpr_works_for_riscv() {
    let sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    // x0 is hardwired 0
    assert_eq!(sim.read_gpr(0), Some(0));
    // Other registers start at 0
    assert_eq!(sim.read_gpr(1), Some(0));
    // Out of range returns None
    assert_eq!(sim.read_gpr(32), None);
}

#[test]
fn read_gpr_works_for_aarch64() {
    let sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    assert_eq!(sim.read_gpr(0), Some(0));
    // x31 = SP
    assert!(sim.read_gpr(31).is_some());
}

#[test]
fn gdb_target_reads_and_writes_aarch64_state() {
    let mut sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));
    sim.set_pc(0x1000);

    let mut target = crate::HelmSimGdbTarget::new(&mut sim);
    assert_eq!(target.num_registers(), 33);
    assert_eq!(target.read_register(32), Some(0x1000));

    assert!(target.write_register(0, 0x1234));
    assert!(target.write_register(31, 0x7fff_0000));
    assert!(target.write_register(32, 0x2000));

    assert_eq!(target.read_register(0), Some(0x1234));
    assert_eq!(target.read_register(31), Some(0x7fff_0000));
    assert_eq!(target.read_pc(), 0x2000);
}

#[test]
fn gdb_target_reads_and_writes_memory() {
    let mut sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::RiscV,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    let mut target = crate::HelmSimGdbTarget::new(&mut sim);
    assert!(target.write_memory(0x40, &[1, 2, 3, 4]));
    assert_eq!(target.read_memory(0x40, 4), Some(vec![1, 2, 3, 4]));
    // x0 remains hardwired to zero on RISC-V.
    assert!(target.write_register(0, 99));
    assert_eq!(target.read_register(0), Some(0));
}

#[test]
fn inspectable_snapshot_reports_registers_symbols_and_memory() {
    let mut sim = build_simulator_from_request(SimulatorBuildRequest::new(
        Isa::AArch64,
        ExecMode::Functional,
        TimingChoice::VirtualTiming { ipc: 1.0 },
        0,
        0x2000,
    ));

    sim.with_a64_state_mut(|state| {
        state.pc = 0x4000;
        state.x[0] = 0x1234;
        state.write_xsp(31, 0x7fff_0000);
        state.nzcv = 0xA000_0000;
    })
    .expect("aarch64 state");
    match &mut sim {
        HelmSim::VirtualTiming(engine) => engine.symbols.push(crate::loader::ElfSymbol {
            name: "_start".to_string(),
            addr: 0x4000,
            size: 0x40,
            is_func: true,
        }),
        HelmSim::IntervalTiming(engine) => engine.symbols.push(crate::loader::ElfSymbol {
            name: "_start".to_string(),
            addr: 0x4000,
            size: 0x40,
            is_func: true,
        }),
        HelmSim::AccurateTiming(engine) => engine.symbols.push(crate::loader::ElfSymbol {
            name: "_start".to_string(),
            addr: 0x4000,
            size: 0x40,
            is_func: true,
        }),
    }
    sim.load_bytes(0x80, &[0xAA, 0xBB, 0xCC, 0xDD]);

    let inspection = sim.inspect();
    assert_eq!(inspection.arch.as_deref(), Some("aarch64"));
    assert_eq!(inspection.pc, 0x4000);
    assert!(inspection
        .int_regs
        .iter()
        .any(|(name, value)| name == "x0" && *value == 0x1234));
    assert!(inspection
        .int_regs
        .iter()
        .any(|(name, value)| name == "sp" && *value == 0x7fff_0000));
    assert_eq!(
        inspection.extras.get("nzcv").map(String::as_str),
        Some("0xa0000000")
    );
    assert_eq!(inspection.symbols.len(), 1);
    assert_eq!(inspection.symbols[0].name, "_start");

    assert_eq!(sim.inspect_memory(0x81, 2), Some(vec![0xBB, 0xCC]));
}

#[test]
fn inspectable_snapshot_reports_system_device_state() {
    use crate::platform::arm_virt::ArmVirtGicVersion;

    let sim = build_simulator_from_request(
        SimulatorBuildRequest::new(
            Isa::AArch64,
            ExecMode::System,
            TimingChoice::VirtualTiming { ipc: 1.0 },
            BuiltInPlatform::ArmVirt.default_ram_base(),
            0x20_0000,
        )
        .with_platform(BuiltInPlatform::ArmVirt)
        .with_arm_virt_defaults(1, ArmVirtGicVersion::V2),
    );

    let inspection = sim.inspect();
    let uart = inspection
        .devices
        .iter()
        .find(|device| device.name == "uart")
        .expect("uart device state");
    assert_eq!(uart.fields.get("tx_count").map(String::as_str), Some("0"));
    assert_eq!(
        uart.fields.get("rx_empty").map(String::as_str),
        Some("true")
    );

    let gic = inspection
        .devices
        .iter()
        .find(|device| device.name == "gicv2")
        .expect("gic device state");
    assert_eq!(
        gic.fields.get("pending_mask_1").map(String::as_str),
        Some("0x00000000")
    );
}

#[test]
fn debug_connections_are_arch_agnostic_and_do_not_mutate_execution_selection() {
    let mut engine = HelmEngine::new(
        Isa::RiscV,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    let aarch64_id = engine
        .session
        .push(HelmCore::Aarch64(Aarch64Core::Functional(
            Aarch64ArchState::new(),
        )));
    assert!(engine.session.set_runtime_label(aarch64_id, "a64-runtime"));
    assert!(engine
        .session
        .set_runtime_role(aarch64_id, crate::session::HelmCoreRole::Accelerator));
    assert!(engine
        .session
        .set_runtime_domain(aarch64_id, crate::session::HelmCluster(2)));

    let mut sim = HelmSim::VirtualTiming(engine);
    assert_eq!(sim.debug_pc(), 0);
    assert_eq!(sim.debug_read_gpr(0), Some(0));
    let connections = sim.debug_connections();
    assert_eq!(connections.len(), 2);
    assert_eq!(connections[0].arch, "riscv64");
    assert_eq!(connections[0].role, "primary_cpu");
    assert!(connections[0].active);
    assert_eq!(connections[1].arch, "aarch64");
    assert_eq!(connections[1].label, "a64-runtime");
    assert_eq!(connections[1].role, "accelerator");
    assert_eq!(connections[1].domain, 2);
    assert!(!connections[1].active);

    assert!(sim.select_debug_connection(aarch64_id.0));
    let active = sim
        .active_debug_connection()
        .expect("active debug connection");
    assert_eq!(active.runtime_id, aarch64_id.0);
    assert_eq!(active.arch, "aarch64");
    assert!(active.active);
    // Debug selection should not change the execution-active runtime slot.
    assert_eq!(
        match &sim {
            HelmSim::VirtualTiming(engine) => engine.session.active_id().0,
            HelmSim::IntervalTiming(engine) => engine.session.active_id().0,
            HelmSim::AccurateTiming(engine) => engine.session.active_id().0,
        },
        0
    );
    assert_eq!(
        sim.save_debug_checkpoint_values().unwrap()[0],
        ("pc".to_string(), 0)
    );

    let mut target = crate::HelmSimGdbTarget::new(&mut sim);
    assert!(target.write_register(0, 0x55aa));
    assert_eq!(target.read_register(0), Some(0x55aa));
    let checkpoint = sim.save_debug_checkpoint_values().unwrap();
    assert!(checkpoint
        .iter()
        .any(|(name, value)| name == "x0" && *value == 0x55aa));
}
