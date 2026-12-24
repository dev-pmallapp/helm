//! Virtio device install helpers for the ARM virt platform.

use helm_devices::CharBackend;
use helm_hw_pci::{build_pci_bar0_endpoint, Bdf};
use helm_hw_virtio::blk::VirtioBlk;
use helm_hw_virtio::console::VirtioConsole;
use helm_hw_virtio::net::VirtioNet;
use helm_hw_virtio::p9::Virtio9p;
use helm_hw_virtio::proto::transport::VirtioMmioTransport;
use helm_hw_virtio::proto::virtqueue::RamBlockBackend;
use helm_hw_virtio::rng::VirtioRng;

use super::*;
use crate::address_space::HelmAddressSpace;

/// Install a legacy single-BAR PCI function exposing a VirtIO MMIO RNG transport.
pub fn install_arm_virt_pci_virtio_rng_mmio(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    vendor_id: u16,
    device_id: u16,
    class_code: u32,
    base: u64,
    seed: u64,
) -> Result<helm_stats::IoStats, ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let endpoint = build_pci_bar0_endpoint(vendor_id, device_id, class_code, base, 0x200)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;

    let rng = VirtioRng::with_seed(seed);
    let stats = rng.stats.clone();
    let transport = VirtioMmioTransport::new(Box::new(rng));
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        0,
        base,
        "PciVirtioRngMmio",
        Box::new(transport),
    )?;
    Ok(stats)
}

/// Install a standard PCI VirtIO RNG function with BAR0 common config and BAR4 MSI-X.
pub fn install_arm_virt_pci_virtio_rng(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    seed: u64,
) -> Result<helm_stats::IoStats, ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    // Inline rng construction so we can grab the IoStats clone
    // before the device is moved into the PCI BAR transport.
    let rng = VirtioRng::with_seed(seed);
    let stats = rng.stats.clone();
    let (endpoint, bar0, bar4) = helm_hw_virtio::pci::build_virtio_pci_pair(Box::new(rng), base)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;

    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PciVirtioRng", Box::new(bar0))?;
    let bar4_base = base + 0x1000;
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        4,
        bar4_base,
        "PciVirtioRng MSI-X",
        Box::new(bar4),
    )?;
    Ok(stats)
}

/// Install a standard PCI VirtIO block function with BAR0 common config and BAR4 MSI-X.
pub fn install_arm_virt_pci_virtio_blk(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    capacity_bytes: usize,
    read_only: bool,
) -> Result<helm_stats::IoStats, ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let disk = RamBlockBackend::zeroed(capacity_bytes);
    let blk = VirtioBlk::new(Box::new(disk), read_only);
    let stats = blk.stats.clone();
    let (endpoint, bar0, bar4) = helm_hw_virtio::pci::build_virtio_pci_pair(Box::new(blk), base)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;

    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PciVirtioBlk", Box::new(bar0))?;
    let bar4_base = base + 0x1000;
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        4,
        bar4_base,
        "PciVirtioBlk MSI-X",
        Box::new(bar4),
    )?;
    Ok(stats)
}

/// Install a standard PCI VirtIO 9P function sharing the host directory
/// `root` under `mount_tag` (QEMU `-virtfs`), with BAR0 common config at
/// `base` and BAR4 MSI-X at `base + 0x1000` (#192).
///
/// The guest mounts it with `mount -t 9p -o trans=virtio <mount_tag> <dir>`.
/// The device is not checkpointable (it holds open host files).
pub fn install_arm_virt_pci_virtio_9p(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    root: &std::path::Path,
    mount_tag: &str,
    read_only: bool,
) -> Result<(), ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let dev = Virtio9p::new(root, mount_tag, read_only)
        .map_err(|e| ArmVirtPciInstallError::Virtio9p(e.to_string()))?;
    let (endpoint, bar0, bar4) = helm_hw_virtio::pci::build_virtio_pci_pair(Box::new(dev), base)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;
    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PciVirtio9p", Box::new(bar0))?;
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        4,
        base + 0x1000,
        "PciVirtio9p MSI-X",
        Box::new(bar4),
    )?;
    Ok(())
}

/// Install a standard PCI VirtIO network function with BAR0 common config and BAR4 MSI-X.
pub fn install_arm_virt_pci_virtio_net(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    mac: [u8; 6],
) -> Result<helm_stats::IoStats, ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let net = VirtioNet::new(mac);
    let stats = net.stats.clone();
    let (endpoint, bar0, bar4) = helm_hw_virtio::pci::build_virtio_pci_pair(Box::new(net), base)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;

    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PciVirtioNet", Box::new(bar0))?;
    let bar4_base = base + 0x1000;
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        4,
        bar4_base,
        "PciVirtioNet MSI-X",
        Box::new(bar4),
    )?;
    Ok(stats)
}

pub(super) fn make_arm_virt_console_backend(
    serial: &str,
) -> Result<Box<dyn CharBackend>, ArmVirtPciInstallError> {
    match serial {
        "null" => Ok(Box::new(helm_devices::NullCharBackend)),
        "stdio" => Ok(Box::new(StdioCharBackend::new())),
        other => Err(ArmVirtPciInstallError::InvalidConsoleBackend {
            backend: other.to_string(),
        }),
    }
}

/// Install a standard PCI VirtIO console function with BAR0 common config and BAR4 MSI-X.
pub fn install_arm_virt_pci_virtio_console(
    sys_mem: &mut HelmAddressSpace,
    bus: u8,
    slot: u8,
    function: u8,
    base: u64,
    serial: &str,
    cols: u16,
    rows: u16,
) -> Result<helm_stats::IoStats, ArmVirtPciInstallError> {
    let bdf = Bdf::new(bus, slot, function);
    let pci_idx =
        find_arm_virt_pci_bus_index(sys_mem).ok_or(ArmVirtPciInstallError::NoLivePciBus)?;
    let backend = make_arm_virt_console_backend(serial)?;
    let console = VirtioConsole::with_size(backend, cols, rows);
    let stats = console.stats.clone();
    let (endpoint, bar0, bar4) =
        helm_hw_virtio::pci::build_virtio_pci_pair(Box::new(console), base)?;
    attach_pci_endpoint(sys_mem, pci_idx, bdf, Box::new(endpoint))?;

    register_arm_virt_pci_bar_device(sys_mem, bdf, 0, base, "PciVirtioConsole", Box::new(bar0))?;
    let bar4_base = base + 0x1000;
    register_arm_virt_pci_bar_device(
        sys_mem,
        bdf,
        4,
        bar4_base,
        "PciVirtioConsole MSI-X",
        Box::new(bar4),
    )?;
    Ok(stats)
}
