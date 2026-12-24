//! JIT-side FS memory: inline TLB, fetch cache, and the `extern "C"` helpers
//! compiled blocks call.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::mmu::{MmuAccess, MmuConfig};
use helm_core::{AccessType, MemInterface};
use helm_probe::CpuProbes;

use super::*;

/// What a compiled FS block's inline TLB was filled under. Everything that can
/// make an entry wrong is either a field of the key or bumps one of them:
///
/// - the translation regime: EL, SCTLR, TCR, TTBR (so the ASID), VTTBR/VTCR
///   (so the VMID) and HCR are all in `mmu`;
/// - every TLBI, the cross-vCPU broadcast and the page-table tracker's flush
///   on a store to a table: they all go through [`Tlb`], which counts them in
///   `tlb_generation`;
/// - an exclusive reservation being taken (`LDXR` runs in the interpreter, so
///   this changes between blocks, never inside one): a store must then reach
///   the helper to be able to drop it.
#[cfg(feature = "jit")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct JitTlbKey {
    pub(crate) mmu: MmuConfig,
    pub(crate) tlb_generation: u64,
    pub(crate) exclusive_active: bool,
}

pub(super) const JIT_FETCH_CACHE_ENTRIES: usize = 16;

/// The page translations of the PCs FS dispatches started at: VA page to PA
/// page, direct-mapped. FS blocks are keyed by the physical page of their PC,
/// so every dispatch needs one, and nearly all of them repeat the last few.
///
/// It is filled only by the dispatch's own fetch translation, which runs after
/// the dispatcher has brought `jit_tlb_key` up to date, and it is cleared
/// wherever `jit_tlb` is cleared, so an entry is valid exactly as long as an
/// inline TLB entry would be: every input a translation depends on is in
/// [`JitTlbKey`] or bumps it. It holds successful translations only, so a
/// fetch that faults always reaches the MMU.
#[cfg(feature = "jit")]
pub(crate) struct JitFetchCache {
    va_pages: [u64; JIT_FETCH_CACHE_ENTRIES],
    pa_pages: [u64; JIT_FETCH_CACHE_ENTRIES],
}

#[cfg(feature = "jit")]
impl JitFetchCache {
    /// No VA page: page addresses have their low twelve bits clear.
    const INVALID: u64 = u64::MAX;

    pub(crate) fn new() -> Self {
        Self {
            va_pages: [Self::INVALID; JIT_FETCH_CACHE_ENTRIES],
            pa_pages: [0; JIT_FETCH_CACHE_ENTRIES],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.va_pages = [Self::INVALID; JIT_FETCH_CACHE_ENTRIES];
    }

    #[inline]
    fn index(va: u64) -> usize {
        ((va >> 12) as usize) % JIT_FETCH_CACHE_ENTRIES
    }

    #[inline]
    pub(crate) fn lookup(&self, va: u64) -> Option<u64> {
        let i = Self::index(va);
        (self.va_pages[i] == va & !0xFFF).then(|| self.pa_pages[i] | (va & 0xFFF))
    }

    #[inline]
    pub(crate) fn insert(&mut self, va: u64, pa: u64) {
        let i = Self::index(va);
        self.va_pages[i] = va & !0xFFF;
        self.pa_pages[i] = pa & !0xFFF;
    }
}

/// Re-derive every valid entry of `cache` and panic on any that no longer
/// says where its page is fetched from. The fetch counterpart of
/// [`audit_jit_tlb`].
#[cfg(all(feature = "jit", feature = "jit-tlb-verify"))]
pub(crate) fn audit_jit_fetch(
    cfg: &MmuConfig,
    cache: &JitFetchCache,
    sys_mem: &mut HelmAddressSpace,
) {
    for (&va, &pa) in cache.va_pages.iter().zip(cache.pa_pages.iter()) {
        if va == JitFetchCache::INVALID {
            continue;
        }
        let now = if cfg.mmu_enabled() {
            mmu::translate_cfg(cfg, va, MmuAccess::Execute, sys_mem, None)
                .unwrap_or_else(|_| panic!("JIT fetch cache: {va:#x} now faults"))
        } else {
            va
        };
        assert_eq!(now & !0xFFF, pa, "JIT fetch cache: stale entry for {va:#x}");
    }
}

/// Re-derive every valid entry of `tlb` from the page tables and panic on any
/// that no longer describes where its page lives. For `jit-tlb-verify` runs
/// and tests: a wrong entry is a silent miscompare, this makes it a crash.
#[cfg(all(
    feature = "jit",
    any(feature = "jit-tlb-verify", all(test, feature = "jit-dynasm"))
))]
pub(crate) fn audit_jit_tlb(
    cfg: &MmuConfig,
    tlb: &helm_jit::helpers::JitFsTlb,
    sys_mem: &mut HelmAddressSpace,
) {
    use helm_jit::helpers::JIT_FS_TLB_INVALID;
    for entry in tlb.entries.iter() {
        for (tag, access) in [
            (entry.read_tag, MmuAccess::Read),
            (entry.write_tag, MmuAccess::Write),
        ] {
            if tag == JIT_FS_TLB_INVALID {
                continue;
            }
            let pa = if cfg.mmu_enabled() {
                mmu::translate_cfg(cfg, tag, access, sys_mem, None)
                    .unwrap_or_else(|_| panic!("JIT TLB: {access:?} entry for {tag:#x} now faults"))
            } else {
                tag
            };
            let host = sys_mem
                .ram_host_page(pa)
                .unwrap_or_else(|| panic!("JIT TLB: {tag:#x} maps to {pa:#x}, not plain RAM"));
            assert_eq!(
                tag.wrapping_add(entry.addend),
                host as u64,
                "JIT TLB: stale {access:?} entry for {tag:#x} (now PA {pa:#x})"
            );
        }
    }
}

/// What compiled full-system loads and stores need to reach guest memory
/// through the interpreter's own [`TranslatingMem`], so that page-crossing
/// accesses, device-write drains, decode-cache invalidation and TLB flushes on
/// page-table writes are the same for compiled and interpreted code.
///
/// The JIT hands the address of one of these back to [`jit_fs_mem_read`] and
/// [`jit_fs_mem_write`] on every access that misses the inline TLB. The owner
/// keeps it alive for as long as a compiled block can run.
///
/// SAFETY of the raw pointers: `board` and `probes` point at the engine's
/// board and probe set. They are valid because the engine owns both and does
/// not move or drop them while a block runs (the block is called from inside
/// `run_jit`, which holds `&mut self`). They are not aliased during a call
/// because compiled code keeps the guest registers in the JIT's own array, so
/// nothing else touches `board` while the block runs, and the helpers below
/// only borrow disjoint fields of it (`sys_mem`, the vCPU's `fs` members and
/// its `arch`).
#[cfg(feature = "jit")]
pub(crate) struct JitFsMem {
    pub(crate) board: *mut crate::session::HelmBoard,
    pub(crate) vcpu_idx: usize,
    pub(crate) mmu_cfg: MmuConfig,
    pub(crate) probes: *const CpuProbes,
}

/// The vCPU's inline TLB, as a miss helper sees it.
#[cfg(feature = "jit")]
pub(super) struct JitInlineTlb<'a> {
    tlb: &'a mut helm_jit::helpers::JitFsTlb,
    /// Valid under the same key as `tlb`, so dropped with it.
    fetch: &'a mut JitFetchCache,
    key: &'a mut Option<JitTlbKey>,
    mmu_cfg: MmuConfig,
    /// An MMU probe is attached: it must see every translation, so nothing is
    /// served inline and nothing is filled.
    mmu_probed: bool,
}

#[cfg(feature = "jit")]
impl JitFsMem {
    /// Run `f` with a `TranslatingMem` for this vCPU, plus its arch state and
    /// inline TLB.
    ///
    /// # Safety
    /// `self.board` and `self.probes` must satisfy the contract on the type.
    #[allow(unsafe_code)]
    unsafe fn with_mem<R>(
        &self,
        f: impl FnOnce(&mut TranslatingMem<'_>, &mut Aarch64ArchState, &mut JitInlineTlb<'_>) -> R,
    ) -> R {
        let board = &mut *self.board;
        let crate::session::HelmBoard {
            sys_mem,
            vcpus,
            pci_msi,
            ..
        } = board;
        let crate::session::HelmVcpu { arch, fs, .. } = &mut vcpus[self.vcpu_idx];
        let FsState {
            tlb,
            decode_cache,
            page_table_tracker,
            jit_tlb,
            jit_tlb_key,
            jit_fetch,
            ..
        } = fs;
        let probes = &*self.probes;
        let mut inline = JitInlineTlb {
            tlb: jit_tlb,
            fetch: jit_fetch,
            key: jit_tlb_key,
            mmu_cfg: self.mmu_cfg,
            mmu_probed: probes.mmu.has_listeners(),
        };
        let mut mem = TranslatingMem::new(
            sys_mem,
            self.mmu_cfg,
            tlb,
            decode_cache,
            page_table_tracker,
            Some(probes),
            pci_msi.as_ref(),
        );
        f(&mut mem, arch, &mut inline)
    }
}

#[cfg(all(test, feature = "jit"))]
thread_local! {
    /// How many times compiled code called into [`jit_fs_mem_read`] or
    /// [`jit_fs_mem_write`] on this thread. Lets a test tell an access that the
    /// inline TLB served from one that went through the host.
    pub(crate) static FS_JIT_HELPER_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, feature = "jit"))]
pub(super) fn count_fs_jit_helper_call() {
    FS_JIT_HELPER_CALLS.with(|calls| calls.set(calls.get() + 1));
}

/// After a successful helper access, let later accesses of the same kind to
/// the same page skip the helper, if that is safe.
///
/// An inline *load* does everything the helper's load does, so a RAM page can
/// always be tagged for reads. An inline *store* skips four things the helper
/// does: dropping an exclusive reservation, the page-table tracker's TLB
/// flush, MMIO side effects, and decode-cache invalidation. The first three
/// are why a page is tagged for writes only if it is plain RAM, holds no
/// reachable page table, and no reservation is held. The decode cache is keyed
/// by `(pa, raw word)`, so a stale entry cannot be hit, and compiled code is
/// dropped by `IC` (issue #26), so skipping that is safe.
///
/// Issue #33.
#[cfg(feature = "jit")]
pub(super) fn fill_jit_inline_tlb(
    mem: &mut TranslatingMem<'_>,
    arch: &Aarch64ArchState,
    inline: &mut JitInlineTlb<'_>,
    addr: u64,
    size: usize,
    write: bool,
) {
    let Some(key) = inline.key.as_mut() else {
        return;
    };
    // The access may have been a store to a page table, which flushes `tlb`:
    // translations the inline TLB took from it are stale too. Drop them before
    // adding this one. The key is shared with the fetch cache, which must go
    // too: re-keying here would otherwise hide the flush from the next
    // dispatch, which then fetches from the old frame (#116).
    let generation = mem.tlb.generation();
    if generation != key.tlb_generation {
        inline.tlb.clear();
        inline.fetch.clear();
        key.tlb_generation = generation;
    }
    if inline.mmu_probed
        || !matches!(size, 1 | 2 | 4 | 8)
        || (addr & 0xFFF) + size as u64 > 0x1000
        || (write && arch.exclusive_addr.is_some())
    {
        return;
    }
    let access = if write {
        MmuAccess::Write
    } else {
        MmuAccess::Read
    };
    // The access just succeeded, so this hits the TLB (or is the identity).
    let Ok(pa) = mem.translate_va(addr, access) else {
        return;
    };
    if write && !mem.page_table_tracker.may_inline_store(&inline.mmu_cfg, pa) {
        return;
    }
    let Some(host_page) = mem.sys_mem.ram_host_page(pa) else {
        return;
    };
    if write {
        inline.tlb.fill_write(addr, host_page);
    } else {
        inline.tlb.fill_read(addr, host_page);
    }
}

/// Load `size` bytes at guest address `addr`; returns 0 and stores the value
/// in `*out`, or 1 on a fault. The engine then re-runs the instruction in the
/// interpreter, which raises the fault.
///
/// Compiled code calls this only when the inline TLB does not serve the load.
#[cfg(feature = "jit")]
#[allow(unsafe_code)]
pub(crate) extern "C" fn jit_fs_mem_read(ctx: *mut u8, addr: u64, size: u32, out: *mut u64) -> u64 {
    #[cfg(test)]
    count_fs_jit_helper_call();
    // SAFETY: `ctx` is the `JitFsMem` the engine passed as `mem_ptr`; `out` is
    // the block's own result slot.
    unsafe {
        let ctx = &*(ctx as *const JitFsMem);
        ctx.with_mem(
            |mem, arch, inline| match mem.read(addr, size as usize, AccessType::Load) {
                Ok(value) => {
                    *out = value;
                    fill_jit_inline_tlb(mem, arch, inline, addr, size as usize, false);
                    0
                }
                Err(_) => 1,
            },
        )
    }
}

/// Store the low `size` bytes of `value` at guest address `addr`; 0 on
/// success, 1 on a fault. Like the interpreter's store, a successful write
/// drops an exclusive reservation it overlaps.
#[cfg(feature = "jit")]
#[allow(unsafe_code)]
pub(crate) extern "C" fn jit_fs_mem_write(ctx: *mut u8, addr: u64, value: u64, size: u32) -> u64 {
    #[cfg(test)]
    count_fs_jit_helper_call();
    // SAFETY: see `jit_fs_mem_read`.
    unsafe {
        let ctx = &*(ctx as *const JitFsMem);
        ctx.with_mem(|mem, arch, inline| {
            match mem.write(addr, size as usize, value, AccessType::Store) {
                Ok(()) => {
                    arch.clear_exclusive_on_store(addr, size as usize);
                    fill_jit_inline_tlb(mem, arch, inline, addr, size as usize, true);
                    0
                }
                Err(_) => 1,
            }
        })
    }
}
