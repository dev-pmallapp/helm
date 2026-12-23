use crate::address_space::{drain_pci_bus_remaps, HelmAddressSpace};
use crate::fs::FsState;
use crate::platform::arm_virt::ArmVirtDevices;
use crate::session::{HelmBoard, HelmCore, HelmGic, HelmMachine, HelmVcpu};
use crate::{
    build_simulator_from_request, classify_aarch64_opcode, Aarch64Core, ExecMode, FlatMem,
    HelmEngine, HelmSim, Isa, SimulatorBuildRequest, TimingChoice, VirtualTiming,
};
use helm_arch::aarch64::insn::Opcode;
use helm_arch::Aarch64ArchState;
use helm_core::{AccessType, HartException, MemInterface};
use helm_debug::{GdbTarget, Inspectable};
use helm_hw_pci::{config::PciConfigSpace, Bdf, PciBus, PciEndpoint};
#[cfg(feature = "jit-tiered")]
use helm_jit::cache::PROMOTE_THRESHOLD;
#[cfg(feature = "jit")]
use helm_jit::runtime::{JitRuntimeConfig, DEFAULT_RUNTIME_CONFIG};
#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
use helm_jit::trace::compiler::CompiledTrace;
#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
use helm_jit::trace::exit::TraceInvalidationEvent;
#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
use helm_jit::trace::GUARD_MISS_THRESHOLD;
use helm_platform::{BuiltInPlatform, QuirkSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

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

#[cfg(feature = "jit")]
const DEFAULT_INFLATE_TEST: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/aarch64/binaries/inflate_test"
);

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

#[cfg(feature = "jit")]
fn encode_add_imm(sf: u32, sh: u32, imm12: u32, rn: u32, rd: u32) -> u32 {
    (sf << 31) | (0b10001 << 24) | (sh << 22) | (imm12 << 10) | (rn << 5) | rd
}

#[cfg(feature = "jit")]
fn encode_adrp(immhi: u32, immlo: u32, rd: u32) -> u32 {
    (1 << 31) | (immlo << 29) | (0b10000 << 24) | (immhi << 5) | rd
}

#[cfg(feature = "jit")]
fn encode_mrs(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (1 << 21)
        | (1 << 20)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}

/// Encode LDXR Xt, [Xn] (exclusive load - unsupported by JIT).
fn encode_ldxr(rt: u32, rn: u32) -> u32 {
    0xC85F_FC00 | (rn << 5) | rt
}

/// Encode MSR sysreg, Xt.
fn encode_msr(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (1 << 20) // o0 high bit (op0=3 when o0=1)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}

/// Encode ORR Xd, Xn, #imm (logical immediate).
fn encode_orr_imm(rd: u32, rn: u32, imm_enc: u32) -> u32 {
    // B2 prefix = ORR 64-bit immediate
    0xB200_0000 | ((imm_enc & 0x1FFF) << 10) | (rn << 5) | rd
}

#[cfg(feature = "jit")]
fn encode_b(imm26: i32) -> u32 {
    (0b00101 << 26) | ((imm26 as u32) & 0x03FF_FFFF)
}

#[cfg(feature = "jit")]
fn encode_b_cond(cond: u32, imm19: i32) -> u32 {
    (0b01010100 << 24) | (((imm19 as u32) & 0x7ffff) << 5) | (cond & 0xf)
}

#[cfg(feature = "jit")]
fn encode_cbnz(sf: u32, imm19: i32, rt: u32) -> u32 {
    (sf << 31) | (0b011010_1 << 24) | (((imm19 as u32) & 0x7ffff) << 5) | rt
}

#[cfg(feature = "jit")]
fn encode_subs_imm(sf: u32, sh: u32, imm12: u32, rn: u32, rd: u32) -> u32 {
    (sf << 31)
        | (1 << 30)
        | (1 << 29)
        | (0b10001 << 24)
        | (sh << 22)
        | (imm12 << 10)
        | (rn << 5)
        | rd
}

#[cfg(feature = "jit")]
fn encode_orr_reg(sf: u32, shift_type: u32, rm: u32, shift_amt: u32, rn: u32, rd: u32) -> u32 {
    (sf << 31)
        | (0b01 << 29)
        | (0b01010 << 24)
        | (shift_type << 22)
        | (rm << 16)
        | (shift_amt << 10)
        | (rn << 5)
        | rd
}

#[cfg(feature = "jit-stencil")]
fn encode_rv64_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0x0FFF) << 20) | (rs1 << 15) | (rd << 7) | 0b0010011
}

#[cfg(feature = "jit-stencil")]
fn encode_rv64_jal(rd: u32, offset: i32) -> u32 {
    let imm = (offset as u32) & 0x001F_FFFF;
    let bit20 = ((imm >> 20) & 0x1) << 31;
    let bits10_1 = ((imm >> 1) & 0x03FF) << 21;
    let bit11 = ((imm >> 11) & 0x1) << 20;
    let bits19_12 = ((imm >> 12) & 0xFF) << 12;
    bit20 | bits10_1 | bit11 | bits19_12 | (rd << 7) | 0b1101111
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
fn make_test_trace(start_pc: u64) -> CompiledTrace {
    make_guard_test_trace(start_pc, start_pc + 0x10)
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
fn make_guard_test_trace(start_pc: u64, target_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut add = Instruction::zeroed();
    add.opcode = Opcode::AddImm;
    add.pc = start_pc;
    add.rd = 0;
    add.rn = 0;
    add.imm = 1;
    add.sf = true;

    let mut branch = Instruction::zeroed();
    branch.opcode = Opcode::Cbnz;
    branch.pc = start_pc + 4;
    branch.rd = 0;
    branch.imm = target_pc.wrapping_sub(branch.pc) as i64;
    branch.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[add, branch],
        start_pc,
    )
    .unwrap()
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
fn make_linear_test_trace(start_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut add0 = Instruction::zeroed();
    add0.opcode = Opcode::AddImm;
    add0.pc = start_pc;
    add0.rd = 1;
    add0.rn = 1;
    add0.imm = 1;
    add0.sf = true;

    let mut add1 = Instruction::zeroed();
    add1.opcode = Opcode::AddImm;
    add1.pc = start_pc + 4;
    add1.rd = 1;
    add1.rn = 1;
    add1.imm = 1;
    add1.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[add0, add1],
        start_pc,
    )
    .unwrap()
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
fn make_fused_subs_bne_trace(start_pc: u64, target_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut subs = Instruction::zeroed();
    subs.opcode = Opcode::SubsImm;
    subs.pc = start_pc;
    subs.rd = 0;
    subs.rn = 0;
    subs.imm = 1;
    subs.sf = true;

    let mut bne = Instruction::zeroed();
    bne.opcode = Opcode::BCond;
    bne.pc = start_pc + 4;
    bne.imm = target_pc.wrapping_sub(bne.pc) as i64;
    bne.cond = 1;

    let mut add = Instruction::zeroed();
    add.opcode = Opcode::AddImm;
    add.pc = start_pc + 8;
    add.rd = 1;
    add.rn = 1;
    add.imm = 1;
    add.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[subs, bne, add],
        start_pc,
    )
    .unwrap()
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_se_fallback_uses_bounded_interpreter_batch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // supported by dynasm JIT
        encode_ldxr(1, 31),            // LDXR X1, [SP] -> unsupported by dynasm JIT
        encode_b(-2),                  // loop back to the LDXR
    ];
    let bytes: Vec<u8> = code.into_iter().flat_map(u32::to_le_bytes).collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns + 1);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert_eq!(
        engine.insns_retired,
        DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns + 1,
        "one JIT insn plus one bounded interpreter batch should retire"
    );

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 1);
    assert_eq!(
        stats.fallback_insns.get(),
        DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns
    );
    assert_eq!(stats.unsupported_block_starts.get(), 1);
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.block_cache_misses.get() >= 1);
    assert_eq!(stats.unsupported_opcodes.total(), 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_adrp_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1234, &encode_adrp(0, 0, 0).to_le_bytes());
    engine.set_pc(0x1234);

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x1000);
    assert_eq!(a64.pc, 0x1238);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_orr_reg_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &encode_orr_reg(1, 0, 2, 4, 1, 0).to_le_bytes());
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x1);
        a64.write_x(2, 0x10);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x101);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldrb_reg_offset_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0x3862_6820u32.to_le_bytes()); // LDRB W0, [X1, X2]
    engine.load_bytes(0x2003, &[0xAB]);
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x2000);
        a64.write_x(2, 3);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0xAB);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldrb_reg_offset_sxtw_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0x3860_CA41u32.to_le_bytes()); // LDRB W1, [X18, W0, SXTW]
    engine.load_bytes(0x2005, &[0x7F]);
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 5);
        a64.write_x(18, 0x2000);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(1), 0x7F);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldr_x_pre_index_preserves_pinned_x1() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0xF841_8C24u32.to_le_bytes()); // LDR X4, [X1, #24]!
    engine.load_bytes(0x2018, &0x1122_3344_5566_7788u64.to_le_bytes());
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x2000);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(4), 0x1122_3344_5566_7788);
    assert_eq!(
        a64.read_x(1),
        0x2018,
        "pre-index writeback must preserve X1"
    );
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ubfm_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0xD344_FC00u32.to_le_bytes()); // LSR X0, X0, #4 (UBFM)
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 0xFF00);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x0FF0);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_se_elf_smoke_runs_without_native_fault() {
    // Downloaded asset, absent from a clean checkout.
    if !std::path::Path::new(DEFAULT_INFLATE_TEST).exists() {
        return;
    }

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        256 * 1024 * 1024,
    );
    engine
        .load_aarch64_elf(
            DEFAULT_INFLATE_TEST,
            &["inflate_test"],
            &[
                "HOME=/tmp/home/pmallapp",
                "TERM=dumb",
                "PATH=/usr/bin:/bin",
                "LANG=C",
                "USER=helm",
            ],
        )
        .expect("load AArch64 ELF");
    engine.set_jit(true).unwrap();

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert!(engine.insns_retired >= 1);

    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_executed.get() >= 1 || stats.fallback_count.get() >= 1,
        "SE-mode JIT should retire work through either compiled blocks or bounded fallback"
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_perf_stats_report_cache_metadata() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 1, 0, 0),
        encode_b(-1), // self-loop on the branch instruction
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.compiled_guest_insns.get() >= stats.blocks_compiled.get());
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.cache_entries >= 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_aarch64_branchy_loop_reports_longer_compiled_blocks() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_cbnz(1, 2, 2),           // CBNZ X2, +8 -> skip ADD if x2 != 0
        encode_add_imm(1, 0, 1, 1, 1),  // ADD X1, X1, #1
        encode_add_imm(1, 0, 2, 2, 1),  // ADD X2, X2, #1
        encode_subs_imm(1, 0, 1, 0, 0), // SUBS X0, X0, #1
        encode_b_cond(1, -4),           // B.NE back to 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 3);
        a64.write_x(1, 10);
        a64.write_x(2, 0);
    }

    // The whole 5-instruction block: `run_jit(n)` no longer enters a block
    // that holds more than `n` instructions (#119).
    let stop = engine.run_jit(5);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(
        stats.compiled_guest_insns.get() >= 4,
        "expected at least one branch-heavy block to compile past the conditional branch"
    );
    assert!(
        stats.compiled_guest_insns.get() / stats.blocks_compiled.get() >= 4,
        "average compiled block length should reflect conditional fallthrough continuity"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_aarch64_multi_block_hot_loop_compiles_trace_candidate() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_b(2),  // 0x1000 -> 0x1008
        0xD503_201F,  // nop padding at 0x1004
        encode_b(-2), // 0x1008 -> 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(140);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.traces_compiled.get() >= 1);
    assert!(stats.trace_guest_insns.get() >= 1);
    assert_eq!(stats.traces_executed.get(), 0);
    assert!(stats.trace_cache_entries >= 1);
}

#[cfg(feature = "jit-stencil")]
#[test]
fn jit_rv64_perf_stats_report_cache_activity() {
    let mut engine = HelmEngine::new(
        Isa::RiscV,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [encode_rv64_addi(1, 1, 1), encode_rv64_jal(0, -4)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert_eq!(engine.insns_retired, 8);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.compiled_guest_insns.get() >= stats.blocks_compiled.get());
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.block_cache_misses.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.cache_entries >= 1);
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
#[test]
fn jit_trace_cache_invalidation_updates_retire_stats() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_guard_test_trace(0x1000, 0x1010));

    engine.invalidate_jit_traces(TraceInvalidationEvent::AddressSpaceChange);

    assert!(engine
        .jit_trace_cache
        .as_ref()
        .expect("trace cache")
        .is_empty());
    let stats = engine.jit_perf_stats();
    assert_eq!(stats.trace_retired.get(), 1);
    assert_eq!(stats.trace_cache_entries, 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_lookup_ordering_updates_hit_and_miss_stats_before_dispatch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [encode_b(0)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_test_trace(0x1000));

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.trace_cache_hits.get() >= 1);
    assert_eq!(stats.traces_executed.get(), 0);
    assert!(stats.block_cache_hits.get() >= 1);

    engine.set_pc(0x1100);
    engine.load_bytes(0x1100, &encode_b(0).to_le_bytes());
    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.trace_cache_misses.get() >= 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_executes_enabled_trace_before_block_cache() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_add_imm(1, 0, 1, 1, 1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_linear_test_trace(0x1000));

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(1), 2);
    assert_eq!(a64.pc, 0x1008);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert!(stats.trace_cache_hits.get() >= 1);
    assert_eq!(stats.blocks_executed.get(), 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_guard_exit_resumes_in_block_jit_and_updates_stats() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 1, 1, 1), // x1 += 1
        encode_cbnz(1, 3, 0),          // if x0 != 0, jump to 0x1010
        encode_add_imm(1, 0, 1, 1, 1), // off-trace fallthrough
        0xD503_201F,                   // padding at 0x100c
        encode_b(0),                   // 0x1010 self-loop
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_test_trace(0x1000));

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 1);
        a64.write_x(1, 0);
    }

    let stop = engine.run_jit(3);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 2);
    assert_eq!(a64.pc, 0x1010);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(stats.trace_guard_exits.get(), 1);
    assert!(stats.blocks_executed.get() >= 1);
}

#[cfg(feature = "jit-stencil")]
#[test]
fn jit_aarch64_system_mode_compiles_identity_mapped_block() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_b(-1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_compiled.get() >= 1,
        "system-mode JIT should compile from system memory rather than hand off immediately"
    );
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_aarch64_system_mode_tiered_uses_dynasm_blocks() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_b(-1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");
    engine.set_pc(0x1000);

    let stop = engine.run_jit(u64::from(PROMOTE_THRESHOLD) * 2);
    assert_eq!(stop, crate::StopReason::Quantum);

    // FS compiles with the hot-tier backend from the start: no stencil
    // baseline, no promotion.
    let stats = engine.jit_perf_stats();
    assert_eq!(stats.cache_promotions, 0);
    assert!(stats.blocks_executed.get() >= u64::from(PROMOTE_THRESHOLD));
    assert_eq!(
        jit_cached_block_tier(&mut engine, 0x1000, Some(1)),
        Some(helm_jit::cache::JitTier::Dynasm),
        "FS blocks are compiled by dynasm in a tiered build"
    );
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_syscall_mode_keeps_tiered_stencil_baseline() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );

    engine.set_jit(true).unwrap();

    assert_eq!(
        engine.jit_backend.as_ref().map(|b| b.name()),
        Some("stencil"),
        "SE mode should keep the stencil baseline when tiered JIT is enabled"
    );
    assert!(
        engine.jit_hot_backend.is_some(),
        "SE mode should keep the dynasm hot-tier backend available"
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_el2_resumes_after_unsupported_start_batch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        interp_fallback_batch_insns: 1,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [
        encode_ldxr(2, 31), // LDXR X2, [SP] -> unsupported by JIT, interpreter fallback
        encode_add_imm(1, 0, 1, 0, 0),
        encode_b(-1), // 0x1008 -> 0x1004
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x1800;
    a64.pc = 0x1000;

    let stop = engine.run_jit(5);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");
    assert_eq!(a64.read_x(0), 2);
    // LDXR X2, [SP] reads from address 0x1800 (zeroed memory) -> X2 = 0.
    assert_eq!(
        a64.read_x(2),
        0,
        "LDXR result should be preserved across fallback resume"
    );
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.fallback_count.get(), 1);
    assert_eq!(stats.fallback_insns.get(), 1);
    assert_eq!(stats.unsupported_block_starts.get(), 1);
    assert_eq!(stats.unsupported_opcodes.total(), 1);
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
}

#[cfg(feature = "jit")]
#[test]
fn jit_vs_interp_mrs_msr_cpacr_block() {
    // Reproduce the L4Re entry block:
    //   ADRP x9, page       (sets x9 to a page address)
    //   ADD  x9, x9, #0x370
    //   MOV  sp, x9
    //   MRS  x8, CPACR_EL1  <- first system register access
    //   ORR  x8, x8, #0x300000
    //   MSR  CPACR_EL1, x8
    //   MOV  x19, x0
    //   RET                 (terminate block)
    //
    // We use a simpler block: MRS x0, CPACR_EL1; RET
    let code: Vec<u8> = [
        0xD538_1040u32, // MRS X0, CPACR_EL1
        0xD65F_03C0u32, // RET (X30)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();

    // -- Interpreter run --
    let mut engine_i = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    let mut sys_i = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    sys_i.ram.load_bytes(0x1000, &code);
    engine_i
        .install_test_aarch64_system_board(sys_i)
        .expect("install");
    {
        let a = engine_i
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("state");
        a.current_el = 2;
        a.spsel = true;
        a.sp_el2 = 0x1800;
        a.pc = 0x1000;
        a.x[30] = 0x1000; // RET target (loop back)
        a.cpacr_el1 = 0x0; // initial CPACR value
    }
    let stop_i = engine_i.run(2);
    assert_eq!(stop_i, crate::StopReason::Quantum);
    let a_i = engine_i
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    let x0_interp = a_i.read_x(0);

    // -- JIT run --
    let mut engine_j = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine_j.set_jit(true).unwrap();
    let mut sys_j = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    sys_j.ram.load_bytes(0x1000, &code);
    engine_j
        .install_test_aarch64_system_board(sys_j)
        .expect("install");
    {
        let a = engine_j
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("state");
        a.current_el = 2;
        a.spsel = true;
        a.sp_el2 = 0x1800;
        a.pc = 0x1000;
        a.x[30] = 0x1000;
        a.cpacr_el1 = 0x0;
    }
    let stop_j = engine_j.run_jit(2);
    assert_eq!(stop_j, crate::StopReason::Quantum);
    let a_j = engine_j
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    let x0_jit = a_j.read_x(0);

    assert_eq!(
        x0_interp, x0_jit,
        "MRS CPACR_EL1 should produce same result: interp={x0_interp:#x} jit={x0_jit:#x}"
    );
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_system_mode_el2_complex_ldst_runs_as_dynasm_code() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x4000));
    let bytes: Vec<u8> = [
        0xF841_8C24u32, // LDR X4, [X1, #24]!
        encode_b(-1),   // 0x1004 -> 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    sys_mem
        .ram
        .load_bytes(0x2018, &0x1122_3344_5566_7788u64.to_le_bytes());
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x1800;
    a64.pc = 0x1000;
    a64.write_x(1, 0x2000);

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");
    assert_eq!(a64.read_x(4), 0x1122_3344_5566_7788);
    assert_eq!(
        a64.read_x(1),
        0x2018,
        "pre-index writeback must survive dynasm fallback"
    );
    assert_eq!(a64.pc, 0x1000);

    // The stencil backend rejects pre/post-indexed addressing, but FS now
    // compiles with dynasm where it is built, through the interpreter's own
    // memory path, so the block runs compiled and the pre-index writeback
    // above comes from compiled code.
    let stats = engine.jit_perf_stats();
    assert_eq!(
        stats.fallback_count.get(),
        0,
        "complex addressing in System mode must compile with dynasm"
    );
    assert!(stats.blocks_executed.get() >= 1);
}
#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_config_is_forced_off_in_system_mode() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let effective = engine.effective_jit_runtime_config();
    assert!(
        !effective.trace_dispatch_enabled,
        "system mode must keep live trace dispatch disabled"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_guard_exit_retires_after_repeated_se_hits() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 1, 0, 0), // x0 += 1
        encode_cbnz(1, 3, 0),          // if x0 != 0, jump to 0x1010
        0xD503_201F,                   // padding at 0x1008
        0xD503_201F,                   // padding at 0x100c
        encode_b(-4),                  // 0x1010 -> 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_guard_test_trace(0x1000, 0x1010));

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 1);
    }

    // 16 x (2-instruction trace + 1-instruction block), then the
    // 2-instruction block and the 1-instruction block once more. (This was
    // `* 3 + 2` while `run_jit` ran the last block past the budget, #119.)
    let stop = engine.run_jit(u64::from(GUARD_MISS_THRESHOLD) * 3 + 3);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), u64::from(GUARD_MISS_THRESHOLD) + 2);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), u64::from(GUARD_MISS_THRESHOLD));
    assert_eq!(
        stats.trace_guard_exits.get(),
        u64::from(GUARD_MISS_THRESHOLD)
    );
    assert_eq!(stats.trace_retired.get(), 1);
    assert_eq!(stats.trace_cache_entries, 0);
    assert!(
        stats.blocks_executed.get() >= u64::from(GUARD_MISS_THRESHOLD) + 1,
        "block JIT should take over after trace retirement"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_executes_fused_subs_bne_fallthrough() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [
        encode_subs_imm(1, 0, 1, 0, 0),
        encode_b_cond(1, 3),
        encode_add_imm(1, 0, 1, 1, 1),
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_fused_subs_bne_trace(0x1000, 0x1010));

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 1);
        a64.write_x(1, 0);
    }

    let stop = engine.run_jit(3);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0);
    assert_eq!(a64.read_x(1), 1);
    assert_eq!(a64.pc, 0x100c);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(stats.trace_guard_exits.get(), 0);
    assert_eq!(stats.blocks_executed.get(), 0);
}

/// Regression test for the L4Re-style function prologue that crashed
/// at guest PC 0x4100475c with pre-index STP, post-index LDR, and
/// indirect BR.  Exercises the full FS-mode dynasm path.
#[cfg(feature = "jit-tiered")]
#[test]
fn jit_system_mode_fs_prologue_pre_post_index_block() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));

    // L4Re-style function prologue block:
    //   0x1000: STP X29, X30, [SP, #-32]!
    //   0x1004: MOV X29, SP  (ADD X29, SP, #0)
    //   0x1008: STR X19, [SP, #16]
    //   0x100c: MOV X19, X0  (ORR X19, XZR, X0)
    //   0x1010: LDR X1, [X19], #56  (post-index)
    //   0x1014: LDR X1, [X1, #0]
    //   0x1018: BR X1
    //   0x101c: NOP (padding)
    // BR target at 0x1020:
    //   0x1020: ADD X5, X5, #1
    //   0x1024: B 0x1020
    let code: Vec<u8> = [
        0xA9BE_7BFDu32,                // STP X29, X30, [SP, #-32]!
        0x9100_03FD,                   // MOV X29, SP
        0xF900_0BF3,                   // STR X19, [SP, #16]
        0xAA00_03F3,                   // MOV X19, X0
        0xF843_8661,                   // LDR X1, [X19], #56
        0xF940_0021,                   // LDR X1, [X1, #0]
        0xD61F_0020,                   // BR X1
        0xD503_201F,                   // NOP
        encode_add_imm(1, 0, 1, 5, 5), // ADD X5, X5, #1
        encode_b(-1),                  // B .-4
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    // mem[0x2000] = 0x3000 (pointer for first LDR)
    sys_mem
        .ram
        .load_bytes(0x2000, &0x0000_0000_0000_3000u64.to_le_bytes());
    // mem[0x3000] = 0x1020 (BR target, loaded by second LDR)
    sys_mem
        .ram
        .load_bytes(0x3000, &0x0000_0000_0000_1020u64.to_le_bytes());

    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;
    a64.write_x(0, 0x2000);
    a64.write_x(5, 0);
    a64.write_x(19, 0xAAAA);
    a64.write_x(29, 0xBBBB);
    a64.write_x(30, 0xCCCC);

    let stop = engine.run_jit(12);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");

    // SP = 0x8000 - 32 = 0x7FE0
    assert_eq!(a64.current_sp(), 0x7FE0, "SP after pre-index STP");
    // X29 = SP = 0x7FE0
    assert_eq!(a64.read_x(29), 0x7FE0, "X29 = SP after MOV");
    // X19 = 0x2000 + 56 = 0x2038 (post-index writeback)
    assert_eq!(a64.read_x(19), 0x2038, "X19 after post-index writeback");
    // X5 incremented by target loop
    assert!(a64.read_x(5) >= 1, "target block executed at least once");

    // As in `jit_system_mode_el2_complex_ldst_runs_as_dynasm_code`, the
    // pre-indexed STP is compiled by dynasm, not interpreted.
    let stats = engine.jit_perf_stats();
    assert_eq!(
        stats.fallback_count.get(),
        0,
        "pre/post-index prologue in System mode must compile with dynasm"
    );
    assert!(stats.blocks_executed.get() >= 1);
}

// -- JIT FS-mode device write test -----------------------------------------------

use std::sync::atomic::{AtomicU64, Ordering};

/// Mock device that records write count and last written value via atomics
/// so we can inspect them after the JIT run.
struct WriteCounterDevice {
    write_count: Arc<AtomicU64>,
    last_val: Arc<AtomicU64>,
}

impl WriteCounterDevice {
    fn new(write_count: Arc<AtomicU64>, last_val: Arc<AtomicU64>) -> Self {
        Self {
            write_count,
            last_val,
        }
    }
}

impl helm_devices::Device for WriteCounterDevice {
    fn read(&mut self, _offset: u64, _size: usize) -> u64 {
        0
    }
    fn write(&mut self, _offset: u64, _size: usize, val: u64) {
        self.write_count.fetch_add(1, Ordering::Relaxed);
        self.last_val.store(val, Ordering::Relaxed);
    }
    fn region_size(&self) -> u64 {
        0x1000
    }
}

/// Encode STR X(rt), [X(rn), #imm*8]  (64-bit unsigned offset).
fn encode_str_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b11111001_00u32 << 22) | (imm12 << 10) | (rn << 5) | rt
}

/// Encode MOVZ X(rd), #imm16, LSL #(hw*16).
fn encode_movz(rd: u32, imm16: u32, hw: u32) -> u32 {
    (0b110100101u32 << 23) | (hw << 21) | (imm16 << 5) | rd
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_fs_store_reaches_device() {
    // Device at PA 0x0800_0000 (outside RAM 0..0x10000).
    const DEVICE_BASE: u64 = 0x0800_0000;

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));

    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    // Code at PA 0x1000:
    //   MOVZ X0, #0x42            ; X0 = 0x42
    //   MOVZ X1, #0x0800, LSL#16  ; X1 = 0x0800_0000
    //   STR  X0, [X1, #0]         ; store 0x42 to device
    //   B    .-4                   ; loop back to STR
    let code: Vec<u8> = [
        encode_movz(0, 0x42, 0),    // MOVZ X0, #0x42
        encode_movz(1, 0x0800, 1),  // MOVZ X1, #0x0800_0000
        encode_str_x_uimm(0, 1, 0), // STR X0, [X1, #0]
        encode_b(-1),               // B .-4 (back to STR)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board with device");

    // Start at EL1, MMU off, identity mapped.
    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;

    // Run enough instructions for the block to compile and execute several times.
    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    let lv = last_val.load(Ordering::Relaxed);
    assert!(wc > 0, "device should receive at least one write, got {wc}");
    assert_eq!(lv, 0x42, "device should receive value 0x42, got {lv:#x}");
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_fs_store_reaches_device_el2() {
    // Same as above but at EL2, mimicking L4Re boot scenario.
    const DEVICE_BASE: u64 = 0x0900_0000; // PL011 UART address

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));

    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    // Code at PA 0x1000:
    //   MOVZ X0, #0x48            ; X0 = 'H'
    //   MOVZ X1, #0x0900, LSL#16  ; X1 = 0x0900_0000 (UART base)
    //   STRB W0, [X1, #0]         ; write char to UART data register (byte write)
    //   ADD  X0, X0, #1           ; next char
    //   B    .-8                   ; loop back to STRB
    fn encode_strb_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
        (0b00111001_00u32 << 22) | (imm12 << 10) | (rn << 5) | rt
    }
    let code: Vec<u8> = [
        encode_movz(0, 0x48, 0),       // MOVZ X0, #'H'
        encode_movz(1, 0x0900, 1),     // MOVZ X1, #0x0900_0000
        encode_strb_uimm(0, 1, 0),     // STRB W0, [X1, #0]
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_b(-2),                  // B .-8 (back to STRB)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board with device");

    // Start at EL2, MMU off (L4Re boot scenario).
    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x8000;
    a64.pc = 0x1000;

    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    let lv = last_val.load(Ordering::Relaxed);
    assert!(
        wc > 0,
        "EL2: device should receive at least one write, got {wc}"
    );
    assert!(
        lv >= 0x48,
        "EL2: device should receive ASCII value >= 'H', got {lv:#x}"
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_isb_terminates_block_for_mmu_refresh() {
    // Verify that ISB terminates a JIT block in FS mode so the MmuConfig
    // snapshot is refreshed after system register writes (e.g., MSR SCTLR).
    //
    // Sequence:
    //   MOVZ X0, #0x42
    //   ISB              ; should terminate the block
    //   MOVZ X1, #0x0800, LSL#16
    //   STR  X0, [X1]    ; store to device
    //   B    .-4          ; loop
    //
    // If ISB does NOT terminate the block, the MOVZ+ISB+MOVZ+STR would be
    // in one block and the MmuConfig wouldn't refresh. By checking that
    // the device receives writes, we confirm ISB caused a block break and
    // the dispatch context was rebuilt.
    const DEVICE_BASE: u64 = 0x0800_0000;

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));
    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    fn encode_isb() -> u32 {
        0xD5033FDF // ISB SY
    }

    let code: Vec<u8> = [
        encode_movz(0, 0x42, 0),    // MOVZ X0, #0x42
        encode_isb(),               // ISB
        encode_movz(1, 0x0800, 1),  // MOVZ X1, #0x0800_0000
        encode_str_x_uimm(0, 1, 0), // STR X0, [X1]
        encode_b(-2),               // B .-8 (back to STR)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;

    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    assert!(
        wc > 0,
        "device should receive writes after ISB block break, got {wc}"
    );

    // The block really was split at the ISB, and the compiled block count is
    // the evidence: the JIT compiled the MOVZ-only prefix, which can only
    // exist as its own block if the ISB terminated it. The block *starting*
    // at the ISB is not compiled, because the stencil backend has no ISB
    // template and System mode deliberately has no dynasm fallback, so it
    // runs interpreted -- hence >= 1 rather than the >= 2 this asserted
    // before that fallback was removed.
    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_compiled.get() >= 1,
        "ISB should split the block, leaving the MOVZ prefix compilable: got {}",
        stats.blocks_compiled.get()
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_l4re_lockstep_register_comparison() {
    let elf_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../..",
        "/assets/aarch64/boot/l4re/l4re_hello-2_arm_virt.elf"
    );
    if !std::path::Path::new(elf_path).exists() {
        return;
    }

    fn make_engine() -> HelmEngine<VirtualTiming> {
        let elf_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../..",
            "/assets/aarch64/boot/l4re/l4re_hello-2_arm_virt.elf"
        );
        let bp = crate::platform::arm_virt::arm_virt_boot_policy_from_override(Some(2)).unwrap();
        let built = crate::platform::arm_virt::build_loaded_arm_virt_system_auto_dtb(
            elf_path,
            None,
            None,
            128,
            1,
            crate::platform::arm_virt::ArmVirtGicVersion::V2,
            bp,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("load");
        let mut e = HelmEngine::new(
            Isa::AArch64,
            ExecMode::System,
            VirtualTiming::new(1.0),
            0,
            128 * 1024 * 1024,
        );
        e.install_built_system(built).unwrap();
        e
    }

    fn compare_at(n: u64) -> bool {
        let mut ej = make_engine();
        ej.set_jit(true).unwrap();
        ej.run_jit(n);
        let rj = ej.insns_retired;
        let mut ei = make_engine();
        ei.run(rj);
        let ai = ei.session.aarch64().and_then(Aarch64Core::state).unwrap();
        let aj = ej.session.aarch64().and_then(Aarch64Core::state).unwrap();
        ai.pc == aj.pc
            && ai.nzcv == aj.nzcv
            && ai.current_sp() == aj.current_sp()
            && (0..31).all(|i| ai.x[i] == aj.x[i])
    }

    let max = 20_000u64;
    if compare_at(max) {
        eprintln!("MATCH at {max}");
        return;
    }

    let (mut lo, mut hi) = (0u64, max);
    while hi - lo > 100 {
        let mid = (lo + hi) / 2;
        if compare_at(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
        eprintln!("bisect: [{lo}, {hi}]");
    }

    // Print details
    let mut ej = make_engine();
    ej.set_jit(true).unwrap();
    ej.run_jit(hi);
    let rj = ej.insns_retired;
    let mut ei = make_engine();
    ei.run(rj);
    let ai = ei.session.aarch64().and_then(Aarch64Core::state).unwrap();
    let aj = ej.session.aarch64().and_then(Aarch64Core::state).unwrap();
    eprintln!("First divergence at budget ~{hi} (retired={rj}):");
    eprintln!("  PC: i={:#x} j={:#x}", ai.pc, aj.pc);
    if ai.current_sp() != aj.current_sp() {
        eprintln!("  SP: i={:#x} j={:#x}", ai.current_sp(), aj.current_sp());
    }
    for r in 0..31 {
        if ai.x[r] != aj.x[r] {
            eprintln!("  X{r}: i={:#x} j={:#x}", ai.x[r], aj.x[r]);
        }
    }
    let stats = ej.jit_perf_stats();
    eprintln!(
        "  JIT: compiled={} fallbacks={}",
        stats.blocks_compiled.get(),
        stats.fallback_count.get()
    );
    for (op, cnt) in stats.unsupported_opcodes.snapshot() {
        eprintln!("    unsupported: {op} x{cnt}");
    }
}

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

// -- JIT FS memory path: compiled accesses must behave like interpreted ones ------

/// Everything a test needs to compare a JIT run with an interpreter run.
#[cfg(feature = "jit")]
struct FsMmuRun {
    engine: HelmEngine<VirtualTiming>,
}

#[cfg(feature = "jit")]
impl FsMmuRun {
    fn x(&self, n: u32) -> u64 {
        self.engine
            .session
            .aarch64()
            .and_then(|c| c.state_for_vcpu(0))
            .expect("aarch64 system cpu state")
            .read_x(n)
    }

    fn mem(&mut self, pa: u64) -> u64 {
        let board = self
            .engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .expect("system board");
        board
            .sys_mem
            .read(pa, 8, AccessType::Load)
            .expect("read guest memory")
    }
}

/// Page-table layout shared by the FS memory tests: a 39-bit VA space whose
/// first 2 MiB hangs off one L3 table. Returns the PA of the L3 entry for `va`.
#[cfg(feature = "jit")]
const FS_TEST_L3: u64 = 0x12000;

#[cfg(feature = "jit")]
fn fs_test_leaf(pa: u64) -> u64 {
    // AF | valid | page; AP[2:1] = 0 is read/write at EL1.
    (pa & !0xFFF) | (1 << 10) | 0x3
}

#[cfg(feature = "jit")]
fn fs_test_map(sys_mem: &mut HelmAddressSpace, va: u64, pa: u64) {
    sys_mem.ram.load_bytes(
        FS_TEST_L3 + ((va >> 12) & 0x1FF) * 8,
        &fs_test_leaf(pa).to_le_bytes(),
    );
}

/// Build a one-vCPU FS machine with the MMU on, the code identity-mapped at
/// 0x1000 and the test's own mappings installed by `setup`. The engine is
/// returned with PC at 0x1000 and not yet run, so a test can run it in steps.
#[cfg(feature = "jit")]
fn build_fs_mmu_engine(
    jit: bool,
    code: &[u32],
    setup: impl FnOnce(&mut HelmAddressSpace, &mut Aarch64ArchState),
) -> HelmEngine<VirtualTiming> {
    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x10_0000));
    // L1 -> L2 -> L3 for VA 0..2 MiB.
    sys_mem
        .ram
        .load_bytes(0x10000, &(0x11000u64 | 0x3).to_le_bytes());
    sys_mem
        .ram
        .load_bytes(0x11000, &(FS_TEST_L3 | 0x3).to_le_bytes());
    fs_test_map(&mut sys_mem, 0x1000, 0x1000);
    // The L3 table itself, so a guest store can edit its own mapping.
    fs_test_map(&mut sys_mem, FS_TEST_L3, FS_TEST_L3);
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x10_0000,
    );
    if jit {
        engine.set_jit(true).unwrap();
        // Hand a single instruction to the interpreter at a time, so that the
        // instructions around an uncompilable one still run as compiled code.
        engine.set_jit_runtime_config(JitRuntimeConfig {
            interp_fallback_batch_insns: 1,
            ..DEFAULT_RUNTIME_CONFIG
        });
    }
    let mut a64_init = Aarch64ArchState::new();
    setup(&mut sys_mem, &mut a64_init);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board");
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("aarch64 system cpu state");
        for i in 0..31u32 {
            a64.write_x(i, a64_init.read_x(i));
        }
        a64.current_el = 1;
        a64.spsel = true;
        a64.sp_el1 = 0x8000;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr0_el1 = 0x10000;
        a64.pc = 0x1000;
    }
    engine
}

/// Build the machine of [`build_fs_mmu_engine`] and run `code` either as
/// compiled code (`jit`) or through the interpreter.
#[cfg(feature = "jit")]
fn run_fs_mmu_guest(
    jit: bool,
    code: &[u32],
    budget: u64,
    setup: impl FnOnce(&mut HelmAddressSpace, &mut Aarch64ArchState),
) -> FsMmuRun {
    let mut engine = build_fs_mmu_engine(jit, code, setup);
    let stop = if jit {
        engine.run_jit(budget)
    } else {
        engine.run(budget)
    };
    assert_eq!(stop, crate::StopReason::Quantum);
    FsMmuRun { engine }
}

#[cfg(feature = "jit")]
fn encode_ldr_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    0xF940_0000 | (imm12 << 10) | (rn << 5) | rt
}

/// With dynasm as the only backend the memory instructions under test must
/// have been compiled, not interpreted through the fallback; only the
/// `interpreted_insns` the test deliberately leaves uncompilable may fall back.
#[cfg(feature = "jit")]
fn assert_ran_as_compiled_code(run: &FsMmuRun, interpreted_insns: u64) {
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

fn fs_load_words(m: &mut HelmAddressSpace, pa: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.ram.load_bytes(pa, &bytes);
}

#[cfg(feature = "jit")]
fn fs_a64(engine: &mut HelmEngine<VirtualTiming>) -> &mut Aarch64ArchState {
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 cpu state")
}

/// Instruction count of the cached block starting at `pc`; `page` is the
/// physical page number it was read from in FS mode, `None` in SE mode.
#[cfg(feature = "jit")]
fn jit_cached_block_insns(
    engine: &HelmEngine<VirtualTiming>,
    pc: u64,
    page: Option<u64>,
) -> Option<u32> {
    use helm_jit::cache::BlockKey;
    let key = match page {
        Some(page) => BlockKey::tagged(pc, page),
        None => BlockKey::from(pc),
    };
    engine
        .jit_cache
        .as_ref()
        .and_then(|cache| cache.lookup(key))
        .map(|block| block.insn_count)
}

/// Tier that compiled the cached block starting at `pc` (see
/// [`jit_cached_block_insns`] for `page`). Counts as one execution of it.
#[cfg(feature = "jit")]
fn jit_cached_block_tier(
    engine: &mut HelmEngine<VirtualTiming>,
    pc: u64,
    page: Option<u64>,
) -> Option<helm_jit::cache::JitTier> {
    use helm_jit::cache::BlockKey;
    let key = match page {
        Some(page) => BlockKey::tagged(pc, page),
        None => BlockKey::from(pc),
    };
    engine
        .jit_cache
        .as_mut()
        .and_then(|cache| cache.lookup_hot(key))
        .map(|hit| hit.tier)
}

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

// -- JIT FS dispatch: scheduling, interrupts and timed events between blocks ----

fn fs_board(engine: &mut HelmEngine<VirtualTiming>) -> &mut HelmBoard {
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::machine_mut)
        .expect("system board")
}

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
    const IMAGE: &[u8] = include_bytes!("../../tests/guest/workload_fs.bin");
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

const ADD_X0_X0_1: u32 = 0x9100_0400;
const B_BACK_ONE: u32 = 0x17FF_FFFF; // B .-4
const WFI: u32 = 0xD503_207F;

/// A GICv3 board with one EL1 vCPU per entry of `code`, powered on, each
/// running its own words from `0x1000 * (i + 1)`, with every PPI enabled and
/// IRQs masked so that only the pending bits and the counters change.
fn smp_engine(code: &[&[u32]]) -> HelmEngine<VirtualTiming> {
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
            code.len(),
            crate::platform::arm_virt::ArmVirtGicVersion::V3,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    engine
        .with_system_memory_mut(|sys| {
            for (i, words) in code.iter().enumerate() {
                fs_load_words(sys, 0x1000 * (i as u64 + 1), words);
            }
        })
        .expect("system memory");
    let board = fs_board(&mut engine);
    for (i, vcpu) in board.vcpus.iter_mut().enumerate() {
        vcpu.powered_on = true;
        vcpu.arch.current_el = 1;
        vcpu.arch.spsel = true;
        vcpu.arch.daif = 0xF;
        vcpu.arch.pc = 0x1000 * (i as u64 + 1);
    }
    let Some(HelmGic::V3(gic)) = &board.gic else {
        panic!("the board must have a GICv3");
    };
    for redist in &mut gic.lock().unwrap().redists {
        redist.sgi_ppi_enabled = !0;
    }
    engine
}

/// The interpreter, and the JIT where it is built.
fn smp_modes() -> Vec<bool> {
    if cfg!(feature = "jit") {
        vec![false, true]
    } else {
        vec![false]
    }
}

fn smp_run(engine: &mut HelmEngine<VirtualTiming>, jit: bool, insns: u64) {
    #[cfg(feature = "jit")]
    if jit {
        engine.set_jit(true).unwrap();
        assert_eq!(engine.run_jit(insns), crate::StopReason::Quantum);
        return;
    }
    let _ = jit;
    assert_eq!(engine.run(insns), crate::StopReason::Quantum);
}

fn vcpu_counter(engine: &mut HelmEngine<VirtualTiming>, i: usize) -> u64 {
    let vcpu = &fs_board(engine).vcpus[i];
    assert_eq!(
        vcpu.fs.tick, vcpu.arch.cntvct_el0,
        "vCPU {i}: tick and CNTVCT"
    );
    vcpu.arch.cntvct_el0
}

fn vcpu_timer_ppis(engine: &mut HelmEngine<VirtualTiming>, i: usize) -> u32 {
    let Some(HelmGic::V3(gic)) = &fs_board(engine).gic else {
        panic!("the board must have a GICv3");
    };
    let pending = gic.lock().unwrap().redists[i].sgi_ppi_pending;
    pending & ((1 << 26) | (1 << 27) | (1 << 30))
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

fn peek_u64(engine: &mut HelmEngine<VirtualTiming>, pa: u64) -> u64 {
    engine
        .with_system_memory_mut(|sys| sys.read(pa, 8, AccessType::Load))
        .expect("system memory")
        .expect("RAM read")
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

// ── Issue #10: FS dispatch context per block ─────────────────────────────

/// `ADD X0, X0, #1` `n` times, then `BR X5`. An indirect branch is never
/// chained, so every block returns to the dispatcher: one dispatch per block.
#[cfg(feature = "jit")]
fn fs_dispatch_per_block_loop(adds: usize) -> Vec<u32> {
    let mut code: Vec<u32> = (0..adds).map(|_| encode_add_imm(1, 0, 1, 0, 0)).collect();
    code.push(0xD61F_00A0); // BR X5
    code
}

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

/// `MSR DAIFSet, #2` / `MSR DAIFClr, #2`.
#[cfg(feature = "jit")]
const MSR_DAIFSET_2: u32 = 0xD503_42DF;
#[cfg(feature = "jit")]
const MSR_DAIFCLR_2: u32 = 0xD503_42FF;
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
        let mut run = |engine: &mut HelmEngine<VirtualTiming>, n: u64| {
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

// ── Issue #111 option 1: plain system-register accesses compiled in FS ───

#[cfg(feature = "jit")]
const MRS_DAIF_X1: u32 = 0xD53B_4221;
#[cfg(feature = "jit")]
const ERET: u32 = 0xD69F_03E0;

/// `(op1, CRn, CRm, op2)` of the registers the FS JIT compiles (op0 = 3).
#[cfg(feature = "jit")]
mod sr {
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
