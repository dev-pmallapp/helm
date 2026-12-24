//! VirtIO device backend trait and MMIO transport.
//!
//! The VirtIO subsystem is split into two layers:
//!
//! - **Protocol** ([`proto`]): MMIO transport, split-ring virtqueue processor,
//!   and feature/device-type constants shared by all backends.
//! - **Backends**: concrete device implementations, one module per device class.
//!
//! | Module        | Device          | VirtIO type |
//! |---------------|-----------------|-------------|
//! | [`blk`]       | Block storage   | 2           |
//! | [`net`]       | Network card    | 1           |
//! | [`console`]   | Serial console  | 3           |
//! | [`rng`]       | Entropy source  | 4           |
//! | [`p9`]        | 9P host share   | 9           |

use crate::proto::virtqueue::VirtQueue;
use helm_core::ByteMem;
use std::any::Any;

// ── Protocol layer ──────────────────────────────────────────────────────────

pub mod pci;
pub mod proto;

// ── Device backends ─────────────────────────────────────────────────────────

pub mod blk;
pub mod console;
pub mod net;
pub mod p9;
pub mod rng;

/// Interrupt-producing outcomes from one pending transport processing pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VirtioPendingEvents {
    /// Queue activity completed and should raise a used-buffer interrupt.
    pub queue_irq: bool,
    /// Device config changed and should raise a config interrupt.
    pub config_irq: bool,
    /// Backend detected a fatal queue/guest-memory fault and wants the
    /// transport to latch FAILED.
    pub failed: bool,
}

// ── VirtioBackend trait ─────────────────────────────────────────────────────

/// Backend trait for VirtIO devices.
///
/// Each VirtIO device type (block, network, console, etc.) implements
/// this trait. The [`proto::transport::VirtioMmioTransport`] and
/// [`pci::VirtioPciBar0Device`] call these methods during device operation.
///
/// # Size handling
///
/// Backends are **word-oriented by design**: [`read_config`](Self::read_config)
/// and [`write_config`](Self::write_config) always operate on naturally-aligned
/// 32-bit words. Sub-word extraction (byte, half-word reads) and merging
/// (narrow writes) are handled entirely by the transport layer using
/// [`extract_subword`](helm_devices::extract_subword) and
/// [`merge_subword`](helm_devices::merge_subword). This means backends never
/// need to inspect the guest access width.
pub trait VirtioBackend: Send + Any {
    /// Return the VirtIO device type ID (e.g., 1 = net, 2 = block).
    fn device_type(&self) -> u32;

    /// Return the vendor ID (typically 0x554D4551 for QEMU-style devices).
    fn vendor_id(&self) -> u32;

    /// Return the full 64-bit device feature flags.
    fn device_features(&self) -> u64;

    /// Return the maximum queue size for the given queue index.
    ///
    /// Returns 0 if the queue index is not supported by this device.
    fn queue_max_size(&self, queue: usize) -> u32;

    /// Called when the driver writes to the queue notification register.
    ///
    /// The backend should process available buffers in the given queue.
    /// If `mem` is provided, the backend can directly read/write guest memory.
    /// If `None`, the backend should set a pending flag and defer processing.
    fn queue_notify(&mut self, queue: usize, mem: Option<&mut dyn ByteMem>);

    /// Read a 32-bit value from device-specific config space at `offset`.
    ///
    /// `offset` is always word-aligned (low 2 bits clear). Sub-word extraction
    /// for narrow guest accesses (byte, half-word) is handled by the transport
    /// layer (MMIO or PCI) via `extract_subword` before calling this method,
    /// so backends always operate on full 32-bit words.
    fn read_config(&self, offset: u32) -> u32;

    /// Write a 32-bit value to device-specific config space at `offset`.
    ///
    /// `offset` is always word-aligned. Sub-word merging for narrow guest
    /// writes is handled by the transport layer via `merge_subword`, so
    /// `val` is always a complete 32-bit word with the narrow write already
    /// merged into the previous register value.
    fn write_config(&mut self, offset: u32, val: u32);

    /// Reset the device to its initial state.
    fn reset(&mut self);

    /// Process any transport-level pending work against guest memory.
    ///
    /// This is used by transports that decouple queue notification from queue
    /// execution. Backends that only latch a notify bit can override this to
    /// walk the virtqueue and complete requests once the caller can provide the
    /// active guest memory surface.
    fn process_pending(
        &mut self,
        _mem: &mut dyn ByteMem,
        _queues: &mut [VirtQueue],
    ) -> VirtioPendingEvents {
        VirtioPendingEvents::default()
    }

    /// Downcast hook for transport and test helpers that need backend-specific access.
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

#[cfg(test)]
mod tests {
    use std::any::Any;

    use super::proto::features::*;
    use super::proto::transport::VirtioMmioTransport;
    use super::VirtioBackend;
    use helm_core::ByteMem;

    struct TestBackend {
        reset_count: u32,
        notify_count: u32,
    }

    impl TestBackend {
        fn new() -> Self {
            Self {
                reset_count: 0,
                notify_count: 0,
            }
        }
    }

    impl VirtioBackend for TestBackend {
        fn device_type(&self) -> u32 {
            VIRTIO_DEVICE_BLK
        }
        fn vendor_id(&self) -> u32 {
            VIRTIO_VENDOR_ID as u32
        }
        fn device_features(&self) -> u64 {
            VIRTIO_F_VERSION_1 | VIRTIO_BLK_F_SIZE_MAX
        }
        fn queue_max_size(&self, _queue: usize) -> u32 {
            128
        }
        fn queue_notify(&mut self, _queue: usize, _mem: Option<&mut dyn ByteMem>) {
            self.notify_count += 1;
        }
        fn read_config(&self, _offset: u32) -> u32 {
            0
        }
        fn write_config(&mut self, _offset: u32, _val: u32) {}
        fn reset(&mut self) {
            self.reset_count += 1;
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[test]
    fn backend_creates_transport() {
        use helm_devices::Device;

        let backend = TestBackend::new();
        let mut transport = VirtioMmioTransport::new(Box::new(backend));

        // Should read magic
        assert_eq!(transport.read(0x000, 4), 0x74726976);
        // Device type should be block (2)
        assert_eq!(transport.read(0x008, 4), VIRTIO_DEVICE_BLK as u64);
    }
}
