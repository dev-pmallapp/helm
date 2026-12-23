//! `TranslatingMem` tests: PCI/virtio MMIO side effects and page splits.

use super::*;

#[test]
fn translating_mem_write_auto_drains_pci_bar_remaps() {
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
    sys_mem.add_device(ECAM_BASE, Box::new(pci_bus));

    let bar_dev_idx = sys_mem.add_device(BAR0_BASE, Box::new(MockBarDevice::new()));
    assert!(sys_mem.register_pci_bar_region(0, 1, 0, 0, bar_dev_idx, BAR0_BASE, 0x1000, 0));

    let mut tlb = Tlb::new();
    let mut decode_cache = Aarch64DecodeCache::new();
    let mut page_table_tracker = PageTableTracker::default();
    let a64 = Aarch64ArchState::new();
    let mut mem = TranslatingMem::new(
        &mut sys_mem,
        MmuConfig::from_arch(&a64),
        &mut tlb,
        &mut decode_cache,
        &mut page_table_tracker,
        None,
        None,
    );

    let ecam_bar0 = ECAM_BASE + (1u64 << 15) + 0x10;
    mem.write(ecam_bar0, 4, NEW_BAR0_BASE, AccessType::Store)
        .unwrap();

    assert!(mem.sys_mem.address_map.lookup(BAR0_BASE).is_none());
    assert!(mem.sys_mem.address_map.lookup(NEW_BAR0_BASE).is_some());

    mem.write(NEW_BAR0_BASE + 0x20, 4, 0x44, AccessType::Store)
        .unwrap();
    let bar_dev = mem
        .sys_mem
        .device_as_mut::<MockBarDevice>(bar_dev_idx)
        .unwrap();
    assert_eq!(bar_dev.last_write_offset, 0x20);
    assert_eq!(bar_dev.last_write_val, 0x44);
}

#[test]
fn translating_mem_write_processes_standard_virtio_pci_queue_notify() {
    const BAR0_BASE: u64 = 0x0A00_0000;
    const BAR4_BASE: u64 = BAR0_BASE + 0x1000;
    const DESC_BASE: u64 = 0x2000;
    const AVAIL_BASE: u64 = 0x2200;
    const USED_BASE: u64 = 0x2400;
    const DATA_BASE: u64 = 0x2800;
    const QUEUE_SIZE: u16 = 8;

    const REG_QUEUE_SIZE_AND_VECTOR: u64 = 0x18;
    const REG_QUEUE_ENABLE_AND_NOTIFY_OFF: u64 = 0x1C;
    const REG_QUEUE_DESC_LOW: u64 = 0x20;
    const REG_QUEUE_DRIVER_LOW: u64 = 0x28;
    const REG_QUEUE_DEVICE_LOW: u64 = 0x30;
    const REG_MSIX_CONFIG_AND_QUEUE_COUNT: u64 = 0x10;
    const NOTIFY_OFFSET: u64 = 0x40;
    const ISR_OFFSET: u64 = 0x38;
    const MSIX_CAP_OFFSET: u64 = 0x90;
    const MSIX_CONTROL_OFFSET: u64 = 0x92;
    const MSIX_ENABLE_BIT: u64 = 1 << 15;
    const MSI_INTID: u32 = 65;

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x40_0000));
    let mut pci_bus = PciBus::new("pci0");
    let (endpoint, bar0, bar4) = build_virtio_pci_rng_pair(BAR0_BASE, 0x1234_5678).unwrap();
    pci_bus
        .attach_endpoint(Bdf::new(0, 1, 0), Box::new(endpoint))
        .unwrap();
    sys_mem.add_device(0x3000_0000, Box::new(pci_bus));
    sys_mem.add_device(BAR0_BASE, Box::new(bar0));
    sys_mem.add_device(BAR4_BASE, Box::new(bar4));

    let (_gicd, _giccs, irq_lines, gic_state) = build_gicv2_mp(128, 1);
    {
        let mut gic = gic_state.lock().unwrap();
        gic.dist.dist_ctlr = 1;
        gic.cpus[0].cpu_ctlr = 1;
        gic.dist.enabled[(MSI_INTID / 32) as usize] |= 1u32 << (MSI_INTID & 31);
        gic.dist.targets[MSI_INTID as usize] = 1;
        gic.dist.priority[MSI_INTID as usize] = 0x40;
    }

    // Single write-only descriptor for 32 bytes of entropy.
    sys_mem
        .write(DESC_BASE, 8, DATA_BASE, AccessType::Store)
        .unwrap();
    sys_mem
        .write(DESC_BASE + 8, 4, 32, AccessType::Store)
        .unwrap();
    sys_mem
        .write(DESC_BASE + 12, 2, 0x2, AccessType::Store)
        .unwrap();
    sys_mem
        .write(DESC_BASE + 14, 2, 0, AccessType::Store)
        .unwrap();
    sys_mem
        .write(AVAIL_BASE + 4, 2, 0, AccessType::Store)
        .unwrap();
    sys_mem
        .write(AVAIL_BASE + 2, 2, 1, AccessType::Store)
        .unwrap();

    let mut tlb = Tlb::new();
    let mut decode_cache = Aarch64DecodeCache::new();
    let mut page_table_tracker = PageTableTracker::default();
    let a64 = Aarch64ArchState::new();
    let pci_msi = arm_virt::build_arm_virt_gicv2_pci_msi_emitter(Arc::clone(&gic_state));
    {
        let mut mem = TranslatingMem::new(
            &mut sys_mem,
            MmuConfig::from_arch(&a64),
            &mut tlb,
            &mut decode_cache,
            &mut page_table_tracker,
            None,
            Some(&pci_msi),
        );

        // Program MSI-X: enable, config vector=0, queue0 vector=1, vector1 masked,
        // vector1 message data = MSI_INTID.
        mem.write(
            0x3000_0000 + (1u64 << 15) + MSIX_CONTROL_OFFSET,
            2,
            MSIX_ENABLE_BIT,
            AccessType::Store,
        )
        .unwrap();
        let msix_cap = mem
            .read(
                0x3000_0000 + (1u64 << 15) + MSIX_CAP_OFFSET,
                1,
                AccessType::Load,
            )
            .unwrap();
        assert_eq!(msix_cap, 0x11);
        mem.write(BAR4_BASE + 0x10, 4, PCIE_MSI_ADDR, AccessType::Store)
            .unwrap();
        mem.write(BAR4_BASE + 0x18, 4, MSI_INTID as u64, AccessType::Store)
            .unwrap();
        mem.write(BAR4_BASE + 0x1C, 4, 0, AccessType::Store)
            .unwrap();
        mem.write(
            BAR0_BASE + REG_MSIX_CONFIG_AND_QUEUE_COUNT,
            4,
            0,
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_SIZE_AND_VECTOR,
            4,
            QUEUE_SIZE as u64,
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_SIZE_AND_VECTOR,
            4,
            QUEUE_SIZE as u64 | (1u64 << 16),
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_DESC_LOW,
            4,
            DESC_BASE,
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_DRIVER_LOW,
            4,
            AVAIL_BASE,
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_DEVICE_LOW,
            4,
            USED_BASE,
            AccessType::Store,
        )
        .unwrap();
        mem.write(
            BAR0_BASE + REG_QUEUE_ENABLE_AND_NOTIFY_OFF,
            4,
            1,
            AccessType::Store,
        )
        .unwrap();
        mem.write(BAR0_BASE + NOTIFY_OFFSET, 4, 0, AccessType::Store)
            .unwrap();
        let isr = mem
            .read(BAR0_BASE + ISR_OFFSET, 4, AccessType::Load)
            .unwrap();
        assert_eq!(isr, 1);
        let isr_cleared = mem
            .read(BAR0_BASE + ISR_OFFSET, 4, AccessType::Load)
            .unwrap();
        assert_eq!(isr_cleared, 0);
    }

    let used_idx = sys_mem.read(USED_BASE + 2, 2, AccessType::Load).unwrap();
    assert_eq!(used_idx, 1);
    let used_len = sys_mem.read(USED_BASE + 8, 4, AccessType::Load).unwrap();
    assert_eq!(used_len, 32);
    let any_nonzero =
        (0..32).any(|i| sys_mem.read(DATA_BASE + i, 1, AccessType::Load).unwrap() != 0);
    assert!(any_nonzero, "guest entropy buffer should be populated");
    assert!(
        irq_lines[0].load(Ordering::Relaxed),
        "MSI-X queue notification should raise a real GIC irq line"
    );
}

#[test]
fn translating_mem_splits_cross_page_store() {
    let (mut a64, mut sys_mem, mut fs, _probes, _plugins) = make_fs_env();
    let page0_va = 0x0000_0000_0000_4000u64;
    let page1_va = 0x0000_0000_0000_5000u64;
    let page0_pa = 0x120_000u64;
    let page1_pa = 0x340_000u64;
    let l2_table = 0x41_000u64;
    let l3_table = 0x42_000u64;

    a64.current_el = 0;
    a64.sctlr_el1 = 1;
    a64.tcr_el1 = 25 | (25 << 16);
    a64.ttbr0_el1 = 0x40_000;

    map_l3_page(
        &mut sys_mem,
        a64.ttbr0_el1,
        l2_table,
        l3_table,
        page0_va,
        page0_pa,
        (1 << 10) | (0b01 << 6),
    );
    map_l3_leaf(
        &mut sys_mem,
        l3_table,
        page1_va,
        page1_pa,
        (1 << 10) | (0b01 << 6),
    );

    let mut mem = TranslatingMem::new(
        &mut sys_mem,
        MmuConfig::from_arch(&a64),
        &mut fs.tlb,
        &mut fs.decode_cache,
        &mut fs.page_table_tracker,
        None,
        None,
    );

    mem.write(
        page0_va + 0xFFC,
        8,
        0x1122_3344_5566_7788,
        AccessType::Store,
    )
    .unwrap();

    assert_eq!(
        mem.sys_mem
            .read(page0_pa + 0xFFC, 4, AccessType::Load)
            .unwrap(),
        0x5566_7788
    );
    assert_eq!(
        mem.sys_mem.read(page1_pa, 4, AccessType::Load).unwrap(),
        0x1122_3344
    );
}
