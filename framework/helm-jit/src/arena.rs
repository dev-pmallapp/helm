//! Shared code arena for JIT-compiled blocks.
//!
//! One mapping holds every block and trace the dynasm backends emit. Blocks are bump-allocated; nothing is
//! freed individually. When the arena fills, the runtime drops every block and
//! calls [`CodeArena::reset`] (QEMU's policy).
//!
//! # Memory modes
//!
//! [`CodeMemory::Rwx`] (the default) is one anonymous mapping that is readable,
//! writable and executable. [`CodeMemory::SplitWx`] maps one `memfd` twice, a
//! read+write view and a read+execute view, so no address is ever writable and
//! executable at once (QEMU's `-accel tcg,split-wx=on`, issue #107). It works
//! under SELinux `deny_execmem`, and fails where `vm.memfd_noexec=2`. A
//! split-wx arena that cannot be set up is an error: it never falls back to
//! RWX silently.
//!
//! # Why RWX is the default
//!
//! This is QEMU's default and the decision taken in issue #105. Mapping every
//! block separately and toggling its protection around each chain patch cost
//! about 9% of host time in syscalls. The price is that the memory is never
//! write-protected while it is executable, and that the mapping needs the
//! "execmem" permission, which helm's JIT already needs.
//!
//! # The `writable` seam
//!
//! [`CodeArena::writable`] is the only way any code writes into the arena:
//! block install, stencil hole patching, chain patches and unlinks all go
//! through it (directly or via [`CodeArena::write`]). Here it returns its
//! argument unchanged in RWX mode and `rx + (rw_base - rx_base)` in split-wx
//! mode. Everything that executes, reads or computes addresses (entries,
//! `jmp rel32` offsets, [`CodeArena::contains`]) uses the RX address.
//!
//! x86-64 keeps instruction fetch coherent with stores, so no cache flush is
//! needed after a write.

#![allow(unsafe_code, missing_docs)]

use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

/// x86-64 near return instruction (`ret`).
const X86_RET_OPCODE: u8 = 0xC3;

/// Default arena capacity in bytes (64 MiB).
pub const DEFAULT_ARENA_CAPACITY: usize = 64 * 1024 * 1024;

/// Capacity of the arena an engine's JIT runtime shares between its tiers
/// (1 GiB, QEMU's default code buffer for system emulation on 64-bit hosts).
///
/// A full arena is flushed wholesale, discarding the working set, so it must
/// be large enough that this is rare: a 64 MiB arena filled 7 times in the
/// first 800M instructions of an Alpine boot and recompiled 1.8x as many
/// blocks (#105). `MAP_NORESERVE` means only touched pages cost memory, and
/// 1 GiB keeps every chain within `jmp rel32` reach.
pub const RUNTIME_ARENA_CAPACITY: usize = 1024 * 1024 * 1024;

/// Free space below which the runtime flushes a full arena before compiling:
/// well above the largest block, so a compile never half-fits.
pub const ARENA_FLUSH_MARGIN: usize = 1024 * 1024;

/// Alignment of every allocation.
const ALLOC_ALIGN: usize = 16;

/// How the arena's memory is mapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodeMemory {
    /// One mapping that is readable, writable and executable (QEMU's default).
    #[default]
    Rwx,
    /// Two views of one memfd: read+write and read+execute (QEMU's split-wx).
    SplitWx,
}

/// A bump-allocated region of executable memory shared by every compiled block.
pub struct CodeArena {
    rx_base: *mut u8,
    /// Base of the writable view; equals `rx_base` in [`CodeMemory::Rwx`].
    rw_base: *mut u8,
    mode: CodeMemory,
    capacity: usize,
    cursor: AtomicUsize,
    generation: AtomicU64,
}

// SAFETY: the mapping is private to the arena and unmapped only in `Drop`.
// Engines use an arena from one thread; the atomics are for the type system.
unsafe impl Send for CodeArena {}
unsafe impl Sync for CodeArena {}

/// A private arena for the convenience helpers and zero-argument constructors.
///
/// Lives here rather than in `dynasm` so code that builds without the dynasm
/// backend (the trace cache, the block cache's tests) can map one (#147).
pub(crate) fn private_arena(capacity: usize) -> Arc<CodeArena> {
    CodeArena::new(capacity).expect("CodeArena: mmap failed")
}

impl CodeArena {
    /// Map a new RWX arena of `capacity` bytes (rounded up to a multiple of 16).
    pub fn new(capacity: usize) -> io::Result<Arc<Self>> {
        Self::with_mode(capacity, CodeMemory::Rwx)
    }

    /// Map a new arena of `capacity` bytes (rounded up to a multiple of 16)
    /// with the given memory `mode`.
    pub fn with_mode(capacity: usize, mode: CodeMemory) -> io::Result<Arc<Self>> {
        let capacity = capacity.max(ALLOC_ALIGN).next_multiple_of(ALLOC_ALIGN);
        if mode == CodeMemory::SplitWx {
            return Self::new_split(capacity);
        }
        // SAFETY: anonymous private mapping; the result is checked below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                capacity,
                libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Arc::new(Self {
            rx_base: ptr.cast(),
            rw_base: ptr.cast(),
            mode: CodeMemory::Rwx,
            capacity,
            cursor: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
        }))
    }

    /// Map one memfd twice: read+write and read+execute.
    fn new_split(capacity: usize) -> io::Result<Arc<Self>> {
        fn step(what: &str) -> io::Error {
            let e = io::Error::last_os_error();
            io::Error::new(e.kind(), format!("split-wx: {what} failed: {e}"))
        }
        // SAFETY: plain syscalls; every result is checked, and everything
        // mapped on the way is released on each error path.
        unsafe {
            let fd = libc::memfd_create(c"helm-jit".as_ptr(), libc::MFD_CLOEXEC);
            if fd < 0 {
                return Err(step("memfd_create"));
            }
            if libc::ftruncate(fd, capacity as libc::off_t) != 0 {
                let e = step("ftruncate");
                libc::close(fd);
                return Err(e);
            }
            let rw = libc::mmap(
                std::ptr::null_mut(),
                capacity,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if rw == libc::MAP_FAILED {
                let e = step("mmap RW view");
                libc::close(fd);
                return Err(e);
            }
            let rx = libc::mmap(
                std::ptr::null_mut(),
                capacity,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if rx == libc::MAP_FAILED {
                let e = step("mmap RX view (vm.memfd_noexec?)");
                libc::munmap(rw, capacity);
                libc::close(fd);
                return Err(e);
            }
            // The mappings keep the file alive.
            libc::close(fd);
            Ok(Arc::new(Self {
                rx_base: rx.cast(),
                rw_base: rw.cast(),
                mode: CodeMemory::SplitWx,
                capacity,
                cursor: AtomicUsize::new(0),
                generation: AtomicU64::new(0),
            }))
        }
    }

    /// How this arena's memory is mapped.
    pub fn mode(&self) -> CodeMemory {
        self.mode
    }

    /// An arena of [`DEFAULT_ARENA_CAPACITY`] bytes.
    pub fn with_default_capacity() -> io::Result<Arc<Self>> {
        Self::new(DEFAULT_ARENA_CAPACITY)
    }

    /// Address the next successful [`CodeArena::alloc`] will return (the
    /// cursor, rounded up to 16 bytes). Lets an assembler target the exact
    /// address its output will live at.
    pub fn next_alloc_addr(&self) -> *const u8 {
        self.rx_base
            .wrapping_add(Self::align(self.cursor.load(Ordering::Relaxed)))
            .cast_const()
    }

    /// Reserve `len` bytes, 16-byte aligned. `None` if they do not fit; the
    /// arena is left untouched in that case.
    pub fn alloc(&self, len: usize) -> Option<*mut u8> {
        let start = Self::align(self.cursor.load(Ordering::Relaxed));
        let end = start.checked_add(len)?;
        if end > self.capacity {
            return None;
        }
        self.cursor.store(end, Ordering::Relaxed);
        Some(self.rx_base.wrapping_add(start))
    }

    /// Reserve room for `bytes` at `expected_rx` (the value
    /// [`CodeArena::next_alloc_addr`] returned before assembling) and copy
    /// them in. `None` if the arena is full.
    ///
    /// # Panics
    /// Panics if the allocation lands anywhere but `expected_rx`.
    pub fn install(&self, expected_rx: *const u8, bytes: &[u8]) -> Option<*const u8> {
        let rx = self.alloc(bytes.len())?;
        assert_eq!(
            rx.cast_const(),
            expected_rx,
            "CodeArena: block was assembled for another address"
        );
        self.write(rx, bytes);
        Some(rx.cast_const())
    }

    /// The address to store through in order to change the byte at `rx`.
    ///
    /// The only way code writes into the arena. Returns `rx` unchanged for an
    /// RWX arena and the address in the writable view for a split-wx one.
    #[inline]
    pub fn writable(&self, rx: *const u8) -> *mut u8 {
        let delta = (self.rw_base as usize).wrapping_sub(self.rx_base as usize);
        rx.cast_mut().wrapping_add(delta)
    }

    /// Copy `bytes` to `rx`.
    ///
    /// # Panics
    /// Panics unless `[rx, rx + bytes.len())` lies inside the allocated part
    /// of the arena.
    pub fn write(&self, rx: *const u8, bytes: &[u8]) {
        let base = self.rx_base as usize;
        let start = (rx as usize)
            .checked_sub(base)
            .expect("CodeArena::write below the arena");
        let end = start
            .checked_add(bytes.len())
            .expect("CodeArena::write length overflows");
        assert!(
            end <= self.cursor.load(Ordering::Relaxed),
            "CodeArena::write out of bounds: offset={start} len={} allocated={}",
            bytes.len(),
            self.cursor.load(Ordering::Relaxed)
        );
        // SAFETY: the range is inside the mapping and already allocated.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.writable(rx), bytes.len());
        }
    }

    /// Whether `ptr` points into the allocated part of the arena.
    pub fn contains(&self, ptr: *const u8) -> bool {
        let base = self.rx_base as usize;
        let p = ptr as usize;
        p >= base && p < base + self.cursor.load(Ordering::Relaxed)
    }

    /// Bytes still available (before alignment of the next allocation).
    pub fn remaining(&self) -> usize {
        self.capacity
            .saturating_sub(Self::align(self.cursor.load(Ordering::Relaxed)))
    }

    /// Free space under which the runtime flushes before compiling:
    /// [`ARENA_FLUSH_MARGIN`], clamped to a quarter of a small arena.
    pub fn flush_margin(&self) -> usize {
        ARENA_FLUSH_MARGIN.min(self.capacity / 4)
    }

    /// Whether the arena is too full to compile another block safely.
    pub fn needs_flush(&self) -> bool {
        self.remaining() < self.flush_margin()
    }

    /// Total size of the mapping.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of times the arena has been reset. A block compiled in an older
    /// generation points at memory that has been reused.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Discard every allocation: the cursor returns to the start and the
    /// generation advances. The caller must have dropped every block first.
    /// The mapping is kept as is.
    pub fn reset(&self) {
        self.cursor.store(0, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn align(n: usize) -> usize {
        (n + ALLOC_ALIGN - 1) & !(ALLOC_ALIGN - 1)
    }

    /// Offset that a `jmp rel32` at `site_rx` needs to reach `target_rx`, or
    /// `None` if the target is more than 2 GiB away.
    ///
    /// Blocks in one arena are always in reach of each other, but a block may
    /// be chained to code in another mapping (stencil blocks, tests).
    pub fn jmp_rel32(site_rx: *const u8, target_rx: *const u8) -> Option<i32> {
        // The offset counts from the end of the 5-byte instruction.
        let next = site_rx as i64 + 5;
        i32::try_from(target_rx as i64 - next).ok()
    }

    /// Write a direct `jmp rel32` at `site_rx`, with the offset
    /// [`CodeArena::jmp_rel32`] gave for this site.
    pub fn write_jmp_rel32(&self, site_rx: *const u8, rel: i32) {
        let mut patch = [0u8; 5];
        patch[0] = 0xE9; // JMP rel32
        patch[1..5].copy_from_slice(&rel.to_le_bytes());
        self.write(site_rx, &patch);
    }

    /// Restore the unlinked `ret + nop×4` sequence at `site_rx`.
    pub fn write_ret_nop4(&self, site_rx: *const u8) {
        self.write(site_rx, &[X86_RET_OPCODE, 0x90, 0x90, 0x90, 0x90]);
    }
}

impl Drop for CodeArena {
    fn drop(&mut self) {
        // SAFETY: the bases/capacity are exactly what `mmap` returned.
        unsafe {
            libc::munmap(self.rx_base.cast(), self.capacity);
            if self.mode == CodeMemory::SplitWx {
                libc::munmap(self.rw_base.cast(), self.capacity);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_is_16_byte_aligned_and_bumps() {
        let arena = CodeArena::new(4096).unwrap();
        let a = arena.alloc(5).unwrap();
        let b = arena.alloc(1).unwrap();
        assert_eq!(a as usize % 16, 0);
        assert_eq!(b as usize % 16, 0);
        assert_eq!(b as usize - a as usize, 16);
        assert_eq!(arena.next_alloc_addr(), (b as usize + 16) as *const u8);
    }

    #[test]
    fn alloc_returns_none_when_full_and_leaves_arena_untouched() {
        let arena = CodeArena::new(64).unwrap();
        assert!(arena.alloc(48).is_some());
        let before = arena.remaining();
        assert!(arena.alloc(17).is_none());
        assert_eq!(arena.remaining(), before);
        assert!(arena.alloc(16).is_some());
        assert!(arena.alloc(1).is_none());
    }

    #[test]
    #[should_panic(expected = "out of bounds")]
    fn write_outside_allocated_range_panics() {
        let arena = CodeArena::new(4096).unwrap();
        let p = arena.alloc(8).unwrap();
        arena.write(p, &[0u8; 9]);
    }

    #[test]
    fn reset_rewinds_cursor_and_bumps_generation() {
        let arena = CodeArena::new(4096).unwrap();
        let first = arena.alloc(100).unwrap();
        assert_eq!(arena.generation(), 0);
        arena.reset();
        assert_eq!(arena.generation(), 1);
        assert_eq!(arena.remaining(), arena.capacity());
        assert_eq!(arena.alloc(8).unwrap(), first);
    }

    #[test]
    fn rwx_writable_is_identity() {
        let arena = CodeArena::new(4096).unwrap();
        let p = arena.alloc(8).unwrap();
        assert_eq!(arena.writable(p), p);
        assert!(arena.contains(p));
        assert!(!arena.contains(std::ptr::null()));
    }

    #[test]
    fn code_written_into_the_arena_executes() {
        let arena = CodeArena::new(4096).unwrap();
        let rx = arena.alloc(6).unwrap();
        // mov eax, 42; ret
        arena.write(rx, &[0xB8, 42, 0, 0, 0, 0xC3]);
        let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(rx) };
        assert_eq!(f(), 42);
    }

    #[test]
    fn jump_and_unlink_patches_land_at_the_site() {
        let arena = CodeArena::new(4096).unwrap();
        let rx = arena.alloc(5).unwrap();
        arena.write_jmp_rel32(rx, 0x0102_0304);
        let bytes = unsafe { std::slice::from_raw_parts(rx, 5) };
        assert_eq!(bytes, [0xE9, 4, 3, 2, 1]);
        arena.write_ret_nop4(rx);
        let bytes = unsafe { std::slice::from_raw_parts(rx, 5) };
        assert_eq!(bytes, [X86_RET_OPCODE, 0x90, 0x90, 0x90, 0x90]);
    }

    /// Permissions of the mapping containing `addr`, from /proc/self/maps.
    fn perms_of(addr: usize) -> String {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        for line in maps.lines() {
            let mut it = line.split_whitespace();
            let range = it.next().unwrap();
            let perms = it.next().unwrap();
            let (lo, hi) = range.split_once('-').unwrap();
            let lo = usize::from_str_radix(lo, 16).unwrap();
            let hi = usize::from_str_radix(hi, 16).unwrap();
            if (lo..hi).contains(&addr) {
                return perms.to_string();
            }
        }
        panic!("{addr:#x} is not mapped");
    }

    /// Issue #107: the point of split-wx is that no address is writable and
    /// executable at once, so a stray store cannot rewrite running code.
    #[test]
    fn split_wx_code_is_never_writable_where_it_executes() {
        let arena = CodeArena::with_mode(4096, CodeMemory::SplitWx).unwrap();
        assert_eq!(arena.mode(), CodeMemory::SplitWx);
        let rx = arena.alloc(8).unwrap();
        let rw = arena.writable(rx);
        assert_ne!(rw.cast_const(), rx.cast_const());
        let rx_perms = perms_of(rx as usize);
        assert!(rx_perms.starts_with("r-x"), "RX view has {rx_perms}");
        let rw_perms = perms_of(rw as usize);
        assert!(rw_perms.starts_with("rw-"), "RW view has {rw_perms}");
    }

    /// Issue #107: both views must show the same bytes at once, or a chain
    /// patch would leave the CPU running the old jump.
    #[test]
    fn split_wx_writes_are_visible_through_the_executable_view() {
        let arena = CodeArena::with_mode(4096, CodeMemory::SplitWx).unwrap();
        let rx = arena.alloc(6).unwrap();
        // mov eax, 42; ret
        arena.write(rx, &[0xB8, 42, 0, 0, 0, 0xC3]);
        let f: extern "C" fn() -> u32 = unsafe { std::mem::transmute(rx) };
        assert_eq!(f(), 42);
        arena.write(rx.wrapping_add(1), &[7]);
        assert_eq!(f(), 7);
    }

    /// Issue #107: bounds, reset and patch helpers must not depend on the mode.
    #[test]
    fn split_wx_reset_and_bounds_behave_like_rwx() {
        let arena = CodeArena::with_mode(64, CodeMemory::SplitWx).unwrap();
        assert!(arena.alloc(48).is_some());
        let before = arena.remaining();
        assert!(arena.alloc(17).is_none());
        assert_eq!(arena.remaining(), before);
        let rx = arena.alloc(16).unwrap();
        assert!(arena.contains(rx));
        assert!(arena.alloc(1).is_none());
        arena.write_jmp_rel32(rx, 0x0102_0304);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(rx, 5) },
            [0xE9, 4, 3, 2, 1]
        );
        arena.write_ret_nop4(rx);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(rx, 1) },
            [X86_RET_OPCODE]
        );
        arena.reset();
        assert_eq!(arena.generation(), 1);
        assert_eq!(arena.remaining(), arena.capacity());
        assert_eq!(arena.alloc(8).unwrap(), rx.wrapping_sub(48));
    }

    /// Issue #77: the offset was truncated to 32 bits instead of refused.
    #[test]
    fn jmp_offset_is_refused_only_beyond_two_gib() {
        let site = 0x7f00_0000_0000_i64;
        let offset_to =
            |rel: i64| CodeArena::jmp_rel32(site as *const u8, (site + 5 + rel) as *const u8);
        let (min, max) = (i64::from(i32::MIN), i64::from(i32::MAX));
        assert_eq!(offset_to(0), Some(0));
        assert_eq!(offset_to(max), Some(i32::MAX));
        assert_eq!(offset_to(min), Some(i32::MIN));
        assert_eq!(offset_to(max + 1), None);
        assert_eq!(offset_to(min - 1), None);
    }
}
