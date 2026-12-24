use std::sync::Arc;

use helm_devices::{Device, NullCharBackend};
use helm_hw_pci::{Bdf, PciBus};
use helm_platform::aarch64::virt::{
    ARM_VIRT_GIC_IRQ_CAPACITY, FW_CFG_BASE, GICC_BASE, GICD_BASE, GICH_BASE, GICV_BASE,
    PCIE_ECAM_BASE, PCIE_MMIO_BASE, RAM_BASE, RTC_BASE, SECURE_UART_BASE, SMMU_BASE, UART_BASE,
};
use helm_platform::{BoardQuirk, PlatformQuirk, QuirkKey};

use super::*;
use crate::address_space::drain_pci_bus_remaps;
use crate::address_space::HelmAddressSpace;
use crate::fs::FsState;
use crate::session::{BuiltAarch64System, BuiltSystem, HelmGic, HelmVcpu};
use crate::FlatMem;
use helm_core::{AccessType, MemInterface};
use helm_hw_firmware::fw_cfg::{FW_CFG_NB_CPUS, FW_CFG_SIGNATURE};
use helm_hw_pci::{config::PciConfigSpace, PciEndpoint};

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

impl Device for MockBarDevice {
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
fn build_arm_virt_creates_devices() {
    let (sys_mem, devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    assert_eq!(devs.gicd_idx, 0);
    assert_eq!(devs.gicc_idx, 1);
    assert_eq!(devs.uart_idx, 2);
    assert_eq!(devs.fw_cfg_idx, 3);
    assert_eq!(devs.rtc_idx, Some(4));
    assert_eq!(devs.secure_uart_idx, None);
    assert_eq!(devs.smmu_idx, None);
    // GICD, GICC, UART, fw_cfg, RTC, PCI host, GICv2m frame, GICH, GICV.
    assert_eq!(sys_mem.devices.len(), 9);
    assert!(sys_mem.address_map.lookup(PCIE_ECAM_BASE).is_some());
}

#[test]
fn build_arm_virt_gicv2_uses_qemu_irq_capacity() {
    let (_sys_mem, _devs, _irqs, gic) = build_arm_virt_with_cpus(256, 2, Box::new(NullCharBackend));
    assert_eq!(gic.lock().unwrap().dist.num_irqs, ARM_VIRT_GIC_IRQ_CAPACITY);
}

// #128: the GICv2 board mapped only GICD and GICC, so a hypervisor reading
// GICH_VTR for its list-register count read nothing and gave up.
#[test]
fn gicv2_board_maps_the_hypervisor_and_virtual_cpu_interfaces() {
    let (mut sys_mem, _devs, _irqs, _gic) =
        build_arm_virt_with_cpus(256, 1, Box::new(NullCharBackend));
    let vtr = sys_mem
        .read(GICH_BASE + 0x04, 4, AccessType::Load)
        .expect("GICH is mapped");
    assert_eq!(vtr & 0x3F, 3, "GICH_VTR: four list registers");
    let iar = sys_mem
        .read(GICV_BASE + 0x0C, 4, AccessType::Load)
        .expect("GICV is mapped");
    assert_eq!(iar, 1023, "GICV_IAR with nothing pending");
}

// #128: each vCPU must see its own virtual interface's VIRQ output, so a
// list register written on CPU 1 interrupts CPU 1's guest and no other.
#[test]
fn gicv2_board_wires_each_vcpus_virq_line_to_its_own_virtual_interface() {
    let BuiltSystem::Aarch64(BuiltAarch64System { mut board }) =
        build_arm_virt_system(256, 2, ArmVirtGicVersion::V2, Box::new(NullCharBackend));
    let gic = match &board.gic {
        Some(HelmGic::V2(gic)) => Arc::clone(gic),
        _ => panic!("a GICv2 board"),
    };
    gic.lock().unwrap().set_active_cpu(1);
    for (offset, value) in [
        (0x00, 1),                                     // GICH_HCR.En
        (0x08, 1 | (0x1F << 27)),                      // VMCR: Grp0 on, PMR open
        (0x100, 27 | ((0xA0 >> 3) << 23) | (1 << 28)), // LR0: vINTID 27 pending
    ] {
        board
            .sys_mem
            .write(GICH_BASE + offset, 4, value, AccessType::Store)
            .unwrap();
    }
    let virq = |vcpu: &HelmVcpu| {
        vcpu.fs
            .gic_virq_line
            .as_ref()
            .expect("a GICv2 vCPU has a VIRQ line")
            .load(std::sync::atomic::Ordering::Acquire)
    };
    assert!(virq(&board.vcpus[1]));
    assert!(!virq(&board.vcpus[0]));
}

#[test]
fn gicv3_board_leaves_the_gicv2_virq_line_unwired() {
    let BuiltSystem::Aarch64(BuiltAarch64System { board }) =
        build_arm_virt_system(256, 1, ArmVirtGicVersion::V3, Box::new(NullCharBackend));
    assert!(board.vcpus[0].fs.gic_virq_line.is_none());
}

// #69: the maintenance interrupt never reached the GIC, so a hypervisor
// waiting on an underflow or EOI count never ran.
#[test]
fn maintenance_condition_sets_and_clears_ppi_25_in_the_redistributor() {
    const MAINTENANCE_BIT: u32 = 1 << 25;
    let (_sys_mem, _devs, _irqs, gic) = build_arm_virt_gicv3(256, 1, Box::new(NullCharBackend));
    let mut a64 = helm_arch::Aarch64ArchState::new();
    let mut fs = FsState::new();

    // ICH_HCR_EL2.{En, UIE} with no valid list register: underflow.
    a64.ich_hcr_el2 = 0b11;
    inject_timers_gicv3(&mut a64, &mut fs, &gic, 0);
    assert_ne!(
        gic.lock().unwrap().redists[0].sgi_ppi_pending & MAINTENANCE_BIT,
        0
    );

    a64.ich_hcr_el2 = 0;
    inject_timers_gicv3(&mut a64, &mut fs, &gic, 0);
    assert_eq!(
        gic.lock().unwrap().redists[0].sgi_ppi_pending & MAINTENANCE_BIT,
        0
    );
}

#[test]
fn build_arm_virt_gicv3_uses_qemu_irq_capacity() {
    let (_sys_mem, _devs, _irqs, gic) = build_arm_virt_gicv3(256, 2, Box::new(NullCharBackend));
    assert_eq!(gic.lock().unwrap().dist.num_irqs, ARM_VIRT_GIC_IRQ_CAPACITY);
}

#[test]
fn built_arm_virt_system_installs_live_smmu_mmio_device() {
    use helm_core::{AccessType, MemInterface};

    let built = build_arm_virt_system(256, 1, ArmVirtGicVersion::V3, Box::new(NullCharBackend));
    let BuiltSystem::Aarch64(BuiltAarch64System { mut board }) = built;

    assert!(board.devs.smmu_idx.is_some());
    assert_eq!(
        board.sys_mem.read(SMMU_BASE, 4, AccessType::Load).unwrap(),
        0x0000_0001
    );
}

#[test]
fn built_arm_virt_smmu_cmdq_uses_live_board_ram() {
    use helm_core::{AccessType, MemInterface};

    const CMDQ_BASE_ADDR: u64 = RAM_BASE + 0x2000;
    let built = build_arm_virt_system(256, 1, ArmVirtGicVersion::V3, Box::new(NullCharBackend));
    let BuiltSystem::Aarch64(BuiltAarch64System { mut board }) = built;

    board
        .sys_mem
        .ram
        .load_bytes(CMDQ_BASE_ADDR, &0x46u64.to_le_bytes());
    board
        .sys_mem
        .ram
        .load_bytes(CMDQ_BASE_ADDR + 8, &0u64.to_le_bytes());

    board
        .sys_mem
        .write(SMMU_BASE + 0x20, 4, 0x7, AccessType::Store)
        .unwrap();
    board
        .sys_mem
        .write(
            SMMU_BASE + 0x90,
            4,
            (CMDQ_BASE_ADDR & 0xFFFF_FFFF) | 2,
            AccessType::Store,
        )
        .unwrap();
    board
        .sys_mem
        .write(SMMU_BASE + 0x94, 4, CMDQ_BASE_ADDR >> 32, AccessType::Store)
        .unwrap();
    board
        .sys_mem
        .write(SMMU_BASE + 0x98, 4, 1, AccessType::Store)
        .unwrap();

    assert_eq!(
        board
            .sys_mem
            .read(SMMU_BASE + 0x9C, 4, AccessType::Load)
            .unwrap(),
        1
    );
}

#[test]
fn uart_at_correct_address() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    use helm_core::{AccessType, MemInterface};
    // UARTFR at offset 0x18 — TXFE and RXFE should be set on reset
    let val = sys_mem.read(UART_BASE + 0x18, 4, AccessType::Load).unwrap();
    assert_ne!(val & 0x90, 0);
}

#[test]
fn rtc_at_correct_address() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    use helm_core::{AccessType, MemInterface};
    let val = sys_mem.read(RTC_BASE + 0xFE0, 4, AccessType::Load).unwrap();
    assert_eq!(val, 0x31);
}

#[test]
fn platform_quirk_can_disable_rtc_installation() {
    let mut quirks = default_arm_virt_quirks();
    quirks.disable(QuirkKey::Platform(PlatformQuirk::ArmVirtPl031Rtc));

    let (sys_mem, devs, _irqs, _gic) =
        build_arm_virt_with_cpus_and_quirks(256, 1, Box::new(NullCharBackend), &quirks);

    assert_eq!(devs.rtc_idx, None);
    assert_eq!(devs.fw_cfg_idx, 3);
    assert_eq!(devs.secure_uart_idx, None);
    // GICD, GICC, UART, fw_cfg, PCI host, GICv2m frame, GICH, GICV.
    assert_eq!(sys_mem.devices.len(), 8);
    assert!(sys_mem.address_map.lookup(PCIE_ECAM_BASE).is_some());
}

#[test]
fn platform_quirk_can_enable_second_uart_installation() {
    let mut quirks = default_arm_virt_quirks();
    quirks.enable(QuirkKey::Platform(PlatformQuirk::ArmVirtSecondPl011Uart));

    let (mut sys_mem, devs, _irqs, _gic) =
        build_arm_virt_with_cpus_and_quirks(256, 1, Box::new(NullCharBackend), &quirks);

    assert!(devs.secure_uart_idx.is_some());
    assert!(sys_mem.address_map.lookup(SECURE_UART_BASE).is_some());
    let val = sys_mem
        .read(SECURE_UART_BASE + 0x18, 4, AccessType::Load)
        .unwrap();
    assert_ne!(val & 0x90, 0);
}

#[test]
fn board_quirk_controls_psci_via_engine_boot_flag() {
    let mut quirks = default_arm_virt_quirks();
    quirks.disable(QuirkKey::Board(BoardQuirk::PsciViaEngine));

    let (cpu, _fs) = build_boot_vcpu(1, 0x1000, 0x2000, 1, 256, ArmVirtGicVersion::V2, &quirks);

    assert_eq!(cpu.pc, 0x1000);
    assert_eq!(cpu.x[0], 0x2000);
    assert_eq!(cpu.mpidr_el1, 0x8000_0001);
    assert!(!cpu.psci_via_engine);
}

#[test]
fn build_boot_vcpu_can_start_at_el2() {
    let quirks = default_arm_virt_quirks();

    let (cpu, _fs) = build_boot_vcpu(
        0,
        0x4100_0000,
        0x4240_0000,
        2,
        512,
        ArmVirtGicVersion::V2,
        &quirks,
    );

    assert_eq!(cpu.current_el, 2);
    assert_eq!(cpu.pc, 0x4100_0000);
    assert_eq!(cpu.x[0], 0x4240_0000);
    assert_ne!(cpu.sp_el2, 0);
    assert_ne!(cpu.tpidrro_el0, 0);
    assert_eq!(cpu.tpidrro_el0 - cpu.sp_el2, 0x1000);
    assert_eq!((cpu.id_aa64pfr0_el1 >> 8) & 0xF, 1);
}

#[test]
fn build_boot_vcpu_can_start_at_el3() {
    let quirks = default_arm_virt_quirks();

    let (cpu, _fs) = build_boot_vcpu(
        0,
        0x4300_0000,
        0x4240_0000,
        3,
        512,
        ArmVirtGicVersion::V2,
        &quirks,
    );

    assert_eq!(cpu.current_el, 3);
    assert_eq!(cpu.pc, 0x4300_0000);
    assert_eq!(cpu.x[0], 0x4240_0000);
    assert_ne!(cpu.sp_el3, 0);
    assert_eq!((cpu.id_aa64pfr0_el1 >> 8) & 0xF, 1);
    assert_eq!((cpu.id_aa64pfr0_el1 >> 12) & 0xF, 1);
}

#[test]
fn boot_policy_override_accepts_supported_levels() {
    assert_eq!(
        arm_virt_boot_policy_from_override(None).unwrap(),
        ArmVirtBootPolicy::ImageDefault
    );
    assert_eq!(
        arm_virt_boot_policy_from_override(Some(1)).unwrap(),
        ArmVirtBootPolicy::El1
    );
    assert_eq!(
        arm_virt_boot_policy_from_override(Some(2)).unwrap(),
        ArmVirtBootPolicy::El2
    );
    assert_eq!(
        arm_virt_boot_policy_from_override(Some(3)).unwrap(),
        ArmVirtBootPolicy::El3
    );
}

#[test]
fn boot_policy_override_rejects_unsupported_levels() {
    assert!(arm_virt_boot_policy_from_override(Some(0)).is_err());
    assert!(arm_virt_boot_policy_from_override(Some(4)).is_err());
}

#[test]
fn built_arm_virt_can_host_pci_ecam_and_bar_remap() {
    const BAR0_BASE: u64 = PCIE_MMIO_BASE;
    const NEW_BAR0_BASE: u64 = PCIE_MMIO_BASE + 0x10000;

    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    let endpoint =
        TestPciEndpoint::new(0x1AF4, 0x1001, 0x010000).with_bar0(BAR0_BASE as u32, 0x1000);
    let pci_idx = sys_mem
        .devices
        .iter()
        .position(|dev| (&**dev as &dyn std::any::Any).is::<PciBus>())
        .expect("default arm-virt PCI bus should be installed");
    sys_mem
        .with_device_mut::<PciBus, _>(pci_idx, |bus| {
            bus.attach_endpoint(Bdf::new(0, 1, 0), Box::new(endpoint))
                .unwrap();
        })
        .expect("default PCI bus should be mutable");

    let bar_idx = install_arm_virt_pci_bar_device(
        &mut sys_mem,
        Bdf::new(0, 1, 0),
        0,
        BAR0_BASE,
        0,
        Box::new(MockBarDevice::new()),
    )
    .expect("bar device should install");

    let ecam_bar0 = PCIE_ECAM_BASE + (1u64 << 15) + 0x10;
    sys_mem
        .write(ecam_bar0, 4, NEW_BAR0_BASE, AccessType::Store)
        .unwrap();

    let result = drain_pci_bus_remaps(&mut sys_mem, pci_idx);
    assert_eq!(result.drained, 1);
    assert_eq!(result.applied, 1);
    assert!(sys_mem.address_map.lookup(BAR0_BASE).is_none());
    assert!(sys_mem.address_map.lookup(NEW_BAR0_BASE).is_some());

    sys_mem
        .write(NEW_BAR0_BASE + 0x20, 4, 0x5A, AccessType::Store)
        .unwrap();
    let bar_dev = sys_mem.device_as_mut::<MockBarDevice>(bar_idx).unwrap();
    assert_eq!(bar_dev.last_write_offset, 0x20);
    assert_eq!(bar_dev.last_write_val, 0x5A);
}

#[test]
fn arm_virt_helper_installs_pci_ram_bar() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_ram_bar(
        &mut sys_mem,
        0,
        1,
        0,
        0xCAFE,
        0x0001,
        0xFF0000,
        PCIE_MMIO_BASE,
        0x1000,
    )
    .expect("pci ram bar helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (1u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x0001_CAFE);
    assert!(sys_mem.address_map.lookup(PCIE_MMIO_BASE).is_some());
}

#[test]
fn arm_virt_pci_ram_bar_requires_live_pci_bus() {
    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(RAM_BASE, 0x1000));

    let err = install_arm_virt_pci_ram_bar(
        &mut sys_mem,
        0,
        1,
        0,
        0xCAFE,
        0x0001,
        0xFF0000,
        PCIE_MMIO_BASE,
        0x1000,
    )
    .unwrap_err();

    assert_eq!(err, ArmVirtPciInstallError::NoLivePciBus);
}

#[test]
fn arm_virt_helper_installs_standard_pci_virtio_rng() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_virtio_rng(&mut sys_mem, 0, 3, 0, PCIE_MMIO_BASE + 0x3000, 0x1234_5678)
        .expect("virtio rng helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (3u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1044_1AF4);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x3000)
        .is_some());
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x4000)
        .is_some());
}

#[test]
fn arm_virt_helper_installs_mmio_rng_transport() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_virtio_rng_mmio(
        &mut sys_mem,
        0,
        2,
        0,
        0xCAFE,
        0x1004,
        0xFF0000,
        PCIE_MMIO_BASE + 0x1000,
        0x1234_5678,
    )
    .expect("virtio rng mmio helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (2u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1004_CAFE);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x1000)
        .is_some());
}

#[test]
fn arm_virt_helper_installs_standard_pci_virtio_blk() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_virtio_blk(&mut sys_mem, 0, 4, 0, PCIE_MMIO_BASE + 0x5000, 4096, false)
        .expect("virtio blk helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (4u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1042_1AF4);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x5000)
        .is_some());
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x6000)
        .is_some());
}

/// Without an MSI controller a Linux guest cannot take interrupts from any
/// virtio-pci function: the transport is MSI-X only and neither GIC model
/// has an ITS (#192). The PCI bus therefore comes with a GICv2m frame whose
/// MSI_TYPER matches the SPI window the device tree advertises.
#[test]
fn arm_virt_pci_bus_comes_with_a_readable_gicv2m_frame() {
    use helm_platform::aarch64::virt::{GICV2M_BASE, GICV2M_SPI_BASE, GICV2M_SPI_COUNT};
    for gicv3 in [false, true] {
        let (mut sys_mem, ..) = if gicv3 {
            let (m, d, i, _g) = build_arm_virt_gicv3(256, 1, Box::new(NullCharBackend));
            (m, d, i)
        } else {
            let (m, d, i, _g) = build_arm_virt(256, Box::new(NullCharBackend));
            (m, d, i)
        };
        let typer = sys_mem
            .read(GICV2M_BASE + 0x8, 4, AccessType::Load)
            .unwrap();
        assert_eq!(
            typer,
            u64::from((GICV2M_SPI_BASE << 16) | GICV2M_SPI_COUNT),
            "gicv3={gicv3}"
        );
        assert_eq!(
            sys_mem
                .read(GICV2M_BASE + 0xFCC, 4, AccessType::Load)
                .unwrap(),
            0
        );
    }
}

#[test]
fn arm_virt_helper_installs_standard_pci_virtio_9p() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    let share = std::env::temp_dir().join(format!("helm-p9-install-{}", std::process::id()));
    std::fs::create_dir_all(&share).unwrap();

    let res = install_arm_virt_pci_virtio_9p(
        &mut sys_mem,
        0,
        6,
        0,
        PCIE_MMIO_BASE + 0xA000,
        &share,
        "host0",
        false,
    );
    let missing = install_arm_virt_pci_virtio_9p(
        &mut sys_mem,
        0,
        7,
        0,
        PCIE_MMIO_BASE + 0xC000,
        &share.join("missing"),
        "host0",
        false,
    );
    std::fs::remove_dir_all(&share).unwrap();
    res.expect("virtio 9p helper should install");
    assert!(missing.is_err(), "a missing share root must be refused");

    // Modern virtio-pci device ID 0x1040 + 9.
    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (6u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1049_1AF4);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0xA000)
        .is_some());
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0xB000)
        .is_some());
}

#[test]
fn arm_virt_helper_installs_standard_pci_virtio_net() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_virtio_net(
        &mut sys_mem,
        0,
        5,
        0,
        PCIE_MMIO_BASE + 0x8000,
        [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
    )
    .expect("virtio net helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (5u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1041_1AF4);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x8000)
        .is_some());
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0x9000)
        .is_some());
}

#[test]
fn arm_virt_console_helper_rejects_unknown_backend() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    let err = install_arm_virt_pci_virtio_console(
        &mut sys_mem,
        0,
        6,
        0,
        PCIE_MMIO_BASE + 0xB000,
        "bogus",
        132,
        50,
    )
    .unwrap_err();

    assert_eq!(
        err,
        ArmVirtPciInstallError::InvalidConsoleBackend {
            backend: "bogus".to_string()
        }
    );
}

#[test]
fn arm_virt_helper_installs_standard_pci_virtio_console() {
    let (mut sys_mem, _devs, _irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    install_arm_virt_pci_virtio_console(
        &mut sys_mem,
        0,
        6,
        0,
        PCIE_MMIO_BASE + 0xB000,
        "null",
        132,
        50,
    )
    .expect("virtio console helper should install");

    let vendor_device = sys_mem
        .read(PCIE_ECAM_BASE + (6u64 << 15), 4, AccessType::Load)
        .unwrap() as u32;
    assert_eq!(vendor_device, 0x1043_1AF4);
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0xB000)
        .is_some());
    assert!(sys_mem
        .address_map
        .lookup(PCIE_MMIO_BASE + 0xC000)
        .is_some());
}

#[test]
fn build_arm_virt_installs_fw_cfg_mmio_device() {
    let (mut sys_mem, devs, _irqs, _gic) =
        build_arm_virt_with_cpus(256, 4, Box::new(NullCharBackend));

    assert!(devs.fw_cfg_idx < sys_mem.devices.len());
    sys_mem
        .write(
            FW_CFG_BASE + 0x08,
            2,
            u64::from(FW_CFG_SIGNATURE),
            AccessType::Store,
        )
        .unwrap();
    assert_eq!(
        sys_mem.read(FW_CFG_BASE, 4, AccessType::Load).unwrap(),
        0x5145_4D55
    );

    // The selector register is big-endian per the QEMU fw_cfg spec (the
    // device byte-swaps it), so a selector has to be written swapped --
    // see the `select()` helper in hw/helm-hw-firmware/src/fw_cfg.rs.
    // FW_CFG_SIGNATURE is 0x0000 and so survives unswapped, which is why
    // only this second selection was reading back a nonexistent entry.
    sys_mem
        .write(
            FW_CFG_BASE + 0x08,
            2,
            u64::from(FW_CFG_NB_CPUS.swap_bytes()),
            AccessType::Store,
        )
        .unwrap();
    // FW_CFG_NB_CPUS is stored little-endian while `read_data` composes
    // multi-byte reads big-endian, so a direct 4-byte read comes back
    // byte-reversed — same rationale as the sibling assertion in
    // `hw/helm-hw-firmware/src/fw_cfg.rs`.
    assert_eq!(
        sys_mem.read(FW_CFG_BASE, 4, AccessType::Load).unwrap(),
        4u64 << 24
    );
}

#[test]
fn auto_dtb_boot_path_builds_valid_fdt_for_loaded_kernel() {
    let tmp_path = std::env::temp_dir().join(format!(
        "helm-ng-arm-virt-auto-dtb-{}-{}.bin",
        std::process::id(),
        std::thread::current().name().unwrap_or("unnamed")
    ));

    let mut elf = vec![0u8; 0x2000];
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2;
    elf[5] = 1;
    elf[6] = 1;
    elf[16..18].copy_from_slice(&2u16.to_le_bytes());
    elf[18..20].copy_from_slice(&183u16.to_le_bytes());
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&0x4100_0000u64.to_le_bytes());
    elf[32..40].copy_from_slice(&64u64.to_le_bytes());
    elf[52..54].copy_from_slice(&64u16.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    let ph = 64usize;
    elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
    elf[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes());
    elf[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    elf[ph + 16..ph + 24].copy_from_slice(&0x4100_0000u64.to_le_bytes());
    elf[ph + 24..ph + 32].copy_from_slice(&0x4100_0000u64.to_le_bytes());
    elf[ph + 32..ph + 40].copy_from_slice(&4u64.to_le_bytes());
    elf[ph + 40..ph + 48].copy_from_slice(&0x1000u64.to_le_bytes());
    elf[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    elf[0x1000..0x1004].copy_from_slice(&0xD503_201Fu32.to_le_bytes());
    std::fs::write(&tmp_path, &elf).unwrap();

    let built = build_loaded_arm_virt_system_auto_dtb(
        tmp_path.to_str().unwrap(),
        None,
        Some("console=ttyAMA0"),
        512,
        2,
        ArmVirtGicVersion::V3,
        ArmVirtBootPolicy::El1,
        Box::new(NullCharBackend),
    )
    .unwrap();

    let BuiltSystem::Aarch64(BuiltAarch64System { mut board }) = built;
    assert_eq!(board.vcpus.len(), 2);
    assert_eq!(board.vcpus[0].arch.x[0], board.vcpus[1].arch.x[0]);
    let dtb_addr = board.vcpus[0].arch.x[0];
    assert_ne!(dtb_addr, 0);
    assert_eq!(
        board
            .sys_mem
            .read(dtb_addr, 4, AccessType::Load)
            .expect("DTB header should be readable"),
        u64::from(u32::from_be_bytes(0xD00D_FEEDu32.to_ne_bytes()))
    );
    let mut dtb = vec![0u8; 0x4000];
    board
        .sys_mem
        .read_bytes(dtb_addr, &mut dtb)
        .expect("DTB bytes should be readable");
    let as_text = String::from_utf8_lossy(&dtb);
    assert!(as_text.contains("qemu,fw-cfg-mmio"));
    assert!(as_text.contains("cfi-flash"));
    assert!(as_text.contains("pci-host-ecam-generic"));
    assert!(as_text.contains("arm,pl061"));
    assert!(as_text.contains("gpio-poweroff"));
    assert!(as_text.contains("gpio-restart"));
    assert!(as_text.contains(&format!("pl011@{SECURE_UART_BASE:x}")));

    let _ = std::fs::remove_file(tmp_path);
}

#[test]
fn uart_irq_out_is_wired_to_gic() {
    // Confirm that the PL011's irq_out is connected; a TX write must NOT
    // produce the "unconnected pin" warning. Instead it should call the
    // GicSink, which asserts/deasserts INTID 33 on the shared GicState.
    use helm_core::{AccessType, MemInterface};
    let (mut sys_mem, devs, irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    // Enable GICD + GICC + unmask UART SPI 1 (INTID 33)
    sys_mem.write(GICD_BASE, 4, 1, AccessType::Store).unwrap();
    sys_mem
        .write(GICD_BASE + 0x104, 4, 0x2, AccessType::Store)
        .unwrap(); // ISENABLER1 bit1=INTID33
    sys_mem.write(GICC_BASE, 4, 1, AccessType::Store).unwrap();
    sys_mem
        .write(GICC_BASE + 0x4, 4, 0xFF, AccessType::Store)
        .unwrap(); // PMR=all
                   // Enable UART TX interrupt in IMSC
    sys_mem
        .write(UART_BASE + 0x38, 4, 1 << 5, AccessType::Store)
        .unwrap(); // UARTIMSC (0x038, per the PL011 TRM; #121) TX bit
                   // Write a byte to UART DR — triggers ris|=INT_TX -> update_irq -> assert
    sys_mem
        .write(UART_BASE, 4, b'A' as u64, AccessType::Store)
        .unwrap();
    // GIC irq_line should now be raised
    use std::sync::atomic::Ordering;
    assert!(
        irqs[0].load(Ordering::Relaxed),
        "UART TX interrupt must propagate through GicSink -> GIC -> irq_line"
    );
    let _ = devs.uart_idx;
}

#[test]
fn gic_irq_line_not_raised_on_reset() {
    use std::sync::atomic::Ordering;
    let (_sys_mem, _devs, irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));
    assert!(
        !irqs[0].load(Ordering::Relaxed),
        "IRQ line should be low on reset"
    );
}

#[test]
fn gic_irq_line_raised_when_enabled_and_pending() {
    use helm_core::{AccessType, MemInterface};
    use std::sync::atomic::Ordering;
    let (mut sys_mem, devs, irqs, _gic) = build_arm_virt(256, Box::new(NullCharBackend));

    // Enable GICD (GICD_CTLR = 1)
    sys_mem.write(GICD_BASE, 4, 1, AccessType::Store).unwrap();
    // Enable IRQ 32 (GICD_ISENABLER1 bit 0)
    sys_mem
        .write(GICD_BASE + 0x104, 4, 0x1, AccessType::Store)
        .unwrap();
    // Set pending IRQ 32 (GICD_ISPENDR1 bit 0)
    sys_mem
        .write(GICD_BASE + 0x204, 4, 0x1, AccessType::Store)
        .unwrap();
    // Enable GICC (GICC_CTLR = 1)
    sys_mem.write(GICC_BASE, 4, 1, AccessType::Store).unwrap();
    // Set GICC PMR = 0xFF (allow all)
    sys_mem
        .write(GICC_BASE + 0x4, 4, 0xFF, AccessType::Store)
        .unwrap();

    assert!(irqs[0].load(Ordering::Relaxed), "IRQ line should be raised");

    // ACK via GICC_IAR
    let iar = sys_mem.read(GICC_BASE + 0xC, 4, AccessType::Load).unwrap();
    assert_eq!(iar, 32, "IAR should return IRQ 32");
    assert!(
        !irqs[0].load(Ordering::Relaxed),
        "IRQ line should drop after ACK"
    );

    // EOI
    sys_mem
        .write(GICC_BASE + 0x10, 4, 32, AccessType::Store)
        .unwrap();
    let _ = devs.gicc_idx; // suppress unused warning
}
