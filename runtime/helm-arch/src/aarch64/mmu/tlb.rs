use super::{
    TranslateResult, TLB_ENTRIES, TLB_INDEX_MASK, TLB_IPA_NONE, TLB_VMID_NONE, TTBR_ASID_MASK,
    TTBR_ASID_SHIFT, TTBR_BASE_MASK,
};

/// Direct-mapped software TLB — 1024 entries, indexed by VA bits [21:12].
///
/// Tag = TTBR (upper or lower) used at translation time.  A tag mismatch
/// (e.g. after a context switch that writes TTBR0/1) acts as an implicit
/// flush for that entry.  Call `flush()` explicitly on SCTLR/TCR writes.
pub struct Tlb {
    pub(super) entries: Box<[TlbEntry; TLB_ENTRIES]>,
    /// TTBR tag per entry — invalidates stale entries on context switch.
    pub(super) tags: Box<[u64; TLB_ENTRIES]>,
    /// Stage-2 VMID per entry. `TLB_VMID_NONE` indicates the entry was filled
    /// without an active stage-2 regime so VMID-scoped flushes ignore it.
    pub(super) vmids: Box<[u32; TLB_ENTRIES]>,
    /// Page-aligned IPA that produced this entry, when stage-2 was active.
    /// `TLB_IPA_NONE` for non-stage-2 entries so per-IPA invalidations skip
    /// them.
    pub(super) ipas: Box<[u64; TLB_ENTRIES]>,
    /// Bumped by every invalidation (even one that finds nothing to drop), so
    /// that a cache of translations derived from this TLB, such as the JIT's
    /// inline FS TLB, can tell that it may hold a stale one.
    pub(super) generation: u64,
    /// Per-counter `PerfCounter` slots. `Clone`-cheap (Arc bump),
    /// interior-mutable, ZST when `helm-stats/stats` is off so the
    /// release build pays nothing per lookup / walk.
    pub(super) hits: helm_stats::PerfCounter,
    pub(super) misses: helm_stats::PerfCounter,
    pub(super) stage1_walks: helm_stats::PerfCounter,
    pub(super) stage2_walks: helm_stats::PerfCounter,
    /// Set while a debug build re-runs a TLB hit through the full path to
    /// check it: that second lookup must not count as another hit.
    #[cfg(debug_assertions)]
    pub(super) quiet: bool,
}

#[derive(Clone, Copy)]
pub(super) struct TlbEntry {
    pub(super) va_page: u64,
    pub(super) pa_page: u64,
    pub(super) attr_idx: u8,
    pub(super) ap: u8,
    pub(super) pxn: bool,
    pub(super) uxn: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TlbStats {
    pub hits: u64,
    pub misses: u64,
    pub stage1_walks: u64,
    pub stage2_walks: u64,
}

impl Default for TlbEntry {
    fn default() -> Self {
        Self {
            va_page: 0,
            pa_page: 0,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        }
    }
}

impl Tlb {
    pub fn new() -> Self {
        Self {
            entries: Box::new([TlbEntry::default(); TLB_ENTRIES]),
            tags: Box::new([u64::MAX; TLB_ENTRIES]),
            vmids: Box::new([TLB_VMID_NONE; TLB_ENTRIES]),
            ipas: Box::new([TLB_IPA_NONE; TLB_ENTRIES]),
            generation: 0,
            hits: helm_stats::PerfCounter::new(),
            misses: helm_stats::PerfCounter::new(),
            stage1_walks: helm_stats::PerfCounter::new(),
            stage2_walks: helm_stats::PerfCounter::new(),
            #[cfg(debug_assertions)]
            quiet: false,
        }
    }

    /// Whether lookups and walks are being counted (always, except while a
    /// debug build checks a TLB hit against the full path).
    #[inline(always)]
    pub(super) fn counting(&self) -> bool {
        #[cfg(debug_assertions)]
        {
            !self.quiet
        }
        #[cfg(not(debug_assertions))]
        {
            true
        }
    }

    /// Number of invalidations so far (wrapping). Changes whenever a
    /// translation this TLB handed out may no longer be valid.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[inline]
    pub(super) fn idx(va: u64) -> usize {
        ((va >> 12) & TLB_INDEX_MASK) as usize
    }

    /// Look up a VA. Returns the PA if cached and tag matches.
    #[inline]
    pub fn lookup(&mut self, va: u64, tag: u64) -> Option<TranslateResult> {
        self.lookup_vmid(va, tag, TLB_VMID_NONE)
    }

    /// Look up a VA scoped to a specific stage-2 VMID. `TLB_VMID_NONE` matches
    /// only entries inserted outside any stage-2 regime; numeric VMIDs match
    /// only entries inserted under the same VMID.
    #[inline]
    pub fn lookup_vmid(&mut self, va: u64, tag: u64, vmid: u32) -> Option<TranslateResult> {
        let i = Self::idx(va);
        let va_page = va & !0xFFF;
        let entry = self.entries[i];
        if entry.va_page == va_page && self.tags[i] == tag && self.vmids[i] == vmid {
            if self.counting() {
                self.hits.inc();
            }
            Some(TranslateResult {
                pa: entry.pa_page | (va & 0xFFF),
                attr_idx: entry.attr_idx,
                ap: entry.ap,
                pxn: entry.pxn,
                uxn: entry.uxn,
            })
        } else {
            if self.counting() {
                self.misses.inc();
            }
            None
        }
    }

    /// [`Tlb::lookup_vmid`] without counting a hit or a miss: for a caller
    /// that falls back to a counted lookup when it cannot use the answer, so
    /// that each translation is counted once.
    #[inline]
    pub(super) fn peek_vmid(&self, va: u64, tag: u64, vmid: u32) -> Option<TranslateResult> {
        let i = Self::idx(va);
        let entry = &self.entries[i];
        if entry.va_page != va & !0xFFF || self.tags[i] != tag || self.vmids[i] != vmid {
            return None;
        }
        Some(TranslateResult {
            pa: entry.pa_page | (va & 0xFFF),
            attr_idx: entry.attr_idx,
            ap: entry.ap,
            pxn: entry.pxn,
            uxn: entry.uxn,
        })
    }

    /// Insert a (VA page, PA page) pair with the given normalized TLB tag.
    /// Equivalent to `insert_vmid(.., TLB_VMID_NONE)` so callers that have not
    /// been taught about VMIDs continue to behave identically.
    #[inline]
    pub fn insert(&mut self, va: u64, result: TranslateResult, tag: u64) {
        self.insert_vmid(va, result, tag, TLB_VMID_NONE, TLB_IPA_NONE);
    }

    /// Insert a translation result tagged with a stage-2 VMID and the IPA
    /// that produced it. Use `TLB_VMID_NONE`/`TLB_IPA_NONE` for translations
    /// that did not consult stage-2.
    #[inline]
    pub fn insert_vmid(
        &mut self,
        va: u64,
        result: TranslateResult,
        tag: u64,
        vmid: u32,
        ipa_page: u64,
    ) {
        let i = Self::idx(va);
        self.entries[i] = TlbEntry {
            va_page: va & !0xFFF,
            pa_page: result.pa & !0xFFF,
            attr_idx: result.attr_idx,
            ap: result.ap,
            pxn: result.pxn,
            uxn: result.uxn,
        };
        self.tags[i] = tag;
        self.vmids[i] = vmid;
        self.ipas[i] = ipa_page & !0xFFF;
    }

    /// Invalidate all TLB entries.
    #[inline]
    pub fn flush(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for ((tag, vmid), ipa) in self
            .tags
            .iter_mut()
            .zip(self.vmids.iter_mut())
            .zip(self.ipas.iter_mut())
        {
            *tag = u64::MAX;
            *vmid = TLB_VMID_NONE;
            *ipa = TLB_IPA_NONE;
        }
    }

    /// Invalidate the TLB entry matching a specific VA (page-aligned).
    ///
    /// Used by TLBI VAE1/VALE1 instructions for per-address invalidation
    /// instead of a full flush.
    #[inline]
    pub fn invalidate_va(&mut self, va: u64) {
        self.generation = self.generation.wrapping_add(1);
        let i = Self::idx(va);
        let va_page = va & !0xFFF;
        if self.entries[i].va_page == va_page {
            self.tags[i] = u64::MAX;
            self.vmids[i] = TLB_VMID_NONE;
            self.ipas[i] = TLB_IPA_NONE;
        }
    }

    /// Invalidate entries matching a specific EL1 ASID.
    #[inline]
    pub fn flush_asid(&mut self, asid: u16) {
        self.generation = self.generation.wrapping_add(1);
        let asid_bits = (asid as u64) << TTBR_ASID_SHIFT;
        for ((tag, vmid), ipa) in self
            .tags
            .iter_mut()
            .zip(self.vmids.iter_mut())
            .zip(self.ipas.iter_mut())
        {
            if *tag != u64::MAX && (*tag & TTBR_ASID_MASK) == asid_bits {
                *tag = u64::MAX;
                *vmid = TLB_VMID_NONE;
                *ipa = TLB_IPA_NONE;
            }
        }
    }

    /// Invalidate entries belonging to a specific stage-2 VMID.
    ///
    /// This is the targeted variant of the `TLBI VMALLE1`, `TLBI VMALLS12E1`,
    /// and similar VMID-scoped invalidations performed by EL2 software when
    /// retiring a guest virtual machine context.
    #[inline]
    pub fn flush_vmid(&mut self, vmid: u16) {
        self.generation = self.generation.wrapping_add(1);
        let target = vmid as u32;
        for ((tag, slot_vmid), ipa) in self
            .tags
            .iter_mut()
            .zip(self.vmids.iter_mut())
            .zip(self.ipas.iter_mut())
        {
            if *slot_vmid == target {
                *tag = u64::MAX;
                *slot_vmid = TLB_VMID_NONE;
                *ipa = TLB_IPA_NONE;
            }
        }
    }

    /// Invalidate stage-2 entries belonging to a specific VMID and IPA page.
    ///
    /// Implements `TLBI IPAS2E1{,IS}` precisely: only entries whose stage-2
    /// regime matches `vmid` *and* whose recorded IPA matches `ipa_page`
    /// are dropped. Non-stage-2 entries are skipped entirely (their stored
    /// IPA sentinel is `TLB_IPA_NONE`, which can never match a real IPA).
    #[inline]
    pub fn flush_ipa(&mut self, vmid: u16, ipa_page: u64) {
        self.generation = self.generation.wrapping_add(1);
        let target_vmid = vmid as u32;
        let target_ipa = ipa_page & !0xFFF;
        for ((tag, slot_vmid), slot_ipa) in self
            .tags
            .iter_mut()
            .zip(self.vmids.iter_mut())
            .zip(self.ipas.iter_mut())
        {
            if *slot_vmid == target_vmid && *slot_ipa == target_ipa {
                *tag = u64::MAX;
                *slot_vmid = TLB_VMID_NONE;
                *slot_ipa = TLB_IPA_NONE;
            }
        }
    }

    #[inline]
    pub fn note_stage1_walk(&mut self) {
        if self.counting() {
            self.stage1_walks.inc();
        }
    }

    #[inline]
    pub fn note_stage2_walk(&mut self) {
        if self.counting() {
            self.stage2_walks.inc();
        }
    }

    /// Snapshot the per-counter values into a plain `TlbStats`.
    /// Cold path: only called by `dump_stats` and the cold-path
    /// `aarch64_mmu_stats()` accessor.
    pub fn stats(&self) -> TlbStats {
        TlbStats {
            hits: self.hits.get(),
            misses: self.misses.get(),
            stage1_walks: self.stage1_walks.get(),
            stage2_walks: self.stage2_walks.get(),
        }
    }

    /// Borrow the live `PerfCounter` handles. Used by
    /// `helm-engine`'s elaboration walker to register them into the
    /// `StatsRegistry` under the canonical `system.cpu.mmu.*` paths.
    pub fn perf_counters(&self) -> [(&'static str, &helm_stats::PerfCounter, &'static str); 4] {
        [
            (
                "tlb_hits",
                &self.hits,
                "MMU translations served from the software TLB",
            ),
            (
                "tlb_misses",
                &self.misses,
                "MMU translations that missed in the software TLB",
            ),
            (
                "stage1_walks",
                &self.stage1_walks,
                "Stage-1 MMU page-table walks",
            ),
            (
                "stage2_walks",
                &self.stage2_walks,
                "Stage-2 MMU page-table walks",
            ),
        ]
    }
}

impl Default for Tlb {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// MmuConfig (used by translate_cfg to avoid dummy ArchState allocation)
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn el1_asid_mask(tcr_el1: u64) -> u16 {
    if (tcr_el1 >> 36) & 1 != 0 {
        0xFFFF
    } else {
        0x00FF
    }
}

#[inline]
pub(super) fn el1_effective_asid(tcr_el1: u64, ttbr0_el1: u64, ttbr1_el1: u64) -> u16 {
    let a1 = (tcr_el1 >> 22) & 1 != 0;
    let ttbr = if a1 { ttbr1_el1 } else { ttbr0_el1 };
    ((ttbr >> TTBR_ASID_SHIFT) as u16) & el1_asid_mask(tcr_el1)
}

#[inline]
pub(super) fn tlb_tag(
    ttbr: u64,
    current_el: u8,
    tcr_el1: u64,
    ttbr0_el1: u64,
    ttbr1_el1: u64,
) -> u64 {
    let table_base = ttbr & TTBR_BASE_MASK;
    if matches!(current_el, 0 | 1) {
        table_base | ((el1_effective_asid(tcr_el1, ttbr0_el1, ttbr1_el1) as u64) << TTBR_ASID_SHIFT)
    } else {
        table_base
    }
}

/// Pick the EL1 stage-1 TTBR a VA would translate through. Used to construct
/// a TLB tag for stage-2 translations without performing the full walk.
#[inline]
pub(super) fn select_stage1_el1_ttbr(va: u64, tcr_el1: u64, ttbr0_el1: u64, ttbr1_el1: u64) -> u64 {
    // High kernel half routes through TTBR1 if EL1 split-VA is configured,
    // otherwise everything routes through TTBR0. This mirrors the simplified
    // dispatch already used elsewhere in the EL1 path.
    if (va >> 55) & 1 != 0 && (tcr_el1 & ((1u64 << 22) | 1u64)) != 0 {
        ttbr1_el1
    } else {
        ttbr0_el1
    }
}

/// Decode the active stage-2 VMID from `VTTBR_EL2`. ARMv8 uses an 8-bit VMID
/// field by default and a 16-bit field when `VTCR_EL2.VS` is set; the caller
/// already accounts for `VS` so this helper just returns the full 16-bit
/// value and lets the TLB compare it as a 17-bit tag (with `TLB_VMID_NONE`
/// reserved for non-stage-2 entries).
#[inline]
pub fn vttbr_vmid(vttbr_el2: u64) -> u16 {
    ((vttbr_el2 >> 48) & 0xFFFF) as u16
}

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------
