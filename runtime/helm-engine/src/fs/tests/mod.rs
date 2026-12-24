use super::page_table_tracker::*;
use super::translating_mem::*;
use super::*;
use crate::address_space::HelmAddressSpace;
use crate::platform::arm_virt;
use crate::FlatMem;
use helm_arch::aarch64::insn::Opcode;
use helm_core::MemInterface;
use helm_diag::{install_monitor, uninstall_monitor, DiagSink};
use helm_hw_intc::build_gicv2_mp;
use helm_hw_pci::{config::PciConfigSpace, Bdf, PciBus, PciEndpoint};
use helm_hw_virtio::pci::build_virtio_pci_rng_pair;
use helm_platform::aarch64::virt::PCIE_MSI_ADDR;
use helm_plugin::api::{HelmPlugin, HelmPluginArgs};
use helm_plugin::HelmPluginRegistry;
use helm_timing::VirtualTiming;
use std::io::BufRead;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

mod step;
mod sysreg;
mod timer_fp;
mod tracker;
mod translating_mem;
mod unprivileged;

fn make_fs_env() -> (
    Aarch64ArchState,
    HelmAddressSpace,
    FsState,
    CpuProbes,
    HelmPluginRegistry,
) {
    let mut a64 = Aarch64ArchState::new();
    a64.current_el = 1;
    a64.spsel = true;
    a64.sctlr_el1 = 0; // MMU disabled

    let ram = FlatMem::new(0, 0x40_0000);
    let sys_mem = HelmAddressSpace::new(ram);
    let fs = FsState::new();
    let probes = CpuProbes::default();
    let plugins = HelmPluginRegistry::new();

    (a64, sys_mem, fs, probes, plugins)
}

fn step_fs(
    a64: &mut Aarch64ArchState,
    sys_mem: &mut HelmAddressSpace,
    fs: &mut FsState,
    probes: &CpuProbes,
    plugins: &HelmPluginRegistry,
) -> Result<(), HartException> {
    let mut timing = VirtualTiming::default();
    step_aarch64_fs(
        a64,
        sys_mem,
        fs,
        &mut timing,
        probes,
        plugins,
        0,
        None,
        None,
    )
}

fn store_u64(sys_mem: &mut HelmAddressSpace, addr: u64, value: u64) {
    sys_mem.ram.load_bytes(addr, &value.to_le_bytes());
}

fn map_l3_page(
    sys_mem: &mut HelmAddressSpace,
    root: u64,
    l2_table: u64,
    l3_table: u64,
    va: u64,
    pa: u64,
    leaf_extra: u64,
) {
    let l1_index = ((va >> 30) & 0x1FF) * 8;
    let l2_index = ((va >> 21) & 0x1FF) * 8;
    let l3_index = ((va >> 12) & 0x1FF) * 8;
    store_u64(sys_mem, root + l1_index, l2_table | 0x3);
    store_u64(sys_mem, l2_table + l2_index, l3_table | 0x3);
    store_u64(
        sys_mem,
        l3_table + l3_index,
        (pa & !0xFFF) | leaf_extra | 0x3,
    );
}

fn map_l3_leaf(sys_mem: &mut HelmAddressSpace, l3_table: u64, va: u64, pa: u64, leaf_extra: u64) {
    let l3_index = ((va >> 12) & 0x1FF) * 8;
    store_u64(
        sys_mem,
        l3_table + l3_index,
        (pa & !0xFFF) | leaf_extra | 0x3,
    );
}

fn map_stage2_l3_page(
    sys_mem: &mut HelmAddressSpace,
    vttbr: u64,
    l3_table: u64,
    ipa: u64,
    pa: u64,
    leaf_extra: u64,
) {
    let l2_index = ((ipa >> 21) & 0x1FF) * 8;
    let l3_index = ((ipa >> 12) & 0x1FF) * 8;
    store_u64(sys_mem, vttbr + l2_index, l3_table | 0x3);
    store_u64(
        sys_mem,
        l3_table + l3_index,
        (pa & !0xFFF) | leaf_extra | 0x3,
    );
}

fn encode_sys(rt: u32, op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD508_0000 | (op0 << 19) | (op1 << 16) | (crn << 12) | (crm << 8) | (op2 << 5) | rt
}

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
