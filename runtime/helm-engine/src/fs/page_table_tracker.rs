//! Page-table write tracking: detects guest stores into live translation
//! tables so stale TLB entries can be dropped.

use helm_arch::aarch64::mmu::MmuConfig;
use helm_core::{AccessType, MemInterface};

use crate::address_space::HelmAddressSpace;
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub(super) struct PageTableSpan {
    pub(super) base: u64,
    pub(super) size: u64,
}

impl PageTableSpan {
    pub(super) fn intersects(self, addr: u64, size: usize) -> bool {
        let end = addr.saturating_add(size.saturating_sub(1) as u64);
        let span_end = self.base + self.size;
        addr < span_end && end >= self.base
    }
}

/// Bits in [`PageTableTracker::pages`], one per 4 KiB page, modulo the size.
pub(super) const PAGE_FILTER_BITS: u64 = 1 << 16;

/// Translation regimes whose tables the tracker keeps at once (#112). A
/// hypervisor and its guest need two; Linux processes each add one.
pub(super) const TRACKED_REGIMES: usize = 4;

/// The page-table pages one translation regime reached at its last walk.
pub(super) struct TrackedRegime {
    signature: u64,
    table_pages: Vec<u64>,
    /// [`PageTableTracker::table_writes`] when the walk was done.
    walked_at: u64,
}

/// Which physical pages hold page tables of the translation regimes in use,
/// so that a store to one flushes the TLB (#32).
///
/// It keeps the tables of the last [`TRACKED_REGIMES`] regimes, not only the
/// running one (#112). Before, each switch between a hypervisor at EL2 and its
/// guest at EL1 threw the other regime's tables away and walked them all again
/// on the next store, and a store at EL2 into the guest's tables was not seen
/// at all. Now:
///
/// - a store to a table page of *any* kept regime counts as a page-table
///   write, whichever regime is running, so writes to an inactive regime's
///   tables flush the TLB too;
/// - a regime is walked when first entered, and walked again on entry if any
///   page-table write was seen since its last walk (a write can link in a new
///   table). With no such write its tables are exactly as last walked: a
///   table can only change through a store to a page that is already one.
///   Re-entering a regime with no table writes in between costs nothing.
///
/// Limits, all shared with the single-regime tracker before #112: stores the
/// tracker does not see (another vCPU's tracker, devices) are not counted, and
/// a regime pushed out by [`TRACKED_REGIMES`] newer ones is forgotten until
/// it is entered again, at which point it is walked afresh. `TLBI` of
/// everything ([`Self::clear`]) forgets every regime.
#[derive(Default)]
pub(super) struct PageTableTracker {
    /// The table pages of every kept regime, deduplicated.
    pub(super) spans: Vec<PageTableSpan>,
    /// Which pages hold a table, so that an ordinary store is dismissed with
    /// one bit test. Linux has hundreds of tables, and scanning `spans` on
    /// every store took a fifth of the run time. Pages 256 MiB apart share a
    /// bit; `spans` decides.
    pub(super) pages: Vec<u64>,
    pub(super) valid: bool,
    /// Kept regimes, least recently entered first; the running one is last.
    pub(super) regimes: Vec<TrackedRegime>,
    /// Page-table writes seen so far.
    pub(super) table_writes: u64,
    /// Page-table walks done to (re)learn a regime's tables (#112).
    #[cfg(test)]
    pub(super) walks: usize,
}

impl PageTableTracker {
    pub(super) fn clear(&mut self) {
        self.spans.clear();
        self.regimes.clear();
        self.valid = false;
    }

    /// Whether a write touches a page-table span.
    pub(super) fn is_table(&self, addr: u64, size: usize) -> bool {
        let last = addr.saturating_add(size.saturating_sub(1) as u64);
        let marked = |addr: u64| {
            let bit = (addr >> 12) % PAGE_FILTER_BITS;
            self.pages[(bit / 64) as usize] >> (bit % 64) & 1 != 0
        };
        (marked(addr) || marked(last)) && self.spans.iter().any(|span| span.intersects(addr, size))
    }

    pub(super) fn build_filter(&mut self) {
        self.pages.clear();
        self.pages.resize((PAGE_FILTER_BITS / 64) as usize, 0);
        for span in &self.spans {
            for page in span.base >> 12..=(span.base + span.size - 1) >> 12 {
                let bit = page % PAGE_FILTER_BITS;
                self.pages[(bit / 64) as usize] |= 1 << (bit % 64);
            }
        }
    }

    /// Whether a store to the page containing `pa` may skip the helper, as far
    /// as page tables go: the page must not hold a table of any kept regime.
    /// With the MMU off there are no reachable tables to protect. Only
    /// meaningful right after a write through [`Self::note_write`], which
    /// brings the tracker up to date with `mmu_cfg`.
    #[cfg(feature = "jit")]
    pub(super) fn may_inline_store(&self, mmu_cfg: &MmuConfig, pa: u64) -> bool {
        if !mmu_cfg.mmu_enabled() {
            return true;
        }
        self.valid
            && self
                .regimes
                .last()
                .is_some_and(|r| r.signature == page_table_tracker_signature(mmu_cfg))
            && !self.is_table(pa & !0xFFF, 0x1000)
    }

    pub(super) fn note_write(
        &mut self,
        sys_mem: &mut HelmAddressSpace,
        mmu_cfg: &MmuConfig,
        addr: u64,
        size: usize,
    ) -> bool {
        if !mmu_cfg.mmu_enabled() {
            return false;
        }
        self.enter(sys_mem, mmu_cfg);
        let hit = self.is_table(addr, size);
        if hit {
            self.table_writes = self.table_writes.wrapping_add(1);
        }
        hit
    }

    /// Make `mmu_cfg`'s regime the running one, walking its tables if they are
    /// unknown or may have changed since they were walked.
    fn enter(&mut self, sys_mem: &mut HelmAddressSpace, mmu_cfg: &MmuConfig) {
        if !self.valid {
            self.regimes.clear();
            self.valid = true;
        }
        let signature = page_table_tracker_signature(mmu_cfg);
        if self
            .regimes
            .last()
            .is_some_and(|r| r.signature == signature)
        {
            // Still the same regime: its own table writes are tracked as they
            // happen, exactly as with one regime.
            return;
        }
        let regime = match self.regimes.iter().position(|r| r.signature == signature) {
            Some(idx) => {
                let regime = self.regimes.remove(idx);
                if regime.walked_at == self.table_writes {
                    self.regimes.push(regime);
                    return;
                }
                self.walk(sys_mem, mmu_cfg, signature)
            }
            None => {
                if self.regimes.len() == TRACKED_REGIMES {
                    self.regimes.remove(0);
                }
                self.walk(sys_mem, mmu_cfg, signature)
            }
        };
        self.regimes.push(regime);
        self.rebuild_union();
    }

    fn walk(
        &mut self,
        sys_mem: &mut HelmAddressSpace,
        mmu_cfg: &MmuConfig,
        signature: u64,
    ) -> TrackedRegime {
        let mut spans = Vec::new();
        let mut seen = HashSet::new();
        for root in active_translation_roots(mmu_cfg) {
            collect_table_spans(sys_mem, root, &mut seen, &mut spans);
        }
        #[cfg(test)]
        {
            self.walks += 1;
        }
        TrackedRegime {
            signature,
            table_pages: spans.into_iter().map(|span| span.base).collect(),
            walked_at: self.table_writes,
        }
    }

    fn rebuild_union(&mut self) {
        let mut seen = HashSet::new();
        self.spans.clear();
        for &base in self.regimes.iter().flat_map(|r| &r.table_pages) {
            if seen.insert(base) {
                self.spans.push(PageTableSpan { base, size: 4096 });
            }
        }
        self.build_filter();
    }
}

#[derive(Clone, Copy)]
pub(super) struct TranslationRoot {
    table_base: u64,
    start_level: u8,
}

pub(super) fn active_translation_roots(mmu_cfg: &MmuConfig) -> Vec<TranslationRoot> {
    let mut roots = Vec::with_capacity(2);
    match mmu_cfg.current_el {
        0 | 1 => {
            let t0sz = (mmu_cfg.tcr_el1 & 0x3F) as u32;
            let t1sz = ((mmu_cfg.tcr_el1 >> 16) & 0x3F) as u32;
            let epd0 = (mmu_cfg.tcr_el1 >> 7) & 1 != 0;
            let epd1 = (mmu_cfg.tcr_el1 >> 23) & 1 != 0;
            if !epd0 {
                roots.push(TranslationRoot {
                    table_base: mmu_cfg.ttbr0_el1 & table_addr_mask(),
                    start_level: start_level(64u32.saturating_sub(t0sz)),
                });
            }
            if !epd1 {
                roots.push(TranslationRoot {
                    table_base: mmu_cfg.ttbr1_el1 & table_addr_mask(),
                    start_level: start_level(64u32.saturating_sub(t1sz)),
                });
            }
        }
        2 => {
            let t0sz = (mmu_cfg.tcr_el2 & 0x3F) as u32;
            roots.push(TranslationRoot {
                table_base: mmu_cfg.ttbr0_el2 & table_addr_mask(),
                start_level: start_level(64u32.saturating_sub(t0sz)),
            });
        }
        3 => {
            let t0sz = (mmu_cfg.tcr_el3 & 0x3F) as u32;
            roots.push(TranslationRoot {
                table_base: mmu_cfg.ttbr0_el3 & table_addr_mask(),
                start_level: start_level(64u32.saturating_sub(t0sz)),
            });
        }
        _ => {}
    }
    roots
}

pub(super) fn collect_table_spans(
    sys_mem: &mut HelmAddressSpace,
    root: TranslationRoot,
    seen: &mut HashSet<(u64, u64)>,
    spans: &mut Vec<PageTableSpan>,
) {
    collect_table_spans_inner(sys_mem, root.table_base, root.start_level, seen, spans);
}

pub(super) fn collect_table_spans_inner(
    sys_mem: &mut HelmAddressSpace,
    table_base: u64,
    level: u8,
    seen: &mut HashSet<(u64, u64)>,
    spans: &mut Vec<PageTableSpan>,
) {
    let page_size = 4096u64;
    let table_base = table_base & table_addr_mask();
    if !seen.insert((table_base, page_size)) {
        return;
    }
    spans.push(PageTableSpan {
        base: table_base,
        size: page_size,
    });
    if level >= 3 {
        return;
    }

    let entry_count = 1usize << 9;
    for idx in 0..entry_count {
        let desc_addr = table_base + idx as u64 * 8;
        let Ok(desc) = sys_mem.read(desc_addr, 8, AccessType::Load) else {
            continue;
        };
        if desc & 1 == 0 || desc & 0x3 != 0x3 {
            continue;
        }
        collect_table_spans_inner(sys_mem, desc & table_addr_mask(), level + 1, seen, spans);
    }
}

pub(super) fn start_level(ia_bits: u32) -> u8 {
    let page_shift = 12;
    let bits_per_level = 9;
    if ia_bits <= page_shift {
        return 3;
    }
    let index_bits = ia_bits - page_shift;
    let levels = (index_bits + bits_per_level - 1) / bits_per_level;
    if levels > 4 {
        0
    } else {
        (4 - levels) as u8
    }
}

pub(super) fn table_addr_mask() -> u64 {
    0x0000_FFFF_FFFF_F000u64
}

pub(super) fn page_table_tracker_signature(mmu_cfg: &MmuConfig) -> u64 {
    let el = u64::from(mmu_cfg.current_el & 0x3);
    match mmu_cfg.current_el {
        0 | 1 => {
            let enabled = u64::from((mmu_cfg.sctlr_el1 & 1) != 0);
            el | (enabled << 2)
                | (mmu_cfg.tcr_el1.rotate_left(7))
                | (mmu_cfg.ttbr0_el1.rotate_left(19)) ^ (mmu_cfg.ttbr1_el1.rotate_left(31))
        }
        2 => {
            let enabled = u64::from((mmu_cfg.sctlr_el2 & 1) != 0);
            el | (enabled << 2)
                | mmu_cfg.hcr_el2.rotate_left(11)
                    ^ mmu_cfg.tcr_el2.rotate_left(23)
                    ^ mmu_cfg.ttbr0_el2.rotate_left(37)
                    ^ mmu_cfg.ttbr1_el2.rotate_left(43)
        }
        3 => {
            let enabled = u64::from((mmu_cfg.sctlr_el3 & 1) != 0);
            el | (enabled << 2)
                | mmu_cfg.tcr_el3.rotate_left(13) ^ mmu_cfg.ttbr0_el3.rotate_left(29)
        }
        _ => el,
    }
}
