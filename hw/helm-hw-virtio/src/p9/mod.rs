//! VirtIO 9P transport: share a host directory with the guest (`-virtfs`).
//!
//! The guest mounts it with
//! `mount -t 9p -o trans=virtio,version=9p2000.L <mount_tag> /mnt`.
//!
//! - **Device**: virtio device type 9, feature `VIRTIO_9P_MOUNT_TAG`, config
//!   space `{ le16 tag_len; u8 tag[tag_len] }`, one request queue.
//! - **Server**: [`server::P9Server`] speaks 9P2000.L over a
//!   [`host::HostFs`] confined to the share root (see [`host`] for the threat
//!   model).
//! - **Synchronous**: each request is answered inside
//!   [`VirtioBackend::process_pending`], which the transport runs right after
//!   the guest's queue-notify write. No thread, no deferred work.
//! - **Not checkpointable**: open host files cannot be saved; see
//!   [`server::P9Server`].
//!
//! The device knows neither its base address nor its interrupt (design rules
//! 4 and 5): the PCI transport and the platform own both.

pub mod host;
pub mod server;
pub mod wire;

use std::io;
use std::path::Path;

use crate::proto::features::{VIRTIO_9P_F_MOUNT_TAG, VIRTIO_DEVICE_9P, VIRTIO_F_VERSION_1};
use crate::proto::virtqueue::VirtQueue;
use crate::{VirtioBackend, VirtioPendingEvents};
use helm_core::ByteMem;
use helm_diag::sim_warn;

pub use host::HostFs;
pub use server::P9Server;

/// Queue depth of the single request queue.
const QUEUE_SIZE: u32 = 128;
/// Longest mount tag Linux accepts (`MAX_TAG_LEN` is a `u16`, but a tag is a
/// short identifier; 9P's own `-o` parsing limits it far below this).
pub const MAX_TAG_LEN: usize = 255;

/// Errors building a [`Virtio9p`].
#[derive(Debug, thiserror::Error)]
pub enum Virtio9pError {
    /// The mount tag is empty, too long, or not printable ASCII.
    #[error("invalid 9p mount tag {0:?}: must be 1..=255 printable ASCII bytes without spaces")]
    BadTag(String),
    /// The share root could not be opened as a directory.
    #[error("cannot open 9p share root {path}: {source}")]
    Root {
        /// The host path given.
        path: String,
        /// The host error.
        source: io::Error,
    },
}

/// VirtIO 9P device backend.
pub struct Virtio9p {
    tag: Vec<u8>,
    server: P9Server,
    notify_pending: bool,
}

impl Virtio9p {
    /// Share the host directory `root` under `mount_tag`. With `read_only`,
    /// every mutating request fails with `EROFS`.
    pub fn new(root: &Path, mount_tag: &str, read_only: bool) -> Result<Self, Virtio9pError> {
        let ok = !mount_tag.is_empty()
            && mount_tag.len() <= MAX_TAG_LEN
            && mount_tag.bytes().all(|b| b.is_ascii_graphic());
        if !ok {
            return Err(Virtio9pError::BadTag(mount_tag.to_owned()));
        }
        let fs = HostFs::open(root).map_err(|source| Virtio9pError::Root {
            path: root.display().to_string(),
            source,
        })?;
        Ok(Self {
            tag: mount_tag.as_bytes().to_vec(),
            server: P9Server::new(fs, read_only),
            notify_pending: false,
        })
    }

    /// The 9P server (tests and diagnostics).
    pub fn server(&self) -> &P9Server {
        &self.server
    }

    fn config_byte(&self, offset: usize) -> u8 {
        let len = self.tag.len() as u16;
        match offset {
            0 => len as u8,
            1 => (len >> 8) as u8,
            n => self.tag.get(n - 2).copied().unwrap_or(0),
        }
    }

    /// Serve one descriptor chain; returns the number of reply bytes written.
    fn serve_chain(
        &mut self,
        mem: &mut dyn ByteMem,
        chain: &[(u64, u32, bool)],
    ) -> Result<u32, String> {
        let msize = self.server.msize() as usize;
        let mut req = Vec::new();
        let mut reply_room = 0usize;
        for &(addr, len, is_write) in chain {
            if is_write {
                reply_room = reply_room.saturating_add(len as usize);
                continue;
            }
            let take = (len as usize).min(msize.saturating_sub(req.len()));
            if take == 0 {
                continue;
            }
            let start = req.len();
            req.resize(start + take, 0);
            mem.read_bytes(addr, &mut req[start..])
                .map_err(|e| format!("guest read addr={addr:#x}: {e}"))?;
        }
        let reply = self.server.handle(&req, reply_room);
        let mut done = 0usize;
        for &(addr, len, is_write) in chain {
            if !is_write || done == reply.len() {
                continue;
            }
            let n = (len as usize).min(reply.len() - done);
            mem.write_bytes(addr, &reply[done..done + n])
                .map_err(|e| format!("guest write addr={addr:#x}: {e}"))?;
            done += n;
        }
        Ok(done as u32)
    }
}

impl VirtioBackend for Virtio9p {
    fn device_type(&self) -> u32 {
        VIRTIO_DEVICE_9P
    }

    fn vendor_id(&self) -> u32 {
        crate::proto::features::VIRTIO_VENDOR_ID as u32
    }

    fn device_features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_9P_F_MOUNT_TAG
    }

    fn queue_max_size(&self, queue: usize) -> u32 {
        if queue == 0 {
            QUEUE_SIZE
        } else {
            0
        }
    }

    fn queue_notify(&mut self, _queue: usize, _mem: Option<&mut dyn ByteMem>) {
        self.notify_pending = true;
    }

    fn read_config(&self, offset: u32) -> u32 {
        let base = offset as usize;
        u32::from_le_bytes([
            self.config_byte(base),
            self.config_byte(base + 1),
            self.config_byte(base + 2),
            self.config_byte(base + 3),
        ])
    }

    fn write_config(&mut self, _offset: u32, _val: u32) {}

    fn reset(&mut self) {
        self.notify_pending = false;
        self.server.reset();
    }

    fn process_pending(
        &mut self,
        mem: &mut dyn ByteMem,
        queues: &mut [VirtQueue],
    ) -> VirtioPendingEvents {
        if !std::mem::take(&mut self.notify_pending) {
            return VirtioPendingEvents::default();
        }
        let Some(queue) = queues.get_mut(0) else {
            return VirtioPendingEvents::default();
        };
        let mut queue_irq = false;
        let mut failed = false;
        loop {
            let head = match queue.pop_chain(mem) {
                Ok(Some(head)) => head,
                Ok(None) => break,
                Err(err) => {
                    sim_warn!(component = "virtio-9p", "queue 0 pop_chain failed: {err}");
                    failed = true;
                    break;
                }
            };
            let chain = match queue.collect_chain(mem, head) {
                Ok(chain) => chain,
                Err(err) => {
                    sim_warn!(
                        component = "virtio-9p",
                        "queue 0 collect_chain failed head={head}: {err}"
                    );
                    failed = true;
                    break;
                }
            };
            let written = match self.serve_chain(mem, &chain) {
                Ok(n) => n,
                Err(err) => {
                    sim_warn!(component = "virtio-9p", "queue 0 head={head}: {err}");
                    failed = true;
                    break;
                }
            };
            match queue.push_used(mem, head, written) {
                Ok(raise) => queue_irq |= raise,
                Err(err) => {
                    sim_warn!(
                        component = "virtio-9p",
                        "queue 0 push_used failed head={head}: {err}"
                    );
                    failed = true;
                    break;
                }
            }
        }
        VirtioPendingEvents {
            queue_irq,
            config_irq: false,
            failed,
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests;
