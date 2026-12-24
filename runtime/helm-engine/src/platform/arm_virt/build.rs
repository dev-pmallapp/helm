//! Board construction and boot setup for the ARM virt platform.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use helm_arch::Aarch64ArchState;
use helm_devices::{CharBackend, NullCharBackend};
use helm_hw_char::Pl011;
use helm_hw_firmware::FwCfgMmio;
use helm_hw_intc::build_gicv2_mp;
use helm_hw_intc::{Gicv2CpuInterface, Gicv2HypInterface, Gicv2VirtCpuInterface};
use helm_hw_rtc::Pl031;
use helm_platform::aarch64::virt::{
    ArmVirtPlatform, ARM_VIRT_GIC_IRQ_CAPACITY, FW_CFG_BASE, GICC_BASE, GICD_BASE, GICH_BASE,
    GICR_BASE, GICR_STRIDE, GICV_BASE, RAM_BASE, RTC_BASE, RTC_IRQ, SECURE_UART_BASE,
    SECURE_UART_IRQ, UART_BASE, UART_IRQ,
};
use helm_platform::{BoardQuirk, Platform, PlatformQuirk, QuirkKey, QuirkSet};

use super::*;
use crate::address_space::HelmAddressSpace;
use crate::fs::FsState;
use crate::loader::{load_arm64_kernel, load_arm64_kernel_with_dtb_bytes};
use crate::platform::arm_virt_dtb::build_baseline_arm_virt_dtb;
use crate::session::{BuiltAarch64System, BuiltSystem, HelmGic, HelmVcpu};
use crate::FlatMem;

pub(crate) fn default_arm_virt_quirks() -> QuirkSet {
    ArmVirtPlatform.build_plan().default_quirks()
}

pub(super) fn build_arm_virt_with_cpus_and_quirks(
    mem_mib: usize,
    num_cpus: usize,
    uart_backend: Box<dyn CharBackend>,
    quirks: &QuirkSet,
) -> (
    HelmAddressSpace,
    ArmVirtDevices,
    Vec<Arc<AtomicBool>>,
    Arc<std::sync::Mutex<helm_hw_intc::GicSharedState>>,
) {
    let ram = FlatMem::new(RAM_BASE, mem_mib * 1024 * 1024);
    let mut sys_mem = HelmAddressSpace::new(ram);

    // GICv2: distributor + CPU interface share state; irq_line goes to the CPU,
    // gic_state allows the step loop to assert device/timer IRQs.
    let (gicd, _giccs, irq_lines, gic_state) = build_gicv2_mp(ARM_VIRT_GIC_IRQ_CAPACITY, num_cpus);
    let gicc = Gicv2CpuInterface::from_banked_shared(Arc::clone(&gic_state));
    let gicd_idx = sys_mem.add_device(GICD_BASE, Box::new(gicd));
    let gicc_idx = sys_mem.add_device(GICC_BASE, Box::new(gicc));

    // PL011 UART — wire its interrupt using the platform build plan so the
    // fixed routing contract lives in helm-platform rather than here.
    let mut uart = Pl011::new(uart_backend);
    {
        use helm_devices::WireId;
        use helm_hw_intc::GicSink;
        let sink = std::sync::Arc::new(GicSink::new(Arc::clone(&gic_state), UART_IRQ));
        uart.irq_out.wire(WireId::from(UART_IRQ), sink);
    }
    let uart_idx = sys_mem.add_device(UART_BASE, Box::new(uart));
    let fw_cfg_idx = sys_mem.add_device(FW_CFG_BASE, Box::new(FwCfgMmio::new(num_cpus)));

    let rtc_idx = if quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtPl031Rtc)) {
        let mut rtc = Pl031::new(0);
        {
            use helm_devices::WireId;
            use helm_hw_intc::GicSink;
            let sink = std::sync::Arc::new(GicSink::new(Arc::clone(&gic_state), RTC_IRQ));
            rtc.irq_out.wire(WireId::from(RTC_IRQ), sink);
        }
        Some(sys_mem.add_device(RTC_BASE, Box::new(rtc)))
    } else {
        None
    };

    let secure_uart_idx = if quirks
        .contains(QuirkKey::Platform(PlatformQuirk::ArmVirtSecondPl011Uart))
    {
        let mut uart1 = Pl011::new(Box::new(NullCharBackend));
        {
            use helm_devices::WireId;
            use helm_hw_intc::GicSink;
            let sink = std::sync::Arc::new(GicSink::new(Arc::clone(&gic_state), SECURE_UART_IRQ));
            uart1.irq_out.wire(WireId::from(SECURE_UART_IRQ), sink);
        }
        Some(sys_mem.add_device(SECURE_UART_BASE, Box::new(uart1)))
    } else {
        None
    };

    install_default_arm_virt_pci_bus(&mut sys_mem);

    // The virtualization extensions, as on GIC-400 and QEMU's virt (#128).
    sys_mem.add_device(
        GICH_BASE,
        Box::new(Gicv2HypInterface::from_banked_shared(Arc::clone(
            &gic_state,
        ))),
    );
    sys_mem.add_device(
        GICV_BASE,
        Box::new(Gicv2VirtCpuInterface::from_banked_shared(Arc::clone(
            &gic_state,
        ))),
    );

    let devs = ArmVirtDevices {
        gicd_idx,
        gicc_idx,
        uart_idx,
        fw_cfg_idx,
        rtc_idx,
        secure_uart_idx,
        smmu_idx: None,
    };
    (sys_mem, devs, irq_lines, gic_state)
}

pub(super) fn build_arm_virt_gicv3_with_quirks(
    mem_mib: usize,
    num_cpus: usize,
    uart_backend: Box<dyn CharBackend>,
    quirks: &QuirkSet,
) -> (
    HelmAddressSpace,
    ArmVirtDevices,
    Vec<Arc<AtomicBool>>,
    Arc<std::sync::Mutex<helm_hw_intc::GicV3SharedState>>,
) {
    let ram = FlatMem::new(RAM_BASE, mem_mib * 1024 * 1024);
    let mut sys_mem = HelmAddressSpace::new(ram);

    // Build GICv3 with MPIDR-derived affinities: Aff0 = cpu_idx
    let affinities: Vec<u64> = (0..num_cpus).map(|i| i as u64).collect();
    let (gicd, gicrs, irq_lines, gicv3_state) =
        helm_hw_intc::build_gicv3_mp(ARM_VIRT_GIC_IRQ_CAPACITY, num_cpus, &affinities);

    let gicd_idx = sys_mem.add_device(GICD_BASE, Box::new(gicd));
    // Map redistributors contiguously starting at GICR_BASE
    let mut first_gicr_idx = 0;
    for (i, gicr) in gicrs.into_iter().enumerate() {
        let idx = sys_mem.add_device(GICR_BASE + (i as u64) * GICR_STRIDE, Box::new(gicr));
        if i == 0 {
            first_gicr_idx = idx;
        }
    }

    // PL011 UART — wire interrupt to GICv3 via GicV3Sink
    let mut uart = Pl011::new(uart_backend);
    {
        use helm_devices::WireId;
        use helm_hw_intc::GicV3Sink;
        let sink = std::sync::Arc::new(GicV3Sink::new(Arc::clone(&gicv3_state), UART_IRQ));
        uart.irq_out.wire(WireId::from(UART_IRQ), sink);
    }
    let uart_idx = sys_mem.add_device(UART_BASE, Box::new(uart));
    let fw_cfg_idx = sys_mem.add_device(FW_CFG_BASE, Box::new(FwCfgMmio::new(num_cpus)));

    let rtc_idx = if quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtPl031Rtc)) {
        let mut rtc = Pl031::new(0);
        {
            use helm_devices::WireId;
            use helm_hw_intc::GicV3Sink;
            let sink = std::sync::Arc::new(GicV3Sink::new(Arc::clone(&gicv3_state), RTC_IRQ));
            rtc.irq_out.wire(WireId::from(RTC_IRQ), sink);
        }
        Some(sys_mem.add_device(RTC_BASE, Box::new(rtc)))
    } else {
        None
    };

    let secure_uart_idx =
        if quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtSecondPl011Uart)) {
            let mut uart1 = Pl011::new(Box::new(NullCharBackend));
            {
                use helm_devices::WireId;
                use helm_hw_intc::GicV3Sink;
                let sink =
                    std::sync::Arc::new(GicV3Sink::new(Arc::clone(&gicv3_state), SECURE_UART_IRQ));
                uart1.irq_out.wire(WireId::from(SECURE_UART_IRQ), sink);
            }
            Some(sys_mem.add_device(SECURE_UART_BASE, Box::new(uart1)))
        } else {
            None
        };

    install_default_arm_virt_pci_bus(&mut sys_mem);

    let devs = ArmVirtDevices {
        gicd_idx,
        gicc_idx: first_gicr_idx, // repurpose gicc_idx for first redistributor index
        uart_idx,
        fw_cfg_idx,
        rtc_idx,
        secure_uart_idx,
        smmu_idx: None,
    };
    (sys_mem, devs, irq_lines, gicv3_state)
}

pub(super) fn build_boot_vcpu(
    cpu_idx: usize,
    entry: u64,
    dtb_addr: u64,
    boot_el: u8,
    mem_mib: usize,
    gic_version: ArmVirtGicVersion,
    quirks: &QuirkSet,
) -> (Aarch64ArchState, FsState) {
    let mut cpu = Aarch64ArchState::new();
    let cpu_slot_top =
        RAM_BASE + (mem_mib as u64 * 1024 * 1024) - 0x1000 - (cpu_idx as u64 * 0x10000);
    let initial_sp = cpu_slot_top - 0x1000;
    let initial_tpidrro = cpu_slot_top;
    cpu.current_el = boot_el;
    cpu.spsel = true;
    cpu.pc = entry;
    cpu.x[0] = dtb_addr;
    cpu.x[1] = 0;
    cpu.x[2] = 0;
    cpu.x[3] = 0;
    cpu.tpidrro_el0 = initial_tpidrro;
    match boot_el {
        3 => {
            cpu.sp_el3 = initial_sp;
            cpu.sctlr_el3 = 0x0000_0800;
            cpu.id_aa64pfr0_el1 = (cpu.id_aa64pfr0_el1 & !0xFF00) | 0x1100;
        }
        2 => {
            cpu.sp_el2 = initial_sp;
            cpu.sctlr_el2 = 0x0000_0800;
            cpu.id_aa64pfr0_el1 = (cpu.id_aa64pfr0_el1 & !0xF00) | 0x100;
            // Real EL3 firmware sets SCR_EL3.NS=1 before dropping to EL2 on
            // arm_virt; without it, is_secure() (arch_state.rs) treats the
            // CPU as Secure and the GIC misroutes Non-secure Group-1 IRQs
            // (e.g. the virtual timer) since GicSharedState.current_is_secure
            // now tracks this (see fix(helm-hw-intc) wiring current_is_secure).
            cpu.scr_el3 = 1;
        }
        _ => {
            cpu.sp_el1 = initial_sp;
            cpu.sctlr_el1 = 0x0000_0800;
            // Same rationale as the boot_el=2 case above.
            cpu.scr_el3 = 1;
        }
    }
    if matches!(gic_version, ArmVirtGicVersion::V3) {
        cpu.id_aa64pfr0_el1 |= 1 << 24;
    }
    cpu.daif = 0xF;
    cpu.mpidr_el1 = 0x8000_0000 | cpu_idx as u64;
    cpu.psci_via_engine = quirks.contains(QuirkKey::Board(BoardQuirk::PsciViaEngine));
    (cpu, FsState::new())
}

pub(super) fn build_idle_vcpu(cpu_idx: usize, gic_version: ArmVirtGicVersion) -> HelmVcpu {
    let mut cpu = Aarch64ArchState::new();
    cpu.current_el = 1;
    cpu.spsel = true;
    cpu.scr_el3 = 1;
    cpu.mpidr_el1 = 0x8000_0000 | cpu_idx as u64;
    if matches!(gic_version, ArmVirtGicVersion::V3) {
        cpu.id_aa64pfr0_el1 |= 1 << 24;
    }
    HelmVcpu {
        arch: cpu,
        fs: FsState::new(),
        powered_on: cpu_idx == 0,
    }
}

pub(crate) fn build_arm_virt_system(
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    uart_backend: Box<dyn CharBackend>,
) -> BuiltSystem {
    let quirks = default_arm_virt_quirks();
    let (sys_mem, devs, irq_lines, gic) = match gic_version {
        ArmVirtGicVersion::V2 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_with_cpus(mem_mib, num_cpus, uart_backend);
            (sys_mem, devs, irq_lines, HelmGic::V2(gic_state))
        }
        ArmVirtGicVersion::V3 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_gicv3(mem_mib, num_cpus, uart_backend);
            (sys_mem, devs, irq_lines, HelmGic::V3(gic_state))
        }
    };

    let pci_msi = match &gic {
        HelmGic::V2(shared) => build_arm_virt_gicv2_pci_msi_emitter(shared.clone()),
        HelmGic::V3(shared) => build_arm_virt_gicv3_pci_msi_emitter(shared.clone()),
    };

    BuiltSystem::Aarch64(BuiltAarch64System {
        board: finalize_arm_virt_board(
            sys_mem,
            (0..num_cpus.max(1))
                .map(|cpu_idx| build_idle_vcpu(cpu_idx, gic_version))
                .collect(),
            devs,
            quirks,
            irq_lines,
            gic,
            pci_msi,
        ),
    })
}

pub(super) fn setup_arm_virt_boot_with_cpus_and_quirks(
    kernel_path: &str,
    dtb_path: &str,
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
    quirks: QuirkSet,
) -> Result<
    (
        Vec<(Aarch64ArchState, FsState)>,
        HelmAddressSpace,
        ArmVirtDevices,
        Vec<Arc<AtomicBool>>,
        crate::session::HelmGic,
        QuirkSet,
    ),
    crate::loader::arm64_image::Arm64KernelLoadError,
> {
    let (mut sys_mem, devs, irq_lines, gic_state) = match gic_version {
        ArmVirtGicVersion::V2 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_with_cpus_and_quirks(mem_mib, num_cpus, uart_backend, &quirks);
            (
                sys_mem,
                devs,
                irq_lines,
                crate::session::HelmGic::V2(gic_state),
            )
        }
        ArmVirtGicVersion::V3 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_gicv3_with_quirks(mem_mib, num_cpus, uart_backend, &quirks);
            (
                sys_mem,
                devs,
                irq_lines,
                crate::session::HelmGic::V3(gic_state),
            )
        }
    };

    // Load kernel, DTB, initramfs into RAM; optionally override bootargs.
    let loaded = load_arm64_kernel(
        kernel_path,
        dtb_path,
        initrd_path,
        append,
        &mut sys_mem.ram,
        RAM_BASE,
    )?;

    let cpu_count = num_cpus.max(1);
    let mut boot_vcpus = Vec::with_capacity(cpu_count);
    let boot_el = boot_policy.resolve(loaded.boot_el);
    for cpu_idx in 0..cpu_count {
        boot_vcpus.push(build_boot_vcpu(
            cpu_idx,
            loaded.entry,
            loaded.dtb_addr,
            boot_el,
            mem_mib,
            gic_version,
            &quirks,
        ));
    }

    Ok((boot_vcpus, sys_mem, devs, irq_lines, gic_state, quirks))
}

pub(super) fn build_default_arm_virt_dtb_bytes(
    append: Option<&str>,
    initrd_path: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    quirks: &QuirkSet,
) -> Result<Vec<u8>, crate::loader::arm64_image::Arm64KernelLoadError> {
    let initrd_size = match initrd_path {
        Some(path) => Some(
            std::fs::metadata(path)
                .map_err(
                    |source| crate::loader::arm64_image::Arm64KernelLoadError::ReadInitrd {
                        path: path.to_string(),
                        source,
                    },
                )?
                .len(),
        ),
        None => None,
    };
    Ok(build_baseline_arm_virt_dtb(
        mem_mib,
        num_cpus,
        gic_version,
        append.unwrap_or(""),
        initrd_size,
        quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtPl031Rtc)),
        quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtSecondPl011Uart)),
        quirks.contains(QuirkKey::Platform(PlatformQuirk::ArmVirtDtbRandomness)),
    ))
}

pub(super) fn setup_arm_virt_boot_with_cpus_dtb_bytes_and_quirks(
    kernel_path: &str,
    dtb_data: &[u8],
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
    quirks: QuirkSet,
) -> Result<
    (
        Vec<(Aarch64ArchState, FsState)>,
        HelmAddressSpace,
        ArmVirtDevices,
        Vec<Arc<AtomicBool>>,
        crate::session::HelmGic,
        QuirkSet,
    ),
    crate::loader::arm64_image::Arm64KernelLoadError,
> {
    let (mut sys_mem, devs, irq_lines, gic_state) = match gic_version {
        ArmVirtGicVersion::V2 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_with_cpus_and_quirks(mem_mib, num_cpus, uart_backend, &quirks);
            (
                sys_mem,
                devs,
                irq_lines,
                crate::session::HelmGic::V2(gic_state),
            )
        }
        ArmVirtGicVersion::V3 => {
            let (sys_mem, devs, irq_lines, gic_state) =
                build_arm_virt_gicv3_with_quirks(mem_mib, num_cpus, uart_backend, &quirks);
            (
                sys_mem,
                devs,
                irq_lines,
                crate::session::HelmGic::V3(gic_state),
            )
        }
    };

    let loaded = load_arm64_kernel_with_dtb_bytes(
        kernel_path,
        dtb_data,
        initrd_path,
        append,
        &mut sys_mem.ram,
        RAM_BASE,
    )?;

    let cpu_count = num_cpus.max(1);
    let mut boot_vcpus = Vec::with_capacity(cpu_count);
    let boot_el = boot_policy.resolve(loaded.boot_el);
    for cpu_idx in 0..cpu_count {
        boot_vcpus.push(build_boot_vcpu(
            cpu_idx,
            loaded.entry,
            loaded.dtb_addr,
            boot_el,
            mem_mib,
            gic_version,
            &quirks,
        ));
    }

    Ok((boot_vcpus, sys_mem, devs, irq_lines, gic_state, quirks))
}

// ── build_arm_virt ────────────────────────────────────────────────────────────

/// Build the ARM virt platform.
///
/// Returns `(sys_mem, device_indices, irq_lines, shared_gic_state)`.
pub fn build_arm_virt(
    mem_mib: usize,
    uart_backend: Box<dyn CharBackend>,
) -> (
    HelmAddressSpace,
    ArmVirtDevices,
    Vec<Arc<AtomicBool>>,
    Arc<std::sync::Mutex<helm_hw_intc::GicSharedState>>,
) {
    build_arm_virt_with_cpus(mem_mib, 1, uart_backend)
}

/// Multicore-ready arm-virt platform constructor.
pub fn build_arm_virt_with_cpus(
    mem_mib: usize,
    num_cpus: usize,
    uart_backend: Box<dyn CharBackend>,
) -> (
    HelmAddressSpace,
    ArmVirtDevices,
    Vec<Arc<AtomicBool>>,
    Arc<std::sync::Mutex<helm_hw_intc::GicSharedState>>,
) {
    let quirks = default_arm_virt_quirks();
    build_arm_virt_with_cpus_and_quirks(mem_mib, num_cpus, uart_backend, &quirks)
}

// ── GICv3 platform builder ────────────────────────────────────────────────────

/// Build the ARM virt platform with GICv3 (distributor + per-PE redistributors).
///
/// Returns `(sys_mem, device_indices, irq_lines, shared_gicv3_state)`.
pub fn build_arm_virt_gicv3(
    mem_mib: usize,
    num_cpus: usize,
    uart_backend: Box<dyn CharBackend>,
) -> (
    HelmAddressSpace,
    ArmVirtDevices,
    Vec<Arc<AtomicBool>>,
    Arc<std::sync::Mutex<helm_hw_intc::GicV3SharedState>>,
) {
    let quirks = default_arm_virt_quirks();
    build_arm_virt_gicv3_with_quirks(mem_mib, num_cpus, uart_backend, &quirks)
}

/// Multicore-ready boot setup. Scheduling still defaults to stepping vCPU0.
pub(crate) fn setup_arm_virt_boot_with_cpus(
    kernel_path: &str,
    dtb_path: &str,
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
) -> Result<
    (
        Vec<(Aarch64ArchState, FsState)>,
        HelmAddressSpace,
        ArmVirtDevices,
        Vec<Arc<AtomicBool>>,
        crate::session::HelmGic,
        QuirkSet,
    ),
    crate::loader::arm64_image::Arm64KernelLoadError,
> {
    setup_arm_virt_boot_with_cpus_and_quirks(
        kernel_path,
        dtb_path,
        initrd_path,
        append,
        mem_mib,
        num_cpus,
        gic_version,
        boot_policy,
        uart_backend,
        default_arm_virt_quirks(),
    )
}

pub(crate) fn build_loaded_arm_virt_system(
    kernel_path: &str,
    dtb_path: &str,
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
) -> Result<BuiltSystem, crate::loader::arm64_image::Arm64KernelLoadError> {
    let (boot_vcpus, sys_mem, devs, irq_lines, gic_state, quirks) = setup_arm_virt_boot_with_cpus(
        kernel_path,
        dtb_path,
        initrd_path,
        append,
        mem_mib,
        num_cpus,
        gic_version,
        boot_policy,
        uart_backend,
    )?;

    let pci_msi = match &gic_state {
        crate::session::HelmGic::V2(shared) => build_arm_virt_gicv2_pci_msi_emitter(shared.clone()),
        crate::session::HelmGic::V3(shared) => build_arm_virt_gicv3_pci_msi_emitter(shared.clone()),
    };

    Ok(BuiltSystem::Aarch64(BuiltAarch64System {
        board: finalize_arm_virt_board(
            sys_mem,
            boot_vcpus
                .into_iter()
                .enumerate()
                .map(|(idx, (arch, fs))| HelmVcpu {
                    arch,
                    fs,
                    powered_on: idx == 0,
                })
                .collect(),
            devs,
            quirks,
            irq_lines,
            gic_state,
            pci_msi,
        ),
    }))
}

pub(crate) fn build_loaded_arm_virt_system_auto_dtb(
    kernel_path: &str,
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
) -> Result<BuiltSystem, crate::loader::arm64_image::Arm64KernelLoadError> {
    let quirks = default_arm_virt_quirks();
    let dtb = build_default_arm_virt_dtb_bytes(
        append,
        initrd_path,
        mem_mib,
        num_cpus,
        gic_version,
        &quirks,
    )?;
    let (boot_vcpus, sys_mem, devs, irq_lines, gic_state, quirks) =
        setup_arm_virt_boot_with_cpus_dtb_bytes_and_quirks(
            kernel_path,
            &dtb,
            initrd_path,
            append,
            mem_mib,
            num_cpus,
            gic_version,
            boot_policy,
            uart_backend,
            quirks,
        )?;

    let pci_msi = match &gic_state {
        crate::session::HelmGic::V2(shared) => build_arm_virt_gicv2_pci_msi_emitter(shared.clone()),
        crate::session::HelmGic::V3(shared) => build_arm_virt_gicv3_pci_msi_emitter(shared.clone()),
    };

    Ok(BuiltSystem::Aarch64(BuiltAarch64System {
        board: finalize_arm_virt_board(
            sys_mem,
            boot_vcpus
                .into_iter()
                .enumerate()
                .map(|(idx, (arch, fs))| HelmVcpu {
                    arch,
                    fs,
                    powered_on: idx == 0,
                })
                .collect(),
            devs,
            quirks,
            irq_lines,
            gic_state,
            pci_msi,
        ),
    }))
}

/// Multicore-ready boot setup using an in-memory DTB blob.
pub(crate) fn setup_arm_virt_boot_with_cpus_dtb_bytes(
    kernel_path: &str,
    dtb_data: &[u8],
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
) -> Result<
    (
        Vec<(Aarch64ArchState, FsState)>,
        HelmAddressSpace,
        ArmVirtDevices,
        Vec<Arc<AtomicBool>>,
        crate::session::HelmGic,
        QuirkSet,
    ),
    crate::loader::arm64_image::Arm64KernelLoadError,
> {
    setup_arm_virt_boot_with_cpus_dtb_bytes_and_quirks(
        kernel_path,
        dtb_data,
        initrd_path,
        append,
        mem_mib,
        num_cpus,
        gic_version,
        boot_policy,
        uart_backend,
        default_arm_virt_quirks(),
    )
}

pub(crate) fn build_loaded_arm_virt_system_dtb_bytes(
    kernel_path: &str,
    dtb_data: &[u8],
    initrd_path: Option<&str>,
    append: Option<&str>,
    mem_mib: usize,
    num_cpus: usize,
    gic_version: ArmVirtGicVersion,
    boot_policy: ArmVirtBootPolicy,
    uart_backend: Box<dyn CharBackend>,
) -> Result<BuiltSystem, crate::loader::arm64_image::Arm64KernelLoadError> {
    let (boot_vcpus, sys_mem, devs, irq_lines, gic_state, quirks) =
        setup_arm_virt_boot_with_cpus_dtb_bytes(
            kernel_path,
            dtb_data,
            initrd_path,
            append,
            mem_mib,
            num_cpus,
            gic_version,
            boot_policy,
            uart_backend,
        )?;

    let pci_msi = match &gic_state {
        crate::session::HelmGic::V2(shared) => build_arm_virt_gicv2_pci_msi_emitter(shared.clone()),
        crate::session::HelmGic::V3(shared) => build_arm_virt_gicv3_pci_msi_emitter(shared.clone()),
    };

    Ok(BuiltSystem::Aarch64(BuiltAarch64System {
        board: finalize_arm_virt_board(
            sys_mem,
            boot_vcpus
                .into_iter()
                .enumerate()
                .map(|(idx, (arch, fs))| HelmVcpu {
                    arch,
                    fs,
                    powered_on: idx == 0,
                })
                .collect(),
            devs,
            quirks,
            irq_lines,
            gic_state,
            pci_msi,
        ),
    }))
}

// ── StdioCharBackend ──────────────────────────────────────────────────────────
