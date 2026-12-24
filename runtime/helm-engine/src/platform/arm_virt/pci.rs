//! PCI bus, BAR and MSI wiring plus SMMUv3 install for the ARM virt platform.

use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use helm_devices::{Device, MessageInterrupt, MessageInterruptEmitter, MessageInterruptSink};
use helm_hw_iommu::smmu::SmmuState;
use helm_hw_pci::{build_pci_ram_bar_pair, Bdf, PciBuildError, PciBus};
use helm_hw_virtio::pci::VirtioPciBuildError;
use helm_platform::aarch64::virt::{
    ArmVirtPciMsiRoute, ArmVirtPlatform, GICV2M_BASE, GICV2M_SPI_BASE, GICV2M_SPI_COUNT,
    PCIE_ECAM_BASE, PCIE_MMIO_BASE, PCIE_MMIO_SIZE, SMMU_BASE,
};
use helm_platform::QuirkSet;

use crate::address_space::HelmAddressSpace;
use crate::session::{HelmBoard, HelmGic, HelmVcpu};
use crate::FlatMem;
use helm_core::{ByteMem, MemFault, MemInterface};
use thiserror::Error;

const ARM_VIRT_SMMU_GERROR_IRQ: u32 = 106;
const ARM_VIRT_SMMU_EVTQ_IRQ: u32 = 108;

struct LiveFlatMemByteMem {
    ram: NonNull<FlatMem>,
}

impl LiveFlatMemByteMem {
    fn new(ram: &mut FlatMem) -> Self {
        Self {
            ram: NonNull::from(ram),
        }
    }

    #[allow(unsafe_code)]
    fn ram_mut(&mut self) -> &mut FlatMem {
        // Safety: the adapter is only created after the system memory is boxed,
        // so the FlatMem pointee remains stable for the lifetime of the SMMU.
        unsafe { self.ram.as_mut() }
    }
}

#[allow(unsafe_code)]
unsafe impl Send for LiveFlatMemByteMem {}

impl ByteMem for LiveFlatMemByteMem {
    fn read_bytes(&mut self, addr: u64, buf: &mut [u8]) -> Result<(), MemFault> {
        for (offset, byte) in buf.iter_mut().enumerate() {
            *byte = self
                .ram_mut()
                .read(addr + offset as u64, 1, helm_core::AccessType::Load)?
                as u8;
        }
        Ok(())
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), MemFault> {
        for (offset, byte) in data.iter().enumerate() {
            self.ram_mut().write(
                addr + offset as u64,
                1,
                u64::from(*byte),
                helm_core::AccessType::Store,
            )?;
        }
        Ok(())
    }
}

// ── Timer PPI injection ───────────────────────────────────────────────────────

/// Device indices in HelmAddressSpace.devices.
pub struct ArmVirtDevices {
    /// GIC distributor device index.
    pub gicd_idx: usize,
    /// GIC CPU interface or first redistributor device index.
    pub gicc_idx: usize,
    /// PL011 UART device index.
    pub uart_idx: usize,
    /// fw_cfg MMIO device index.
    pub fw_cfg_idx: usize,
    /// Optional PL031 RTC device index when enabled.
    pub rtc_idx: Option<usize>,
    /// Optional secondary PL011 UART device index when enabled.
    pub secure_uart_idx: Option<usize>,
    /// Optional SMMUv3 MMIO device index when the boxed board path installs it.
    pub smmu_idx: Option<usize>,
}

/// Install the PCI host bridge and the GICv2m MSI frame that lets a guest
/// use MSI/MSI-X on it (#192): neither helm GIC has an ITS, and the PCI
/// transport is MSI-X only, so without the frame a Linux guest has no
/// interrupt path from a PCI function.
pub(super) fn install_default_arm_virt_pci_bus(sys_mem: &mut HelmAddressSpace) {
    let _ = install_arm_virt_pci_bus(sys_mem, PciBus::new("pci0"));
    sys_mem.add_device(
        GICV2M_BASE,
        Box::new(helm_hw_intc::GicV2mFrame::new(
            GICV2M_SPI_BASE,
            GICV2M_SPI_COUNT,
        )),
    );
}

pub(super) fn install_live_arm_virt_smmuv3(
    sys_mem: &mut Box<HelmAddressSpace>,
    gic: &HelmGic,
) -> usize {
    let mut smmu = SmmuState::new(LiveFlatMemByteMem::new(&mut sys_mem.ram));
    match gic {
        HelmGic::V2(shared) => {
            use helm_devices::WireId;
            use helm_hw_intc::GicSink;
            smmu.gerror_irq.wire(
                WireId::from(ARM_VIRT_SMMU_GERROR_IRQ),
                Arc::new(GicSink::new(shared.clone(), ARM_VIRT_SMMU_GERROR_IRQ)),
            );
            smmu.evtq_irq.wire(
                WireId::from(ARM_VIRT_SMMU_EVTQ_IRQ),
                Arc::new(GicSink::new(shared.clone(), ARM_VIRT_SMMU_EVTQ_IRQ)),
            );
        }
        HelmGic::V3(shared) => {
            use helm_devices::WireId;
            use helm_hw_intc::GicV3Sink;
            smmu.gerror_irq.wire(
                WireId::from(ARM_VIRT_SMMU_GERROR_IRQ),
                Arc::new(GicV3Sink::new(shared.clone(), ARM_VIRT_SMMU_GERROR_IRQ)),
            );
            smmu.evtq_irq.wire(
                WireId::from(ARM_VIRT_SMMU_EVTQ_IRQ),
                Arc::new(GicV3Sink::new(shared.clone(), ARM_VIRT_SMMU_EVTQ_IRQ)),
            );
        }
    }
    sys_mem.add_device(SMMU_BASE, Box::new(smmu))
}

/// Borrow the live SMMUv3 device that the boxed-board path
/// installed and clone its `IommuStats` handle. Returns `None`
/// when no SMMUv3 was installed (`smmu_idx` is `None`) or when
/// the device at that index is not an `SmmuState`. The clone
/// shares storage via `Arc<AtomicU64>` so the returned handle
/// stays live across hot-path increments.
pub(crate) fn smmu_iommu_stats(
    sys_mem: &HelmAddressSpace,
    smmu_idx: usize,
) -> Option<helm_stats::IommuStats> {
    sys_mem
        .device_as::<SmmuState<LiveFlatMemByteMem>>(smmu_idx)
        .map(|s| s.stats.clone())
}

pub(super) fn finalize_arm_virt_board(
    sys_mem: HelmAddressSpace,
    mut vcpus: Vec<HelmVcpu>,
    mut devs: ArmVirtDevices,
    quirks: QuirkSet,
    irq_lines: Vec<Arc<AtomicBool>>,
    gic: HelmGic,
    pci_msi: MessageInterruptEmitter,
) -> HelmBoard {
    let mut sys_mem = Box::new(sys_mem);
    devs.smmu_idx = Some(install_live_arm_virt_smmuv3(&mut sys_mem, &gic));
    if let HelmGic::V2(shared) = &gic {
        let shared = shared.lock().unwrap();
        for (idx, vcpu) in vcpus.iter_mut().enumerate() {
            vcpu.fs.gic_virq_line = shared.virq_line(idx);
        }
    }
    HelmBoard {
        sys_mem,
        vcpus,
        next_vcpu: 0,
        devs,
        quirks,
        irq_lines,
        gic: Some(gic),
        pci_msi: Some(pci_msi),
        clock: 0,
        clock_rem: 0,
        running: 1,
    }
}

pub(super) struct ArmVirtGicv2PciMsiSink {
    gic: Arc<Mutex<helm_hw_intc::GicSharedState>>,
    route: ArmVirtPciMsiRoute,
}

impl MessageInterruptSink for ArmVirtGicv2PciMsiSink {
    fn on_message(&self, message: MessageInterrupt) {
        let Some(intid) = self.route.translate(message.addr, message.data) else {
            return;
        };
        self.gic.lock().unwrap().pend_irq_edge(intid);
    }
}

pub(super) struct ArmVirtGicv3PciMsiSink {
    gic: Arc<Mutex<helm_hw_intc::GicV3SharedState>>,
    route: ArmVirtPciMsiRoute,
}

impl MessageInterruptSink for ArmVirtGicv3PciMsiSink {
    fn on_message(&self, message: MessageInterrupt) {
        let Some(intid) = self.route.translate(message.addr, message.data) else {
            return;
        };
        self.gic.lock().unwrap().pend_spi_edge(intid);
    }
}

pub(crate) fn build_arm_virt_gicv2_pci_msi_emitter(
    gic: Arc<Mutex<helm_hw_intc::GicSharedState>>,
) -> MessageInterruptEmitter {
    let num_irqs = gic.lock().unwrap().dist.num_irqs;
    let route = ArmVirtPlatform.pci_msi_route(num_irqs);
    MessageInterruptEmitter::wired(Arc::new(ArmVirtGicv2PciMsiSink { gic, route }))
}

pub(crate) fn build_arm_virt_gicv3_pci_msi_emitter(
    gic: Arc<Mutex<helm_hw_intc::GicV3SharedState>>,
) -> MessageInterruptEmitter {
    let num_irqs = gic.lock().unwrap().dist.num_irqs;
    let route = ArmVirtPlatform.pci_msi_route(num_irqs);
    MessageInterruptEmitter::wired(Arc::new(ArmVirtGicv3PciMsiSink { gic, route }))
}

/// Install a PCI ECAM bus on the built-in arm-virt machine layout.
pub fn install_arm_virt_pci_bus(sys_mem: &mut HelmAddressSpace, bus: PciBus) -> usize {
    sys_mem.add_device(PCIE_ECAM_BASE, Box::new(bus))
}

/// Install a BAR-backed MMIO device on the built-in arm-virt machine layout.
///
/// The BAR window itself lives in the dedicated arm-virt PCI MMIO aperture.
/// This helper registers both the mapped device and the authoritative BAR
/// metadata needed for later remap projection.
pub fn install_arm_virt_pci_bar_device(
    sys_mem: &mut HelmAddressSpace,
    bdf: Bdf,
    bar_idx: u8,
    base: u64,
    priority: i32,
    device: Box<dyn Device>,
) -> Option<usize> {
    let size = device.region_size();
    let window_end = PCIE_MMIO_BASE + PCIE_MMIO_SIZE;
    if base < PCIE_MMIO_BASE || base.saturating_add(size) > window_end {
        return None;
    }
    let idx = sys_mem.add_device(base, device);
    if sys_mem.register_pci_bar_region(
        bdf.bus,
        bdf.device,
        bdf.function,
        bar_idx,
        idx,
        base,
        size,
        priority,
    ) {
        Some(idx)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ArmVirtPciInstallError {
    #[error("built-in platform does not expose a live PCI bus")]
    NoLivePciBus,
    #[error("built-in PCI bus is not available")]
    PciBusUnavailable,
    #[error("failed to attach PCI function at {bus:02x}:{device:02x}.{function}: {reason}")]
    PciEndpointAttach {
        bus: u8,
        device: u8,
        function: u8,
        reason: &'static str,
    },
    #[error("{0}")]
    PciBuild(#[from] PciBuildError),
    #[error("{0}")]
    VirtioPciBuild(#[from] VirtioPciBuildError),
    #[error("failed to register {device} BAR{bar_idx} window at {base:#x}")]
    BarRegistration {
        device: &'static str,
        bar_idx: u8,
        base: u64,
    },
    #[error("unknown PciVirtioConsole serial backend '{backend}' (expected 'null' or 'stdio')")]
    InvalidConsoleBackend { backend: String },
    #[error("{0}")]
    Virtio9p(String),
}

pub(super) fn register_arm_virt_pci_bar_device(
    sys_mem: &mut HelmAddressSpace,
    bdf: Bdf,
    bar_idx: u8,
    base: u64,
    device_name: &'static str,
    device: Box<dyn Device>,
) -> Result<(), ArmVirtPciInstallError> {
    install_arm_virt_pci_bar_device(sys_mem, bdf, bar_idx, base, 0, device)
        .ok_or(ArmVirtPciInstallError::BarRegistration {
            device: device_name,
            bar_idx,
            base,
        })
        .map(|_| ())
}

/// Install a synthetic PCI endpoint with one RAM-backed BAR0 MMIO region.
pub fn install_arm_virt_pci_ram_bar(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    vendor_id: u16,
    device_id: u16,
    class_code: u32,
    base: u64,
    size: u64,
) -> Result<(), ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let (endpoint, device) = build_pci_ram_bar_pair(vendor_id, device_id, class_code, base, size)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;
    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PCI BAR0 MMIO", Box::new(device))?;
    Ok(())
}

pub(super) fn find_arm_virt_pci_bus_index(sys_mem: &mut HelmAddressSpace) -> Option<usize> {
    (0..sys_mem.devices.len()).find(|&idx| sys_mem.device_as_mut::<PciBus>(idx).is_some())
}

pub(super) fn attach_pci_endpoint(
    sys_mem: &mut HelmAddressSpace,
    pci_idx: usize,
    bdf: Bdf,
    endpoint: Box<dyn helm_hw_pci::PciEndpoint>,
) -> Result<(), ArmVirtPciInstallError> {
    let attach = sys_mem
        .with_device_mut::<PciBus, _>(pci_idx, |bus| bus.attach_endpoint(bdf, endpoint))
        .ok_or(ArmVirtPciInstallError::PciBusUnavailable)?;
    attach.map_err(|reason| ArmVirtPciInstallError::PciEndpointAttach {
        bus: bdf.bus,
        device: bdf.device,
        function: bdf.function,
        reason,
    })
}
