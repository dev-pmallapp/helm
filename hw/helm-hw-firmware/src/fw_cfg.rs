//! Minimal `fw_cfg` MMIO device for `arm-virt`.

use std::collections::BTreeMap;

use helm_core::{ByteMem, MemInterface};
use helm_devices::Device;

const DATA_REG: u64 = 0x00;
const SELECTOR_REG: u64 = 0x08;
const DMA_REG: u64 = 0x10;
const DMA_REG_END: u64 = DMA_REG + 7;
const REGION_SIZE: u64 = 0x18;

/// QEMU fw_cfg DMA control bits (`docs/specs/fw_cfg.txt` in QEMU).
const DMA_CTL_ERROR: u32 = 1 << 0;
const DMA_CTL_READ: u32 = 1 << 1;
const DMA_CTL_SKIP: u32 = 1 << 2;
const DMA_CTL_SELECT: u32 = 1 << 3;
const DMA_CTL_WRITE: u32 = 1 << 4;

/// QEMU-compatible selector for the signature entry.
pub const FW_CFG_SIGNATURE: u16 = 0x0000;
/// QEMU-compatible selector for the interface ID entry.
pub const FW_CFG_ID: u16 = 0x0001;
/// `FW_CFG_ID` capability bits: traditional interface + DMA interface.
const FW_CFG_VERSION_TRADITIONAL: u32 = 1 << 0;
const FW_CFG_VERSION_DMA: u32 = 1 << 1;
/// QEMU-compatible selector for the CPU-count entry.
pub const FW_CFG_NB_CPUS: u16 = 0x0005;

/// Minimal MMIO `fw_cfg` device.
pub struct FwCfgMmio {
    selector: u16,
    cursor: usize,
    entries: BTreeMap<u16, Vec<u8>>,
    /// Guest-physical address of a `FWCfgDmaAccess` descriptor the guest
    /// wrote to the DMA register, awaiting `service_dma()`.
    pending_dma: Option<u64>,
    /// Aggregate counters (data_reads, selector_writes,
    /// dma_writes). `Clone`-cheap PerfCounter handles, ZST when
    /// `helm-stats/stats` is off.
    pub stats: helm_stats::FwCfgStats,
}

impl FwCfgMmio {
    /// Create a new `fw_cfg` device with the standard minimal entry set.
    pub fn new(num_cpus: usize) -> Self {
        let mut entries = BTreeMap::new();
        entries.insert(FW_CFG_SIGNATURE, b"QEMU".to_vec());
        // FW_CFG_ID and FW_CFG_NB_CPUS are scalar entries, which QEMU stores
        // little-endian (`fw_cfg_add_i32` etc. use `cpu_to_le32`); guests
        // fetch them via DMA (a verbatim byte-for-byte copy into a native
        // integer) and convert with `le32toh`. This is unlike byte-string
        // entries such as the signature above, which travel unmodified.
        entries.insert(
            FW_CFG_ID,
            (FW_CFG_VERSION_TRADITIONAL | FW_CFG_VERSION_DMA)
                .to_le_bytes()
                .to_vec(),
        );
        entries.insert(FW_CFG_NB_CPUS, (num_cpus as u32).to_le_bytes().to_vec());
        Self {
            selector: FW_CFG_SIGNATURE,
            cursor: 0,
            entries,
            pending_dma: None,
            stats: helm_stats::FwCfgStats::new(),
        }
    }

    fn selected_entry(&self) -> Option<&[u8]> {
        self.entries.get(&self.selector).map(Vec::as_slice)
    }

    fn read_data(&mut self, size: usize) -> u64 {
        let mut value = 0u64;
        for _ in 0..size {
            let byte = self
                .selected_entry()
                .and_then(|entry| entry.get(self.cursor).copied())
                .unwrap_or(0);
            self.cursor = self.cursor.saturating_add(1);
            value = (value << 8) | u64::from(byte);
        }
        value
    }

    /// Execute the DMA request described by the descriptor at `desc_addr`
    /// (the `FWCfgDmaAccess{control, length, address}` struct, all fields
    /// big-endian per the QEMU fw_cfg DMA protocol) and write the resulting
    /// status word back to the descriptor's `control` field, which is what
    /// guest firmware busy-polls for completion.
    fn run_dma(&mut self, desc_addr: u64, mem: &mut dyn MemInterface) {
        let mut hdr = [0u8; 16];
        if mem.read_bytes(desc_addr, &mut hdr).is_err() {
            return;
        }
        let control = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let length = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
        let address = u64::from_be_bytes(hdr[8..16].try_into().unwrap());

        if control & DMA_CTL_SELECT != 0 {
            self.selector = (control >> 16) as u16;
            self.cursor = 0;
        }

        let mut status = 0u32;
        if control & DMA_CTL_READ != 0 {
            let mut buf = vec![0u8; length];
            for byte in &mut buf {
                *byte = self.read_data(1) as u8;
            }
            if mem.write_bytes(address, &buf).is_err() {
                status |= DMA_CTL_ERROR;
            }
        } else if control & DMA_CTL_WRITE != 0 {
            // No fw_cfg entry in this minimal device accepts guest-supplied
            // data; report an error rather than silently discarding it.
            status |= DMA_CTL_ERROR;
        } else if control & DMA_CTL_SKIP != 0 {
            self.cursor = self.cursor.saturating_add(length);
        }

        // Completion signal: write the status word back over the
        // descriptor's `control` field, big-endian, which is the exact
        // word the guest is busy-polling.
        let _ = mem.write_bytes(desc_addr, &status.to_be_bytes());
    }
}

impl Device for FwCfgMmio {
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        match offset {
            DATA_REG => {
                self.stats.data_reads.inc();
                self.read_data(size)
            }
            SELECTOR_REG => u64::from(self.selector.swap_bytes()),
            DMA_REG..=DMA_REG_END => 0,
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, size: usize, val: u64) {
        match offset {
            SELECTOR_REG => {
                self.stats.selector_writes.inc();
                // Like DMA_REG, this register is big-endian per the QEMU
                // fw_cfg spec; the guest byte-swaps before storing, so `val`
                // (delivered in the CPU's native little-endian order) needs
                // swapping back to get the intended selector.
                self.selector = (val as u16).swap_bytes();
                self.cursor = 0;
            }
            DMA_REG => {
                self.stats.dma_writes.inc();
                // The QEMU fw_cfg DMA protocol triggers on a single 64-bit
                // big-endian write of the descriptor's physical address.
                // `val` holds it in the CPU's native (little-endian) word
                // order, so the address is `val`'s byte-swapped form.
                if size == 8 {
                    self.pending_dma = Some(val.swap_bytes());
                }
            }
            DATA_REG | DMA_REG..=DMA_REG_END => {}
            _ => {}
        }
    }

    fn region_size(&self) -> u64 {
        REGION_SIZE
    }

    fn service_dma(&mut self, mem: &mut dyn MemInterface) {
        if let Some(desc_addr) = self.pending_dma.take() {
            self.run_dma(desc_addr, mem);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use helm_core::AccessType;
    use helm_memory::{FlatMem, HelmAddressSpace};

    /// `SELECTOR_REG` is big-endian per the QEMU fw_cfg spec; real guest
    /// code byte-swaps the selector before storing it. Tests must do the
    /// same rather than writing the selector's native value directly.
    fn select(fw_cfg: &mut FwCfgMmio, selector: u16) {
        fw_cfg.write(SELECTOR_REG, 2, u64::from(selector.swap_bytes()));
    }

    #[test]
    fn signature_stream_reads_qemu_magic() {
        let mut fw_cfg = FwCfgMmio::new(4);
        select(&mut fw_cfg, FW_CFG_SIGNATURE);
        assert_eq!(fw_cfg.read(DATA_REG, 1), u64::from(b'Q'));
        assert_eq!(fw_cfg.read(DATA_REG, 1), u64::from(b'E'));
        assert_eq!(fw_cfg.read(DATA_REG, 2), u64::from(0x4D55u16));
    }

    #[test]
    fn cpu_count_entry_resets_cursor_on_selector_write() {
        // FW_CFG_NB_CPUS is stored little-endian (see `FwCfgMmio::new`);
        // `read_data`'s multi-byte composition is big-endian (first byte
        // read becomes the MSB), a helm-ng-internal convenience for direct
        // multi-byte MMIO word access that no real guest exercises for
        // scalar entries (they always fetch these via DMA — see
        // `dma_read_transfers_entry_and_clears_control_on_completion`), so a
        // direct 4-byte read of an LE-stored value comes back byte-reversed.
        let mut fw_cfg = FwCfgMmio::new(8);
        select(&mut fw_cfg, FW_CFG_NB_CPUS);
        assert_eq!(fw_cfg.read(DATA_REG, 4), 8u64 << 24);
        select(&mut fw_cfg, FW_CFG_NB_CPUS);
        assert_eq!(fw_cfg.read(DATA_REG, 4), 8u64 << 24);
    }

    #[test]
    fn id_entry_advertises_dma_support() {
        // Real guests (e.g. the L4Re bootstrap) fetch FW_CFG_ID exclusively
        // via DMA and interpret the result with `le32toh`, so the meaningful
        // regression check is the DMA path — a real bug here (values were
        // previously stored big-endian) made this feature bit invisible to
        // guests and sent the L4Re bootstrap into its DMA-unsupported panic.
        let ram = FlatMem::new(0x4000_0000, 0x1000);
        let mut sys = HelmAddressSpace::new(ram);
        let fw_cfg_idx = sys.add_device(0x0902_0000, Box::new(FwCfgMmio::new(1)));

        select(
            sys.device_as_mut::<FwCfgMmio>(fw_cfg_idx).unwrap(),
            FW_CFG_ID,
        );

        let desc_addr = 0x4000_0100u64;
        let dest_addr = 0x4000_0200u64;
        const CTL_READ: u32 = 1 << 1;
        sys.write_bytes(desc_addr, &CTL_READ.to_be_bytes()).unwrap();
        sys.write_bytes(desc_addr + 4, &4u32.to_be_bytes()).unwrap();
        sys.write_bytes(desc_addr + 8, &dest_addr.to_be_bytes())
            .unwrap();
        sys.write(0x0902_0010, 8, desc_addr.swap_bytes(), AccessType::Store)
            .unwrap();

        let mut transferred = [0u8; 4];
        sys.read_bytes(dest_addr, &mut transferred).unwrap();
        let features = u32::from_le_bytes(transferred);
        assert_eq!(features & FW_CFG_VERSION_DMA, FW_CFG_VERSION_DMA);
    }

    /// End-to-end DMA read through a real `HelmAddressSpace`, mirroring what
    /// guest firmware does: select an entry, write a `FWCfgDmaAccess`
    /// descriptor (control/length/address, big-endian) to RAM, then write
    /// the descriptor's address (also big-endian) to the DMA register.
    #[test]
    fn dma_read_transfers_entry_and_clears_control_on_completion() {
        let ram = FlatMem::new(0x4000_0000, 0x1000);
        let mut sys = HelmAddressSpace::new(ram);
        let fw_cfg_idx = sys.add_device(0x0902_0000, Box::new(FwCfgMmio::new(4)));

        select(
            sys.device_as_mut::<FwCfgMmio>(fw_cfg_idx).unwrap(),
            FW_CFG_NB_CPUS,
        );

        let desc_addr = 0x4000_0100u64;
        let dest_addr = 0x4000_0200u64;
        const CTL_READ: u32 = 1 << 1;

        // Descriptor fields are big-endian in guest memory, per spec.
        sys.write_bytes(desc_addr, &CTL_READ.to_be_bytes()).unwrap();
        sys.write_bytes(desc_addr + 4, &4u32.to_be_bytes()).unwrap();
        sys.write_bytes(desc_addr + 8, &dest_addr.to_be_bytes())
            .unwrap();

        sys.write(0x0902_0010, 8, desc_addr.swap_bytes(), AccessType::Store)
            .unwrap();

        let control_after = sys.read(desc_addr, 4, AccessType::Load).unwrap();
        assert_eq!(control_after, 0, "control word must be cleared on success");

        let mut transferred = [0u8; 4];
        sys.read_bytes(dest_addr, &mut transferred).unwrap();
        // FW_CFG_NB_CPUS is a little-endian scalar (see `FwCfgMmio::new`);
        // DMA copies its bytes verbatim into guest memory.
        assert_eq!(u32::from_le_bytes(transferred), 4);
    }
}
