//! AArch64 MMU page table walker (4KB granule, EL0/1/2/3 stage-1).
//!
//! Implements a 4-level page table walk for VA->PA translation.
//! Table walks use physical addresses (bypass the MMU) via `mem.read()`.
//!
//! # TLB
//! `Tlb` is a direct-mapped 256-entry software TLB indexed by VA bits [19:12].
//! Each entry stores the VA page base, PA page base, and a TTBR tag to detect
//! stale entries after context switches (TTBR write → `tlb.flush()`).

use helm_core::{AccessType, MemInterface};

use super::arch_state::Aarch64ArchState;

// ---------------------------------------------------------------------------
// TLB
// ---------------------------------------------------------------------------

const TLB_ENTRIES: usize = 1024;
const TLB_INDEX_MASK: u64 = (TLB_ENTRIES as u64) - 1;
const TTBR_ASID_SHIFT: u64 = 48;
const TTBR_ASID_MASK: u64 = 0xFFFFu64 << TTBR_ASID_SHIFT;
const TTBR_BASE_MASK: u64 = 0x0000_FFFF_FFFF_F000;
const HCR_VM: u64 = 1u64 << 0;
const HCR_TGE: u64 = 1u64 << 27;

#[cfg(test)]
thread_local! {
    /// Translations on this thread that went through `translate_inner`, the
    /// full path that re-derives the translation regime from the whole
    /// `MmuConfig` (#116).
    static FULL_TRANSLATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Sentinel VMID stored in TLB metadata for entries that did **not** come from
/// a stage-2 translation regime. Cannot collide with any architecturally valid
/// 8 or 16-bit VMID value.
pub const TLB_VMID_NONE: u32 = 0x1_0000;

/// Sentinel IPA value stored in TLB metadata for entries that did **not** go
/// through stage-2 translation. Page-aligned and outside any plausible 52-bit
/// IPA range, so a per-IPA invalidation never clears a non-stage-2 entry by
/// accident.
pub const TLB_IPA_NONE: u64 = u64::MAX;

/// Direct-mapped software TLB — 1024 entries, indexed by VA bits [21:12].
///
/// Tag = TTBR (upper or lower) used at translation time.  A tag mismatch
/// (e.g. after a context switch that writes TTBR0/1) acts as an implicit
/// flush for that entry.  Call `flush()` explicitly on SCTLR/TCR writes.
pub struct Tlb {
    entries: Box<[TlbEntry; TLB_ENTRIES]>,
    /// TTBR tag per entry — invalidates stale entries on context switch.
    tags: Box<[u64; TLB_ENTRIES]>,
    /// Stage-2 VMID per entry. `TLB_VMID_NONE` indicates the entry was filled
    /// without an active stage-2 regime so VMID-scoped flushes ignore it.
    vmids: Box<[u32; TLB_ENTRIES]>,
    /// Page-aligned IPA that produced this entry, when stage-2 was active.
    /// `TLB_IPA_NONE` for non-stage-2 entries so per-IPA invalidations skip
    /// them.
    ipas: Box<[u64; TLB_ENTRIES]>,
    /// Bumped by every invalidation (even one that finds nothing to drop), so
    /// that a cache of translations derived from this TLB, such as the JIT's
    /// inline FS TLB, can tell that it may hold a stale one.
    generation: u64,
    /// Per-counter `PerfCounter` slots. `Clone`-cheap (Arc bump),
    /// interior-mutable, ZST when `helm-stats/stats` is off so the
    /// release build pays nothing per lookup / walk.
    hits: helm_stats::PerfCounter,
    misses: helm_stats::PerfCounter,
    stage1_walks: helm_stats::PerfCounter,
    stage2_walks: helm_stats::PerfCounter,
    /// Set while a debug build re-runs a TLB hit through the full path to
    /// check it: that second lookup must not count as another hit.
    #[cfg(debug_assertions)]
    quiet: bool,
}

#[derive(Clone, Copy)]
struct TlbEntry {
    va_page: u64,
    pa_page: u64,
    attr_idx: u8,
    ap: u8,
    pxn: bool,
    uxn: bool,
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
    fn counting(&self) -> bool {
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
    fn idx(va: u64) -> usize {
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
    fn peek_vmid(&self, va: u64, tag: u64, vmid: u32) -> Option<TranslateResult> {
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

/// Minimal snapshot of MMU configuration registers needed for VA→PA translation.
/// Used by `translate_cfg()` to avoid passing a full `Aarch64ArchState`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MmuConfig {
    pub sctlr_el1: u64,
    pub sctlr_el2: u64,
    pub sctlr_el3: u64,
    pub tcr_el1: u64,
    pub tcr_el2: u64,
    pub tcr_el3: u64,
    pub ttbr0_el1: u64,
    pub ttbr0_el2: u64,
    pub ttbr0_el3: u64,
    pub ttbr1_el1: u64,
    pub ttbr1_el2: u64,
    pub vttbr_el2: u64,
    pub vtcr_el2: u64,
    pub current_el: u8,
    pub hcr_el2: u64,
}

impl MmuConfig {
    pub fn from_arch(a: &Aarch64ArchState) -> Self {
        Self {
            sctlr_el1: a.sctlr_el1,
            sctlr_el2: a.sctlr_el2,
            sctlr_el3: a.sctlr_el3,
            tcr_el1: a.tcr_el1,
            tcr_el2: a.tcr_el2,
            tcr_el3: a.tcr_el3,
            ttbr0_el1: a.ttbr0_el1,
            ttbr0_el2: a.ttbr0_el2,
            ttbr0_el3: a.ttbr0_el3,
            ttbr1_el1: a.ttbr1_el1,
            ttbr1_el2: a.ttbr1_el2,
            vttbr_el2: a.vttbr_el2,
            vtcr_el2: a.vtcr_el2,
            current_el: a.current_el,
            hcr_el2: a.hcr_el2,
        }
    }

    #[inline]
    pub fn mmu_enabled(&self) -> bool {
        match self.current_el {
            0 | 1 => (self.sctlr_el1 & 1 != 0) || (self.hcr_el2 & HCR_VM != 0),
            2 => self.sctlr_el2 & 1 != 0,
            3 => self.sctlr_el3 & 1 != 0,
            _ => false,
        }
    }
}

#[inline]
fn el1_asid_mask(tcr_el1: u64) -> u16 {
    if (tcr_el1 >> 36) & 1 != 0 {
        0xFFFF
    } else {
        0x00FF
    }
}

#[inline]
fn el1_effective_asid(tcr_el1: u64, ttbr0_el1: u64, ttbr1_el1: u64) -> u16 {
    let a1 = (tcr_el1 >> 22) & 1 != 0;
    let ttbr = if a1 { ttbr1_el1 } else { ttbr0_el1 };
    ((ttbr >> TTBR_ASID_SHIFT) as u16) & el1_asid_mask(tcr_el1)
}

#[inline]
fn tlb_tag(ttbr: u64, current_el: u8, tcr_el1: u64, ttbr0_el1: u64, ttbr1_el1: u64) -> u64 {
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
fn select_stage1_el1_ttbr(va: u64, tcr_el1: u64, ttbr0_el1: u64, ttbr1_el1: u64) -> u64 {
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

/// Access type for MMU permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmuAccess {
    Read,
    Write,
    Execute,
}

/// Result of a successful address translation.
#[derive(Debug, Clone, Copy)]
pub struct TranslateResult {
    /// Physical address.
    pub pa: u64,
    /// Memory attributes index (from descriptor AttrIndx[2:0]).
    pub attr_idx: u8,
    /// Access permission bits AP[2:1].
    pub ap: u8,
    /// Privileged execute-never.
    pub pxn: bool,
    /// User execute-never.
    pub uxn: bool,
}

/// MMU translation fault.
#[derive(Debug, Clone, Copy)]
pub struct MmuFault {
    /// Faulting virtual address.
    pub va: u64,
    /// Fault address to report via FAR_ELx when taking the exception.
    pub far: u64,
    /// Page table walk level where the fault occurred (0-3).
    pub level: u8,
    /// Fault type.
    pub kind: FaultKind,
    /// Override target EL for faults that must be delivered to the hypervisor.
    pub target_el: Option<u8>,
    /// Intermediate physical address to report via HPFAR_EL2 when present.
    pub ipa: Option<u64>,
    /// Stage-2 fault on a stage-1 table walk access (ISS.S1PTW, bit 7).
    pub s1ptw: bool,
}

/// Classification of MMU faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// Translation fault -- invalid descriptor at this level.
    Translation,
    /// Access flag fault -- AF bit not set.
    AccessFlag,
    /// Permission fault -- AP bits deny the access.
    Permission,
    /// Address size fault -- address outside supported range.
    AddressSize,
}

#[inline]
fn stage1_fault(va: u64, level: u8, kind: FaultKind) -> MmuFault {
    MmuFault {
        va,
        far: va,
        level,
        kind,
        target_el: None,
        ipa: None,
        s1ptw: false,
    }
}

#[inline]
fn stage2_fault(va: u64, ipa: u64, level: u8, kind: FaultKind) -> MmuFault {
    MmuFault {
        va,
        // FAR_EL2 reports the faulting virtual address for stage-2 faults,
        // while HPFAR_EL2 carries the IPA.
        far: va,
        level,
        kind,
        target_el: Some(2),
        ipa: Some(ipa),
        s1ptw: false,
    }
}

// ---------------------------------------------------------------------------
// Syndrome encoding
// ---------------------------------------------------------------------------

impl MmuFault {
    /// Encode as ISS for ESR_EL1 Data Abort syndrome.
    ///
    /// ISS[5:0] = DFSC (Data Fault Status Code) encoding:
    /// - Translation fault = `0b0001xx` where `xx` = level
    /// - Access flag fault = `0b0010xx`
    /// - Permission fault  = `0b0011xx`
    /// - Address size fault = `0b0000xx`
    ///
    /// ISS[6] = WnR (1 for write, 0 for read).
    pub fn iss_data(&self, is_write: bool) -> u32 {
        let dfsc = self.fault_status_code();
        let wnr = if is_write { 1 << 6 } else { 0 };
        dfsc | wnr | self.s1ptw_bit()
    }

    /// Encode as ISS for ESR_EL1 Instruction Abort syndrome.
    ///
    /// ISS[5:0] = IFSC (same encoding as DFSC).
    pub fn iss_insn(&self) -> u32 {
        self.fault_status_code() | self.s1ptw_bit()
    }

    /// Common DFSC/IFSC encoding: fault-class bits [5:2] | level [1:0].
    /// Public for AT instruction (PAR_EL1.FST field).
    pub fn fault_status_code_pub(&self) -> u32 {
        self.fault_status_code()
    }

    /// Common DFSC/IFSC encoding: fault-class bits [5:2] | level [1:0].
    fn fault_status_code(&self) -> u32 {
        let class = match self.kind {
            FaultKind::AddressSize => 0b000000,
            FaultKind::Translation => 0b000100,
            FaultKind::AccessFlag => 0b001000,
            FaultKind::Permission => 0b001100,
        };
        class | (self.level as u32 & 3)
    }

    /// ISS.S1PTW (bit 7), at the same place in data and instruction aborts.
    fn s1ptw_bit(&self) -> u32 {
        u32::from(self.s1ptw) << 7
    }
}

// ---------------------------------------------------------------------------
// Top-level translate entry point
// ---------------------------------------------------------------------------

/// Translate a virtual address to a physical address.
///
/// If SCTLR_EL1.M = 0 (MMU disabled), returns identity mapping (PA = VA).
/// Otherwise performs a 4-level page table walk using the appropriate TTBR.
/// On a successful walk the result is inserted into `tlb` (if provided).
///
/// `mem` is used for physical memory reads (table walk accesses).
pub fn translate(
    a: &Aarch64ArchState,
    va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    tlb: Option<&mut Tlb>,
) -> Result<TranslateResult, MmuFault> {
    translate_inner(
        a.sctlr_el1,
        a.sctlr_el2,
        a.sctlr_el3,
        a.tcr_el1,
        a.tcr_el2,
        a.tcr_el3,
        a.ttbr0_el1,
        a.ttbr0_el2,
        a.ttbr0_el3,
        a.ttbr1_el1,
        a.ttbr1_el2,
        a.vttbr_el2,
        a.vtcr_el2,
        a.current_el,
        a.hcr_el2,
        va,
        access,
        mem,
        tlb,
    )
}

/// Like `translate()` but takes a `MmuConfig` snapshot instead of a full
/// `Aarch64ArchState`.  Returns just the PA (sufficient for FS-mode dispatch).
/// Avoids allocating a dummy `Aarch64ArchState` in `TranslatingMem`.
/// Like `translate()` but takes a `MmuConfig` snapshot instead of a full
/// `Aarch64ArchState`.  Returns `(PA, MmuFault)` so callers can propagate
/// the exact fault level and kind into ESR ISS fields.
pub fn translate_cfg(
    cfg: &MmuConfig,
    va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    mut tlb: Option<&mut Tlb>,
) -> Result<u64, MmuFault> {
    if let Some(tlb) = tlb.as_deref_mut() {
        if let Some(pa) = tlb_hit(cfg, va, access, tlb) {
            #[cfg(debug_assertions)]
            {
                tlb.quiet = true;
                let full = translate_full(cfg, va, access, mem, Some(&mut *tlb));
                tlb.quiet = false;
                debug_assert_eq!(
                    full.ok(),
                    Some(pa),
                    "TLB hit path disagrees with the full translation for {va:#x}"
                );
            }
            return Ok(pa);
        }
    }
    translate_full(cfg, va, access, mem, tlb)
}

/// Answer a translation from the TLB alone, or `None` to say the full path
/// must run: a miss, a hit the access may not use (only the full path knows
/// which stage denied it and so how to report it), the MMU off, or a VA that
/// faults before the TLB is consulted.
///
/// It is the TLB fast path of [`translate_inner`] taken out on its own: the
/// same tag and VMID for this VA, the same lookup and the same permission rule.
/// Issue #116: deriving those through `translate_inner`'s fifteen-argument
/// path cost ~16 ns of an ~18 ns hit.
#[inline]
fn tlb_hit(cfg: &MmuConfig, va: u64, access: MmuAccess, tlb: &mut Tlb) -> Option<u64> {
    let el = cfg.current_el;
    let (tag, vmid) =
        if (cfg.hcr_el2 & HCR_VM) != 0 && (el == 0 || (el == 1 && (cfg.hcr_el2 & HCR_TGE) == 0)) {
            let tge_el0 = el == 0 && (cfg.hcr_el2 & HCR_TGE) != 0;
            let stage1_ttbr = if tge_el0 || (cfg.sctlr_el1 & 1) == 0 {
                1u64 << 4
            } else {
                select_stage1_el1_ttbr(va, cfg.tcr_el1, cfg.ttbr0_el1, cfg.ttbr1_el1)
            };
            (
                tlb_tag(stage1_ttbr, el, cfg.tcr_el1, cfg.ttbr0_el1, cfg.ttbr1_el1),
                u32::from(vttbr_vmid(cfg.vttbr_el2)),
            )
        } else {
            let regime = active_regime(
                el,
                cfg.sctlr_el1,
                cfg.sctlr_el2,
                cfg.sctlr_el3,
                cfg.tcr_el1,
                cfg.tcr_el2,
                cfg.tcr_el3,
                cfg.ttbr0_el1,
                cfg.ttbr0_el2,
                cfg.ttbr0_el3,
                cfg.ttbr1_el1,
                cfg.ttbr1_el2,
                cfg.hcr_el2,
            );
            if !regime.mmu_enabled {
                return None;
            }
            let (ttbr, _, _) = if regime.split {
                select_ttbr(va, regime.tcr, regime.ttbr0, regime.ttbr1)
            } else {
                select_ttbr_single(va, regime.tcr, regime.ttbr0, regime.ha)
            }
            .ok()?;
            (
                tlb_tag(ttbr, el, cfg.tcr_el1, cfg.ttbr0_el1, cfg.ttbr1_el1),
                TLB_VMID_NONE,
            )
        };
    let hit = tlb.peek_vmid(va, tag, vmid)?;
    if !permits(hit.ap, hit.pxn, hit.uxn, access, el) {
        return None;
    }
    tlb.hits.inc();
    Some(hit.pa)
}

/// [`translate_cfg`] without the TLB fast path.
#[inline]
fn translate_full(
    cfg: &MmuConfig,
    va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    tlb: Option<&mut Tlb>,
) -> Result<u64, MmuFault> {
    translate_inner(
        cfg.sctlr_el1,
        cfg.sctlr_el2,
        cfg.sctlr_el3,
        cfg.tcr_el1,
        cfg.tcr_el2,
        cfg.tcr_el3,
        cfg.ttbr0_el1,
        cfg.ttbr0_el2,
        cfg.ttbr0_el3,
        cfg.ttbr1_el1,
        cfg.ttbr1_el2,
        cfg.vttbr_el2,
        cfg.vtcr_el2,
        cfg.current_el,
        cfg.hcr_el2,
        va,
        access,
        mem,
        tlb,
    )
    .map(|r| r.pa)
}

/// Shared core of `translate()` and `translate_cfg()`.
#[inline]
fn translate_inner(
    sctlr_el1: u64,
    sctlr_el2: u64,
    sctlr_el3: u64,
    tcr_el1: u64,
    tcr_el2: u64,
    tcr_el3: u64,
    ttbr0_el1: u64,
    ttbr0_el2: u64,
    ttbr0_el3: u64,
    ttbr1_el1: u64,
    ttbr1_el2: u64,
    vttbr_el2: u64,
    vtcr_el2: u64,
    current_el: u8,
    hcr_el2: u64,
    va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    mut tlb: Option<&mut Tlb>,
) -> Result<TranslateResult, MmuFault> {
    #[cfg(test)]
    if tlb.as_deref().is_none_or(Tlb::counting) {
        FULL_TRANSLATIONS.with(|n| n.set(n.get() + 1));
    }
    // Stage-2 applies for EL0 when VM=1, even if TGE=1 (ARM DDI0487 D8.2.3).
    // TGE=1 only suppresses stage-2 for EL1 accesses, not for EL0.
    // When TGE=1, EL0 stage-1 is architecturally bypassed (IPA = VA).
    if (hcr_el2 & HCR_VM) != 0 && (current_el == 0 || (current_el == 1 && (hcr_el2 & HCR_TGE) == 0))
    {
        let tge_el0 = current_el == 0 && (hcr_el2 & HCR_TGE) != 0;
        let vmid = vttbr_vmid(vttbr_el2);
        // The combined VA→PA translation depends on both the stage-1 regime
        // (TTBR/ASID) and the stage-2 root (VMID). Build a TLB tag that
        // captures the stage-1 side as before; VMID matching is enforced via
        // the parallel `vmids` array in the TLB.
        let stage1_ttbr = if tge_el0 || (sctlr_el1 & 1) == 0 {
            // Stage-1 bypass: use a synthetic tag that differentiates this
            // regime from any real TTBR. A zeroed table base with a bit set
            // outside the real TTBR-base range is sufficient.
            1u64 << 4
        } else {
            select_stage1_el1_ttbr(va, tcr_el1, ttbr0_el1, ttbr1_el1)
        };
        let tag = tlb_tag(stage1_ttbr, current_el, tcr_el1, ttbr0_el1, ttbr1_el1);
        if let Some(tlb_ref) = tlb.as_deref_mut() {
            if let Some(result) = tlb_ref.lookup_vmid(va, tag, vmid as u32) {
                // A denied hit falls through to the full walk: only it knows
                // whether stage 1 or stage 2 denied, and reports the right
                // target EL, level and IPA.
                if check_permissions(va, 3, result.ap, result.pxn, result.uxn, access, current_el)
                    .is_ok()
                {
                    return Ok(result);
                }
            }
        }
        let (ipa, stage1_perms) = if sctlr_el1 & 1 == 0 || tge_el0 {
            (va, Stage1Permissions::BYPASS)
        } else {
            if let Some(tlb_mut) = tlb.as_deref_mut() {
                tlb_mut.note_stage1_walk();
            }
            let stage2 = Some(Stage2Regime {
                vtcr_el2,
                vttbr_el2,
            });
            let s1 = translate_stage1_el1_no_tlb(
                va, tcr_el1, ttbr0_el1, ttbr1_el1, current_el, access, stage2, mem,
            )?;
            (
                s1.pa,
                Stage1Permissions {
                    ap: s1.ap,
                    pxn: s1.pxn,
                    uxn: s1.uxn,
                },
            )
        };
        if let Some(tlb_mut) = tlb.as_deref_mut() {
            tlb_mut.note_stage2_walk();
        }
        let result = walk_stage2_and_check(
            va,
            ipa,
            vtcr_el2,
            vttbr_el2,
            current_el,
            access,
            stage1_perms,
            mem,
        )?;
        // Cache the combined translation tagged with both the stage-2 VMID
        // and the IPA that produced it, so:
        //   * a subsequent access with the same stage-1 TTBR + stage-2 VMID
        //     hits the TLB,
        //   * `TLBI VMALLE1{,IS}` / `TLBI VMALLS12E1{,IS}` flushing this VMID
        //     drops it without disturbing other guest contexts, and
        //   * `TLBI IPAS2E1{,IS}` flushing this (VMID, IPA) pair drops only
        //     the entries that resolved through the affected IPA page,
        //     leaving other IPA mappings inside the same VMID alive.
        if let Some(tlb_mut) = tlb {
            tlb_mut.insert_vmid(va, result, tag, vmid as u32, ipa);
        }
        return Ok(result);
    }

    // Fast path: MMU disabled => identity translation.
    let regime = active_regime(
        current_el, sctlr_el1, sctlr_el2, sctlr_el3, tcr_el1, tcr_el2, tcr_el3, ttbr0_el1,
        ttbr0_el2, ttbr0_el3, ttbr1_el1, ttbr1_el2, hcr_el2,
    );

    if !regime.mmu_enabled {
        return Ok(TranslateResult {
            pa: va,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        });
    }

    let (ttbr, tsz, ha) = if regime.split {
        select_ttbr(va, regime.tcr, regime.ttbr0, regime.ttbr1)?
    } else {
        select_ttbr_single(va, regime.tcr, regime.ttbr0, regime.ha)?
    };

    let tag = tlb_tag(ttbr, current_el, tcr_el1, ttbr0_el1, ttbr1_el1);

    // TLB fast path.
    if let Some(tlb_ref) = tlb.as_deref_mut() {
        if let Some(result) = tlb_ref.lookup(va, tag) {
            check_permissions(va, 3, result.ap, result.pxn, result.uxn, access, current_el)?;
            return Ok(result);
        }
    }

    // Table base address from TTBR: bits [47:12] for 4KB granule.
    let table_base = ttbr & 0x0000_FFFF_FFFF_F000;

    // Starting level: 4KB granule, each level resolves 9 VA bits.
    let va_bits = 64 - tsz;
    let start_level = if va_bits > 39 {
        0u8
    } else if va_bits > 30 {
        1
    } else if va_bits > 21 {
        2
    } else {
        3
    };

    if let Some(tlb_mut) = tlb.as_deref_mut() {
        tlb_mut.note_stage1_walk();
    }
    let result = walk(
        va,
        table_base,
        start_level,
        access,
        mem,
        current_el,
        ha,
        None,
    )?;

    // TLB fill on success.
    if let Some(tlb_mut) = tlb {
        tlb_mut.insert(va, result, tag);
    }

    Ok(result)
}

fn translate_stage1_el1_no_tlb(
    va: u64,
    tcr_el1: u64,
    ttbr0_el1: u64,
    ttbr1_el1: u64,
    current_el: u8,
    access: MmuAccess,
    stage2: Option<Stage2Regime>,
    mem: &mut impl MemInterface,
) -> Result<TranslateResult, MmuFault> {
    let (ttbr, tsz, ha) = select_ttbr(va, tcr_el1, ttbr0_el1, ttbr1_el1)?;
    let table_base = ttbr & 0x0000_FFFF_FFFF_F000;
    let va_bits = 64 - tsz;
    let start_level = if va_bits > 39 {
        0u8
    } else if va_bits > 30 {
        1
    } else if va_bits > 21 {
        2
    } else {
        3
    };
    walk(
        va,
        table_base,
        start_level,
        access,
        mem,
        current_el,
        ha,
        stage2,
    )
}

/// Stage-1-only translation of an EL1&0 address (`AT S1E1R`/`S1E1W`): returns
/// the IPA. The stage-1 tables are still read through stage 2 when it is on.
pub fn translate_stage1_cfg(
    cfg: &MmuConfig,
    va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
) -> Result<u64, MmuFault> {
    if cfg.sctlr_el1 & 1 == 0 {
        return Ok(va);
    }
    let stage2 = (cfg.hcr_el2 & HCR_VM != 0).then_some(Stage2Regime {
        vtcr_el2: cfg.vtcr_el2,
        vttbr_el2: cfg.vttbr_el2,
    });
    translate_stage1_el1_no_tlb(
        va,
        cfg.tcr_el1,
        cfg.ttbr0_el1,
        cfg.ttbr1_el1,
        cfg.current_el,
        access,
        stage2,
        mem,
    )
    .map(|r| r.pa)
}

/// Stage-2 context a stage-1 table walk runs under.
#[derive(Debug, Clone, Copy)]
struct Stage2Regime {
    vtcr_el2: u64,
    vttbr_el2: u64,
}

/// Translate the address of a stage-1 descriptor.
///
/// Under stage 2, TTBRn_EL1 and the stage-1 table descriptors hold IPAs, so each
/// descriptor access is itself translated by stage 2 (ARM DDI0487, D8.2). A
/// fault there is a stage-2 fault to EL2 with `S1PTW` set: FAR holds the
/// original VA, HPFAR the IPA of the descriptor.
fn stage1_desc_pa(
    va: u64,
    desc_ipa: u64,
    write: bool,
    stage2: Option<Stage2Regime>,
    mem: &mut impl MemInterface,
) -> Result<u64, MmuFault> {
    let Some(s2) = stage2 else {
        return Ok(desc_ipa);
    };
    let s1ptw_fault = |level, kind| MmuFault {
        s1ptw: true,
        ..stage2_fault(va, desc_ipa, level, kind)
    };
    let cfg = Stage2Config::parse(s2.vtcr_el2);
    let walk = walk_stage2(desc_ipa, s2.vttbr_el2, &cfg, mem)
        .map_err(|fault| s1ptw_fault(fault.level, fault.kind))?;
    let allowed = walk.perms.readable && (!write || walk.perms.writable);
    if !allowed {
        return Err(s1ptw_fault(walk.level, FaultKind::Permission));
    }
    Ok(walk.pa)
}

/// Stage-1 permissions as seen by a combined stage-1 + stage-2 translation.
///
/// When stage 1 is bypassed (`SCTLR_EL1.M = 0`, or EL0 under `HCR_EL2.TGE = 1`)
/// there is no stage-1 descriptor to restrict the access, so the identity value
/// grants EL0 read/write/execute and lets stage 2 be the only restriction.
#[derive(Debug, Clone, Copy)]
struct Stage1Permissions {
    ap: u8,
    pxn: bool,
    uxn: bool,
}

impl Stage1Permissions {
    /// Permissions for a bypassed stage 1: `AP = 0b01` is "EL0 accessible,
    /// read/write" in the encoding `check_permissions` consumes.
    const BYPASS: Self = Self {
        ap: 0b01,
        pxn: false,
        uxn: false,
    };
}

fn walk_stage2_and_check(
    va: u64,
    ipa: u64,
    vtcr_el2: u64,
    vttbr_el2: u64,
    current_el: u8,
    access: MmuAccess,
    stage1: Stage1Permissions,
    mem: &mut impl MemInterface,
) -> Result<TranslateResult, MmuFault> {
    let cfg = Stage2Config::parse(vtcr_el2);
    let walk = walk_stage2(ipa, vttbr_el2, &cfg, mem).map_err(|fault| match fault.kind {
        FaultKind::Translation => stage2_fault(va, ipa, fault.level, FaultKind::Translation),
        FaultKind::AccessFlag => stage2_fault(va, ipa, fault.level, FaultKind::AccessFlag),
        FaultKind::Permission => stage2_fault(va, ipa, fault.level, FaultKind::Permission),
        FaultKind::AddressSize => stage2_fault(va, ipa, fault.level, FaultKind::AddressSize),
    })?;

    if !walk.perms.check(
        current_el,
        access == MmuAccess::Write,
        access == MmuAccess::Execute,
    ) {
        return Err(stage2_fault(va, ipa, walk.level, FaultKind::Permission));
    }

    // The combined result is cached in the TLB, and the TLB hit path re-runs
    // `check_permissions()` on the cached `ap` / `pxn` / `uxn`. Returning the
    // zeroed stage-1 encoding here would make every cached stage-2 entry read
    // as "no EL0 access" (`ap & 1 == 0`), so the first EL0 access to a page
    // would walk and succeed while every later one took a bogus level-3
    // permission fault. Fold the two stages into one stage-1-shaped encoding
    // so the re-check sees the real effective permissions:
    //   * `AP[0]`  — EL0 may access: stage 1 allows it and stage 2 is readable
    //   * `AP[1]`  — read-only: either stage says so
    //   * `UXN`    — EL0 execute-never: either stage says so
    //   * `PXN`    — EL1 execute-never: either stage says so
    let el0_access = stage1.ap & 0b01 != 0 && walk.perms.readable;
    let read_only = stage1.ap & 0b10 != 0 || !walk.perms.writable;
    Ok(TranslateResult {
        pa: walk.pa,
        attr_idx: walk.attr_idx,
        ap: u8::from(el0_access) | (u8::from(read_only) << 1),
        pxn: stage1.pxn || !walk.perms.el1_executable,
        uxn: stage1.uxn || !walk.perms.el0_executable,
    })
}

fn select_ttbr(
    va: u64,
    tcr_el1: u64,
    ttbr0_el1: u64,
    ttbr1_el1: u64,
) -> Result<(u64, u32, bool), MmuFault> {
    let t0sz = (tcr_el1 & 0x3F) as u32;
    let t1sz = ((tcr_el1 >> 16) & 0x3F) as u32;
    let epd0 = (tcr_el1 >> 7) & 1 != 0;
    let epd1 = (tcr_el1 >> 23) & 1 != 0;
    let ha = (tcr_el1 >> 39) & 1 != 0;

    if va_in_lower_range(va, t0sz) {
        if epd0 {
            return Err(stage1_fault(va, 0, FaultKind::Translation));
        }
        return Ok((ttbr0_el1, t0sz, ha));
    }

    if va_in_upper_range(va, t1sz) {
        if epd1 {
            return Err(stage1_fault(va, 0, FaultKind::Translation));
        }
        return Ok((ttbr1_el1, t1sz, ha));
    }

    Err(stage1_fault(va, 0, FaultKind::AddressSize))
}

fn select_ttbr_single(
    va: u64,
    tcr: u64,
    ttbr0: u64,
    ha: bool,
) -> Result<(u64, u32, bool), MmuFault> {
    let t0sz = (tcr & 0x3F) as u32;
    if va_in_lower_range(va, t0sz) {
        Ok((ttbr0, t0sz, ha))
    } else {
        Err(stage1_fault(va, 0, FaultKind::AddressSize))
    }
}

const HCR_E2H: u64 = 1u64 << 34;

struct ActiveRegime {
    mmu_enabled: bool,
    split: bool,
    tcr: u64,
    ttbr0: u64,
    ttbr1: u64,
    ha: bool,
}

fn active_regime(
    current_el: u8,
    sctlr_el1: u64,
    sctlr_el2: u64,
    sctlr_el3: u64,
    tcr_el1: u64,
    tcr_el2: u64,
    tcr_el3: u64,
    ttbr0_el1: u64,
    ttbr0_el2: u64,
    ttbr0_el3: u64,
    ttbr1_el1: u64,
    ttbr1_el2: u64,
    hcr_el2: u64,
) -> ActiveRegime {
    match current_el {
        2 => {
            let split = (hcr_el2 & HCR_E2H) != 0;
            ActiveRegime {
                mmu_enabled: sctlr_el2 & 1 != 0,
                split,
                tcr: tcr_el2,
                ttbr0: ttbr0_el2,
                ttbr1: if split { ttbr1_el2 } else { 0 },
                ha: if split {
                    (tcr_el2 >> 39) & 1 != 0
                } else {
                    (tcr_el2 >> 21) & 1 != 0
                },
            }
        }
        3 => ActiveRegime {
            mmu_enabled: sctlr_el3 & 1 != 0,
            split: false,
            tcr: tcr_el3,
            ttbr0: ttbr0_el3,
            ttbr1: 0,
            ha: (tcr_el3 >> 21) & 1 != 0,
        },
        _ => ActiveRegime {
            mmu_enabled: sctlr_el1 & 1 != 0,
            split: true,
            tcr: tcr_el1,
            ttbr0: ttbr0_el1,
            ttbr1: ttbr1_el1,
            ha: (tcr_el1 >> 39) & 1 != 0,
        },
    }
}

#[inline]
fn va_in_lower_range(va: u64, tsz: u32) -> bool {
    let ia_bits = 64u32.saturating_sub(tsz);
    if ia_bits >= 64 {
        return true;
    }
    if ia_bits == 0 {
        return false;
    }
    let top_mask = !((1u64 << ia_bits) - 1);
    va & top_mask == 0
}

#[inline]
fn va_in_upper_range(va: u64, tsz: u32) -> bool {
    let ia_bits = 64u32.saturating_sub(tsz);
    if ia_bits == 0 {
        return false;
    }
    if ia_bits >= 64 {
        return va == u64::MAX;
    }
    let top_mask = !((1u64 << ia_bits) - 1);
    va & top_mask == top_mask
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Granule {
    K4,
    K16,
    K64,
}

impl Granule {
    fn page_shift(self) -> u32 {
        match self {
            Self::K4 => 12,
            Self::K16 => 14,
            Self::K64 => 16,
        }
    }

    fn bits_per_level(self) -> u32 {
        match self {
            Self::K4 => 9,
            Self::K16 => 11,
            Self::K64 => 13,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Stage2Config {
    t0sz: u32,
    sl0: u32,
    tg0: Granule,
    ha: bool,
}

impl Stage2Config {
    fn parse(vtcr: u64) -> Self {
        let tg0 = match (vtcr >> 14) & 0x3 {
            0 => Granule::K4,
            1 => Granule::K64,
            2 => Granule::K16,
            _ => Granule::K4,
        };
        Self {
            t0sz: (vtcr & 0x3F) as u32,
            sl0: ((vtcr >> 6) & 0x3) as u32,
            tg0,
            ha: (vtcr >> 21) & 1 != 0,
        }
    }

    fn start_level(self) -> u8 {
        match self.tg0 {
            Granule::K4 => match self.sl0 {
                0 => 2,
                1 => 1,
                2 => 0,
                _ => 2,
            },
            Granule::K16 => match self.sl0 {
                0 => 3,
                1 => 2,
                2 => 1,
                3 => 0,
                _ => 3,
            },
            Granule::K64 => match self.sl0 {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => 3,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Stage2Permissions {
    readable: bool,
    writable: bool,
    el1_executable: bool,
    el0_executable: bool,
}

impl Stage2Permissions {
    fn check(self, el: u8, is_write: bool, is_fetch: bool) -> bool {
        if is_write && !self.writable {
            return false;
        }
        if !is_write && !is_fetch && !self.readable {
            return false;
        }
        if is_fetch {
            if el == 0 {
                return self.el0_executable;
            }
            return self.el1_executable;
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct Stage2WalkResult {
    pa: u64,
    perms: Stage2Permissions,
    attr_idx: u8,
    level: u8,
}

fn stage2_oa_mask(shift: u32) -> u64 {
    0x0000_FFFF_FFFF_F000u64 & !((1u64 << shift) - 1)
}

fn stage2_table_addr(desc: u64, granule: Granule) -> u64 {
    desc & stage2_oa_mask(granule.page_shift())
}

fn stage2_permissions(desc: u64) -> Stage2Permissions {
    let s2ap = ((desc >> 6) & 0x3) as u8;
    // Descriptor bits [54:53] are the two-bit `XN[1:0]` field, not a pair of
    // independent per-EL execute-never bits (ARM DDI0487, stage-2 attribute
    // fields under FEAT_XNX):
    //
    //   XN[1:0]  EL0 execute  EL1 execute
    //     0b00       yes          yes
    //     0b01       no           yes
    //     0b10       no           no
    //     0b11       yes          no
    //
    // Without FEAT_XNX, bit 53 is RES0 and bit 54 alone is `XN` for both ELs —
    // which the same table already covers, since 0b00 and 0b10 are exactly the
    // "executable at both" / "executable at neither" rows.
    let xn = (desc >> 53) & 0x3;
    Stage2Permissions {
        readable: s2ap & 0x1 != 0,
        writable: s2ap & 0x2 != 0,
        el1_executable: xn == 0b00 || xn == 0b01,
        el0_executable: xn == 0b00 || xn == 0b11,
    }
}

fn walk_stage2(
    ipa: u64,
    vttbr_el2: u64,
    cfg: &Stage2Config,
    mem: &mut impl MemInterface,
) -> Result<Stage2WalkResult, MmuFault> {
    fn walk_stage2_from_level(
        ipa: u64,
        vttbr_el2: u64,
        cfg: &Stage2Config,
        mem: &mut impl MemInterface,
        start_level: u8,
    ) -> Result<Stage2WalkResult, MmuFault> {
        let page_shift = cfg.tg0.page_shift();
        let bits_per_level = cfg.tg0.bits_per_level();
        let mut table_base = vttbr_el2 & stage2_oa_mask(page_shift);
        let ipa_bits = 64u32.saturating_sub(cfg.t0sz);
        if ipa_bits < page_shift {
            return Err(stage1_fault(ipa, 0, FaultKind::AddressSize));
        }

        for level in start_level..=3u8 {
            let shift = page_shift + (3 - level) as u32 * bits_per_level;
            let index_mask = (1u64 << bits_per_level) - 1;
            let index = (ipa >> shift) & index_mask;
            let desc_addr = table_base + index * 8;
            let desc = mem
                .read(desc_addr, 8, AccessType::Load)
                .map_err(|_| stage1_fault(ipa, level, FaultKind::Translation))?;

            if desc & 1 == 0 {
                return Err(stage1_fault(ipa, level, FaultKind::Translation));
            }

            if level < 3 && desc & 0x3 == 0x3 {
                table_base = stage2_table_addr(desc, cfg.tg0);
                continue;
            }

            let is_block = level < 3 && desc & 0x2 == 0;
            let is_page = level == 3 && desc & 0x3 == 0x3;
            if !is_block && !is_page {
                return Err(stage1_fault(ipa, level, FaultKind::Translation));
            }

            if desc & (1u64 << 10) == 0 && !cfg.ha {
                return Err(stage1_fault(ipa, level, FaultKind::AccessFlag));
            }

            let block_shift = shift;
            let block_mask = (1u64 << block_shift) - 1;
            let pa = (desc & stage2_oa_mask(block_shift)) | (ipa & block_mask);
            return Ok(Stage2WalkResult {
                pa,
                perms: stage2_permissions(desc),
                attr_idx: ((desc >> 2) & 0x7) as u8,
                level,
            });
        }

        Err(stage1_fault(ipa, 3, FaultKind::Translation))
    }

    let page_shift = cfg.tg0.page_shift();
    let start_level = cfg.start_level();
    let ipa_bits = 64u32.saturating_sub(cfg.t0sz);
    if ipa_bits < page_shift {
        return Err(stage1_fault(ipa, 0, FaultKind::AddressSize));
    }

    match walk_stage2_from_level(ipa, vttbr_el2, cfg, mem, start_level) {
        Ok(result) => Ok(result),
        Err(fault)
            if matches!(cfg.tg0, Granule::K4)
                && cfg.sl0 == 2
                && start_level == 0
                && fault.kind == FaultKind::Translation =>
        {
            walk_stage2_from_level(ipa, vttbr_el2, cfg, mem, 1)
        }
        Err(fault) => Err(fault),
    }
}

// ---------------------------------------------------------------------------
// Internal page table walk
// ---------------------------------------------------------------------------

/// Perform the page table walk from `start_level` to level 3.
///
/// Each level indexes into a 512-entry table (9 bits of VA) using 8-byte
/// descriptors read from physical memory via `mem.read()`.
fn walk(
    va: u64,
    table_base: u64,
    start_level: u8,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    current_el: u8,
    ha: bool,
    stage2: Option<Stage2Regime>,
) -> Result<TranslateResult, MmuFault> {
    let mut table_addr = table_base;

    for level in start_level..=3 {
        // VA index bits for this level:
        //   Level 0: VA[47:39]  (shift = 39)
        //   Level 1: VA[38:30]  (shift = 30)
        //   Level 2: VA[29:21]  (shift = 21)
        //   Level 3: VA[20:12]  (shift = 12)
        let shift = ((3 - level) as u64) * 9 + 12;
        let index = (va >> shift) & 0x1FF;

        // Read the 8-byte descriptor at physical address.
        let desc_addr = table_addr + index * 8;
        let desc_pa = stage1_desc_pa(va, desc_addr, false, stage2, mem)?;
        let desc = mem
            .read(desc_pa, 8, AccessType::Load)
            .map_err(|_| stage1_fault(va, level, FaultKind::Translation))?;

        // Bit 0 = valid.
        if desc & 1 == 0 {
            return Err(stage1_fault(va, level, FaultKind::Translation));
        }

        if level == 3 {
            // Level 3: must be a page descriptor (bits[1:0] = 0b11).
            if desc & 0x3 != 0x3 {
                return Err(stage1_fault(va, level, FaultKind::Translation));
            }
            return finish_page(
                va, desc, desc_addr, level, access, mem, current_el, ha, 12, stage2,
            );
        }

        // Levels 0-2: bit 1 distinguishes table (1) vs block (0).
        if desc & 0x2 == 0 {
            // Block descriptor (valid at level 1 and level 2 only).
            return match level {
                1 => finish_page(
                    va, desc, desc_addr, level, access, mem, current_el, ha, 30, stage2,
                ),
                2 => finish_page(
                    va, desc, desc_addr, level, access, mem, current_el, ha, 21, stage2,
                ),
                _ => Err(stage1_fault(va, level, FaultKind::Translation)),
            };
        }

        // Table descriptor: next-level table address = desc[47:12].
        table_addr = desc & 0x0000_FFFF_FFFF_F000;
    }

    // Should never reach here -- the loop covers levels start..=3.
    Err(stage1_fault(va, 3, FaultKind::Translation))
}

/// Extract the physical address and attributes from a page/block descriptor,
/// check permissions, and return the `TranslateResult`.
///
/// `page_shift` is 12 for 4KB pages, 21 for 2MB blocks, 30 for 1GB blocks.
///
/// Hardware Access Flag (HA): when `ha=true` and `AF=0` in the descriptor,
/// the hardware sets `AF=1` by writing the updated descriptor back to memory
/// (atomically on real hardware; plain write here since we're single-threaded
/// per-vCPU). This avoids software AF fault handling.
fn finish_page(
    va: u64,
    desc: u64,
    desc_addr: u64,
    level: u8,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    current_el: u8,
    ha: bool,
    page_shift: u32,
    stage2: Option<Stage2Regime>,
) -> Result<TranslateResult, MmuFault> {
    // Physical base address from descriptor bits [47:page_shift].
    let pa_mask = 0x0000_FFFF_FFFF_F000u64 & !((1u64 << page_shift) - 1);
    let pa_base = desc & pa_mask;

    // Offset within the page/block.
    let offset_mask = (1u64 << page_shift) - 1;
    let pa = pa_base | (va & offset_mask);

    // Descriptor attribute fields.
    let attr_idx = ((desc >> 2) & 0x7) as u8; // AttrIndx[2:0]
    let ap = ((desc >> 6) & 0x3) as u8; // AP[2:1]
    let pxn = desc & (1u64 << 53) != 0;
    let uxn = desc & (1u64 << 54) != 0;
    let af = desc & (1u64 << 10) != 0;

    if !af {
        if ha {
            // Hardware Access Flag management (TCR.HA=1): set AF in the
            // page table entry in memory, avoiding a software AF fault.
            let updated = desc | (1u64 << 10);
            let desc_pa = stage1_desc_pa(va, desc_addr, true, stage2, mem)?;
            let _ = mem.write(desc_pa, 8, updated, AccessType::Store);
        } else {
            return Err(stage1_fault(va, level, FaultKind::AccessFlag));
        }
    }

    // Permission check.
    check_permissions(va, level, ap, pxn, uxn, access, current_el)?;

    Ok(TranslateResult {
        pa,
        attr_idx,
        ap,
        pxn,
        uxn,
    })
}

// ---------------------------------------------------------------------------
// Permission checks
// ---------------------------------------------------------------------------

/// Check access permissions from AP[2:1] bits.
///
/// AP[2:1] encoding (EL1 accesses, 4KB granule):
///
/// | AP[2:1] | EL1       | EL0       |
/// |---------|-----------|-----------|
/// | `00`    | RW        | No access |
/// | `01`    | RW        | RW        |
/// | `10`    | RO        | No access |
/// | `11`    | RO        | RO        |
///
/// Enforces AP read/write rules plus PXN/UXN execute permissions for EL0/EL1/EL2/EL3.
fn check_permissions(
    va: u64,
    level: u8,
    ap: u8,
    pxn: bool,
    uxn: bool,
    access: MmuAccess,
    current_el: u8,
) -> Result<(), MmuFault> {
    if permits(ap, pxn, uxn, access, current_el) {
        Ok(())
    } else {
        Err(stage1_fault(va, level, FaultKind::Permission))
    }
}

/// The rule [`check_permissions`] enforces, as a plain answer: may an access
/// of this kind at `current_el` use a page with these cached permissions.
#[inline]
fn permits(ap: u8, pxn: bool, uxn: bool, access: MmuAccess, current_el: u8) -> bool {
    match (current_el, access) {
        (0, MmuAccess::Read) => ap & 0x1 != 0,
        (0, MmuAccess::Write) => ap == 0b01,
        (0, MmuAccess::Execute) => ap & 0x1 != 0 && !uxn,
        (_, MmuAccess::Read) => true,
        (_, MmuAccess::Write) => ap & 0x2 == 0,
        (_, MmuAccess::Execute) => !pxn,
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use helm_core::{AccessType, MemFault, MemInterface};

    // -----------------------------------------------------------------------
    // Test memory: sparse physical memory backed by a HashMap.
    // -----------------------------------------------------------------------

    struct TestMem {
        data: std::collections::HashMap<u64, u64>,
    }

    impl TestMem {
        fn new() -> Self {
            Self {
                data: std::collections::HashMap::new(),
            }
        }

        /// Store a u64 at the given physical address (8-byte aligned).
        fn store_u64(&mut self, addr: u64, val: u64) {
            self.data.insert(addr, val);
        }
    }

    impl MemInterface for TestMem {
        fn read(&mut self, addr: u64, size: usize, _ty: AccessType) -> Result<u64, MemFault> {
            if size == 8 {
                Ok(*self.data.get(&addr).unwrap_or(&0))
            } else {
                Ok(0)
            }
        }

        fn write(
            &mut self,
            _addr: u64,
            _size: usize,
            _val: u64,
            _ty: AccessType,
        ) -> Result<(), MemFault> {
            Ok(())
        }
    }

    // -----------------------------------------------------------------------
    // Helpers to construct arch state with MMU on / off.
    // -----------------------------------------------------------------------

    fn make_state_mmu_off() -> Aarch64ArchState {
        let mut a = Aarch64ArchState::new();
        a.sctlr_el1 = 0; // MMU off
        a
    }

    fn make_state_mmu_on() -> Aarch64ArchState {
        let mut a = Aarch64ArchState::new();
        a.sctlr_el1 = 1; // MMU on (bit 0 = M)
        a.current_el = 1;
        a
    }

    fn map_lower_l3_page(
        a: &mut Aarch64ArchState,
        mem: &mut TestMem,
        va: u64,
        page_pa: u64,
        leaf_extra: u64,
    ) {
        a.tcr_el1 = (a.tcr_el1 & !((0x3Fu64 << 16) | 0x3F)) | 25 | (25 << 16);
        let l1_base: u64 = 0x1_0000;
        let l2_table: u64 = 0x2_0000;
        let l3_table: u64 = 0x3_0000;
        a.ttbr0_el1 = l1_base;

        let l1_index = ((va >> 30) & 0x1FF) * 8;
        let l2_index = ((va >> 21) & 0x1FF) * 8;
        let l3_index = ((va >> 12) & 0x1FF) * 8;

        mem.store_u64(l1_base + l1_index, l2_table | 0x3);
        mem.store_u64(l2_table + l2_index, l3_table | 0x3);
        mem.store_u64(l3_table + l3_index, (page_pa & !0xFFF) | leaf_extra | 0x3);
    }

    fn map_stage2_l3_page(
        mem: &mut TestMem,
        vttbr: u64,
        l3_table: u64,
        ipa: u64,
        pa: u64,
        leaf_extra: u64,
    ) {
        let l2_index = ((ipa >> 21) & 0x1FF) * 8;
        let l3_index = ((ipa >> 12) & 0x1FF) * 8;
        mem.store_u64(vttbr + l2_index, l3_table | 0x3);
        mem.store_u64(l3_table + l3_index, (pa & !0xFFF) | leaf_extra | 0x3);
    }

    /// Map the stage-1 tables of `map_lower_l3_page` (IPA `0x1_0000`, `0x2_0000`,
    /// `0x3_0000`) at stage 2, `offset` bytes away from their IPA.
    fn map_stage1_tables_at_stage2(mem: &mut TestMem, vttbr: u64, l3_table: u64, offset: u64) {
        for ipa in [0x1_0000u64, 0x2_0000, 0x3_0000] {
            map_stage2_l3_page(
                mem,
                vttbr,
                l3_table,
                ipa,
                ipa + offset,
                (1 << 10) | (0b11 << 6),
            );
        }
    }

    /// Issue #33: the JIT keeps an inline copy of translations and drops it
    /// when this counter moves, so an invalidation that forgot to bump it
    /// would leave compiled code reading through a stale mapping.
    #[test]
    fn every_tlb_invalidation_bumps_the_generation() {
        let mut tlb = Tlb::new();
        let mut last = tlb.generation();
        let mut bumped = |tlb: &Tlb, what: &str| {
            assert_ne!(tlb.generation(), last, "{what} did not bump the generation");
            last = tlb.generation();
        };
        tlb.flush();
        bumped(&tlb, "flush");
        tlb.invalidate_va(0x1000);
        bumped(&tlb, "invalidate_va");
        tlb.flush_asid(3);
        bumped(&tlb, "flush_asid");
        tlb.flush_vmid(3);
        bumped(&tlb, "flush_vmid");
        tlb.flush_ipa(3, 0x2000);
        bumped(&tlb, "flush_ipa");
    }

    #[test]
    fn filling_the_tlb_does_not_bump_the_generation() {
        let mut tlb = Tlb::new();
        let before = tlb.generation();
        let result = TranslateResult {
            pa: 0x2000,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };
        tlb.insert(0x1000, result, 7);
        assert!(tlb.lookup(0x1000, 7).is_some());
        assert_eq!(tlb.generation(), before);
    }

    #[test]
    fn tlb_flush_asid_only_removes_matching_entries() {
        let mut tlb = Tlb::new();
        let result = TranslateResult {
            pa: 0x8000_0000,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };

        tlb.insert(0x1000, result, 0x0012_0000_0000_0000);
        tlb.insert(0x2000, result, 0x0034_0000_0000_0000);

        assert!(tlb.lookup(0x1000, 0x0012_0000_0000_0000).is_some());
        assert!(tlb.lookup(0x2000, 0x0034_0000_0000_0000).is_some());

        tlb.flush_asid(0x12);

        assert!(tlb.lookup(0x1000, 0x0012_0000_0000_0000).is_none());
        assert!(tlb.lookup(0x2000, 0x0034_0000_0000_0000).is_some());
    }

    #[test]
    fn tlb_tag_uses_ttbr1_asid_when_a1_set() {
        let tcr_el1 = (1u64 << 22) | (1u64 << 36);
        let ttbr0_el1 = 0x0011_0000_0001_0000;
        let ttbr1_el1 = 0x00aa_0000_0002_0000;
        let selected_ttbr = ttbr0_el1;

        let tag = tlb_tag(selected_ttbr, 1, tcr_el1, ttbr0_el1, ttbr1_el1);

        assert_eq!(tag & TTBR_BASE_MASK, selected_ttbr & TTBR_BASE_MASK);
        assert_eq!((tag >> TTBR_ASID_SHIFT) as u16, 0x00aa);
    }

    #[test]
    fn tlb_lookup_with_distinct_vmid_misses() {
        // Insert a stage-2 entry under VMID 1 and confirm a lookup under
        // VMID 2 misses without disturbing the stored entry. This is the
        // observable VMID-aware contract the rest of the engine depends on.
        let mut tlb = Tlb::new();
        let result = TranslateResult {
            pa: 0x4000_0000,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };

        tlb.insert_vmid(0x1000, result, 0xdead_0000_0000_0000, 1, 0x4000_0000);

        assert!(tlb.lookup_vmid(0x1000, 0xdead_0000_0000_0000, 1).is_some());
        assert!(tlb.lookup_vmid(0x1000, 0xdead_0000_0000_0000, 2).is_none());
        // Also: the legacy `lookup()` (which targets `TLB_VMID_NONE`) must
        // not alias onto VMID-tagged entries.
        assert!(tlb.lookup(0x1000, 0xdead_0000_0000_0000).is_none());
    }

    #[test]
    fn tlb_flush_vmid_only_removes_matching_vmid_entries() {
        let mut tlb = Tlb::new();
        let r = TranslateResult {
            pa: 0,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };

        tlb.insert_vmid(0x1000, r, 0x1000_0000_0000_0000, 1, 0xa000);
        tlb.insert_vmid(0x2000, r, 0x2000_0000_0000_0000, 2, 0xb000);
        tlb.insert(0x3000, r, 0x3000_0000_0000_0000); // non-stage-2

        tlb.flush_vmid(1);

        assert!(tlb.lookup_vmid(0x1000, 0x1000_0000_0000_0000, 1).is_none());
        assert!(tlb.lookup_vmid(0x2000, 0x2000_0000_0000_0000, 2).is_some());
        assert!(tlb.lookup(0x3000, 0x3000_0000_0000_0000).is_some());
    }

    #[test]
    fn tlb_flush_keeps_no_vmid_entries_after_full_flush() {
        let mut tlb = Tlb::new();
        let r = TranslateResult {
            pa: 0,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };
        tlb.insert_vmid(0x1000, r, 0x1, 7, 0xc000);
        tlb.insert(0x2000, r, 0x2);

        tlb.flush();

        assert!(tlb.lookup_vmid(0x1000, 0x1, 7).is_none());
        assert!(tlb.lookup(0x2000, 0x2).is_none());
    }

    #[test]
    fn tlb_flush_ipa_only_drops_matching_vmid_and_ipa() {
        let mut tlb = Tlb::new();
        let r = TranslateResult {
            pa: 0,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };
        // Two stage-2 entries inside VMID 1 mapping different IPAs.
        tlb.insert_vmid(0x1000, r, 0xaaaa, 1, 0x4000_0000);
        tlb.insert_vmid(0x2000, r, 0xbbbb, 1, 0x4000_1000);
        // One stage-2 entry inside VMID 2 with the same IPA as the first.
        tlb.insert_vmid(0x3000, r, 0xcccc, 2, 0x4000_0000);
        // One non-stage-2 entry whose tag happens to equal the IPA we're
        // about to flush; it must not be dropped because TLB_VMID_NONE
        // never matches a real VMID.
        tlb.insert(0x4000, r, 0xdddd);

        tlb.flush_ipa(1, 0x4000_0000);

        assert!(tlb.lookup_vmid(0x1000, 0xaaaa, 1).is_none());
        // Different IPA inside the same VMID survives.
        assert!(tlb.lookup_vmid(0x2000, 0xbbbb, 1).is_some());
        // Same IPA but different VMID survives.
        assert!(tlb.lookup_vmid(0x3000, 0xcccc, 2).is_some());
        // Non-stage-2 entry survives.
        assert!(tlb.lookup(0x4000, 0xdddd).is_some());
    }

    #[test]
    fn tlb_flush_ipa_treats_low_bits_as_page_offset() {
        let mut tlb = Tlb::new();
        let r = TranslateResult {
            pa: 0,
            attr_idx: 0,
            ap: 0,
            pxn: false,
            uxn: false,
        };
        tlb.insert_vmid(0x9000, r, 0xeeee, 3, 0x8000_0000);

        // Argument with low 12 bits set must still match the page.
        tlb.flush_ipa(3, 0x8000_0fff);
        assert!(tlb.lookup_vmid(0x9000, 0xeeee, 3).is_none());
    }

    #[test]
    fn vttbr_vmid_extracts_high_16_bits() {
        assert_eq!(vttbr_vmid(0x0000_0000_0000_0000), 0);
        assert_eq!(vttbr_vmid(0x00aa_0000_0000_0000), 0x00aa);
        assert_eq!(vttbr_vmid(0xbeef_0000_0000_0000), 0xbeef);
    }

    // -----------------------------------------------------------------------
    // Test: MMU disabled => identity translation.
    // -----------------------------------------------------------------------

    #[test]
    fn mmu_off_identity_translation() {
        let a = make_state_mmu_off();
        let mut mem = TestMem::new();
        let result = translate(&a, 0x4000_0000, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, 0x4000_0000);
    }

    // -----------------------------------------------------------------------
    // Test: Level 2 block descriptor (2 MB).
    // -----------------------------------------------------------------------

    #[test]
    fn level2_block_2mb() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 16; // T0SZ=16 => 48-bit VA, start at level 0
        let mut mem = TestMem::new();

        let pgd_base: u64 = 0x1_0000;
        a.ttbr0_el1 = pgd_base;

        // L0[0] -> table at 0x2_0000
        let l1_table: u64 = 0x2_0000;
        mem.store_u64(pgd_base, l1_table | 0x3); // valid table

        // L1[0] -> table at 0x3_0000
        let l2_table: u64 = 0x3_0000;
        mem.store_u64(l1_table, l2_table | 0x3); // valid table

        // L2[0] -> 2 MB block at PA 0x8000_0000
        let block_pa: u64 = 0x8000_0000;
        mem.store_u64(l2_table, block_pa | (1 << 10) | 0x1); // valid block (bit1=0, bit0=1)

        // VA 0x10_0000: L0 idx=0, L1 idx=0, L2 idx=0, offset=0x10_0000
        let va = 0x0000_0000_0010_0000;
        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, block_pa | (va & 0x1F_FFFF));
    }

    // -----------------------------------------------------------------------
    // Test: Level 3 page descriptor (4 KB).
    // -----------------------------------------------------------------------

    #[test]
    fn level3_page_4kb() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25; // T0SZ=25 => 39-bit VA, start at level 1
        let mut mem = TestMem::new();

        let l1_base: u64 = 0x1_0000;
        a.ttbr0_el1 = l1_base;

        // L1[0] -> table at 0x2_0000
        let l2_table: u64 = 0x2_0000;
        mem.store_u64(l1_base, l2_table | 0x3);

        // L2[0] -> table at 0x3_0000
        let l3_table: u64 = 0x3_0000;
        mem.store_u64(l2_table, l3_table | 0x3);

        // L3[0] -> 4KB page at PA 0x5_0000
        let page_pa: u64 = 0x5_0000;
        mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3); // valid page

        let va = 0x0000_0000_0000_0042;
        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, page_pa | 0x42);
    }

    // -----------------------------------------------------------------------
    // Test: Translation fault from invalid descriptor.
    // -----------------------------------------------------------------------

    #[test]
    fn translation_fault_invalid_descriptor() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25;
        let mut mem = TestMem::new();

        let l1_base: u64 = 0x1_0000;
        a.ttbr0_el1 = l1_base;

        // L1[0] = 0 (invalid).
        mem.store_u64(l1_base, 0);

        let result = translate(&a, 0x0, MmuAccess::Read, &mut mem, None);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert_eq!(fault.kind, FaultKind::Translation);
        assert_eq!(fault.level, 1);
    }

    // -----------------------------------------------------------------------
    // Test: Permission fault -- write to read-only mapping.
    // -----------------------------------------------------------------------

    #[test]
    fn permission_fault_write_to_ro() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25;
        let mut mem = TestMem::new();

        let l1_base: u64 = 0x1_0000;
        a.ttbr0_el1 = l1_base;

        // L1[0] -> table
        let l2_table: u64 = 0x2_0000;
        mem.store_u64(l1_base, l2_table | 0x3);

        // L2[0] -> table
        let l3_table: u64 = 0x3_0000;
        mem.store_u64(l2_table, l3_table | 0x3);

        // L3[0] -> page with AP=0b10 (RO at EL1)
        let page_pa: u64 = 0x5_0000;
        let ap_ro: u64 = 0b10 << 6;
        mem.store_u64(l3_table, page_pa | (1 << 10) | ap_ro | 0x3);

        // Read should succeed.
        let result = translate(&a, 0, MmuAccess::Read, &mut mem, None);
        assert!(result.is_ok());

        // Write should fail with Permission fault.
        let result = translate(&a, 0, MmuAccess::Write, &mut mem, None);
        assert!(result.is_err());
        let fault = result.unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    // -----------------------------------------------------------------------
    // Test: TTBR1 selected for upper-half (kernel) addresses.
    // -----------------------------------------------------------------------

    #[test]
    fn ttbr1_for_upper_addresses() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25 | (25 << 16); // T0SZ=25, T1SZ=25
        let mut mem = TestMem::new();

        // TTBR0 for lower half.
        let ttbr0_base: u64 = 0x1_0000;
        a.ttbr0_el1 = ttbr0_base;

        // TTBR1 for upper half.
        let ttbr1_base: u64 = 0xA_0000;
        a.ttbr1_el1 = ttbr1_base;

        // Use a kernel VA whose L1/L2/L3 indices are all 0 within the
        // TTBR1 address space.  With T1SZ=25 the VA range starts at
        // 0xFFFF_FF80_0000_0000.  L1[0], L2[0], L3[0].
        let va = 0xFFFF_FF80_0000_0000u64;

        // Set up TTBR1 page tables for kernel VA.
        let l2_table: u64 = 0xB_0000;
        mem.store_u64(ttbr1_base, l2_table | 0x3); // L1[0]
        let l3_table: u64 = 0xC_0000;
        mem.store_u64(l2_table, l3_table | 0x3); // L2[0]
        let page_pa: u64 = 0xD_0000;
        mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3); // L3[0]

        // Upper-half VA (bit63=1): should use TTBR1.
        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, page_pa | (va & 0xFFF));
    }

    // -----------------------------------------------------------------------
    // Test: Level 1 block descriptor (1 GB).
    // -----------------------------------------------------------------------

    #[test]
    fn level1_block_1gb() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 16; // T0SZ=16 => 48-bit VA, start at level 0
        let mut mem = TestMem::new();

        let pgd_base: u64 = 0x1_0000;
        a.ttbr0_el1 = pgd_base;

        // L0[0] -> table at 0x2_0000
        let l1_table: u64 = 0x2_0000;
        mem.store_u64(pgd_base, l1_table | 0x3);

        // L1[0] -> 1 GB block at PA 0x4000_0000
        let block_pa: u64 = 0x4000_0000;
        mem.store_u64(l1_table, block_pa | (1 << 10) | 0x1); // valid block

        let va = 0x1234_5678u64;
        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, block_pa | (va & 0x3FFF_FFFF));
    }

    // -----------------------------------------------------------------------
    // Test: Fault syndrome encoding carries the correct level.
    // -----------------------------------------------------------------------

    #[test]
    fn mmu_fault_encodes_level() {
        let fault = stage1_fault(0x1000, 2, FaultKind::Translation);
        let iss = fault.iss_data(false);
        // Translation fault level 2: 0b000110 = 0x06
        assert_eq!(iss & 0x3F, 0b000110);
    }

    // -----------------------------------------------------------------------
    // Test: Data-abort WnR bit set for write faults.
    // -----------------------------------------------------------------------

    #[test]
    fn data_abort_wnr_bit() {
        let fault = stage1_fault(0x2000, 3, FaultKind::Permission);

        // Read fault: WnR = 0.
        let iss_read = fault.iss_data(false);
        assert_eq!(iss_read & (1 << 6), 0);

        // Write fault: WnR = 1.
        let iss_write = fault.iss_data(true);
        assert_ne!(iss_write & (1 << 6), 0);
    }

    // -----------------------------------------------------------------------
    // Test: Instruction-abort syndrome encoding.
    // -----------------------------------------------------------------------

    #[test]
    fn insn_abort_syndrome() {
        let fault = stage1_fault(0x3000, 1, FaultKind::Permission);
        let iss = fault.iss_insn();
        // Permission fault level 1: 0b001101 = 0x0D
        assert_eq!(iss & 0x3F, 0b001101);
    }

    // -----------------------------------------------------------------------
    // Test: Address size fault encoding.
    // -----------------------------------------------------------------------

    #[test]
    fn address_size_fault_encoding() {
        let fault = stage1_fault(0, 0, FaultKind::AddressSize);
        let iss = fault.iss_data(false);
        // Address size fault level 0: 0b000000
        assert_eq!(iss & 0x3F, 0b000000);
    }

    // -----------------------------------------------------------------------
    // Test: Access flag fault encoding.
    // -----------------------------------------------------------------------

    #[test]
    fn access_flag_fault_encoding() {
        let fault = stage1_fault(0, 2, FaultKind::AccessFlag);
        let iss = fault.iss_data(false);
        // Access flag fault level 2: 0b001010
        assert_eq!(iss & 0x3F, 0b001010);
    }

    // -----------------------------------------------------------------------
    // Test: Non-zero page offset preserved through 4KB translation.
    // -----------------------------------------------------------------------

    #[test]
    fn page_offset_preserved() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25; // T0SZ=25 => 39-bit VA
        let mut mem = TestMem::new();

        let l1_base: u64 = 0x1_0000;
        a.ttbr0_el1 = l1_base;

        let l2_table: u64 = 0x2_0000;
        mem.store_u64(l1_base, l2_table | 0x3);
        let l3_table: u64 = 0x3_0000;
        mem.store_u64(l2_table, l3_table | 0x3);
        let page_pa: u64 = 0x7_0000;
        mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

        // Translate with various offsets within the page.
        for offset in [0x000u64, 0x100, 0x7FF, 0xFFF] {
            let va = offset;
            let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
            assert_eq!(
                result.pa,
                page_pa | offset,
                "offset {offset:#x} not preserved"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Test: EL1 execute access allowed when PXN clear.
    // -----------------------------------------------------------------------

    #[test]
    fn execute_access_allowed() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        let page_pa: u64 = 0x5_0000;
        map_lower_l3_page(&mut a, &mut mem, 0, page_pa, (0b10 << 6) | (1 << 10));

        let result = translate(&a, 0, MmuAccess::Execute, &mut mem, None);
        assert!(result.is_ok());
    }

    #[test]
    fn access_flag_fault_when_af_clear_and_ha_disabled() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 0);

        let fault = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::AccessFlag);
        assert_eq!(fault.level, 3);
    }

    #[test]
    fn access_flag_clear_allowed_when_ha_enabled() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        a.tcr_el1 |= 1u64 << 39; // HA
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 0);

        let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, 0x5_0000);
    }

    #[test]
    fn el0_read_faults_without_user_access() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 1 << 10);

        let fault = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    #[test]
    fn el0_write_allowed_for_ap01() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (0b01 << 6));

        let result = translate(&a, 0, MmuAccess::Write, &mut mem, None).unwrap();
        assert_eq!(result.pa, 0x5_0000);
    }

    #[test]
    fn el0_write_faults_for_user_ro_page() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (0b11 << 6));

        let fault = translate(&a, 0, MmuAccess::Write, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    #[test]
    fn el0_execute_faults_when_uxn_set() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(
            &mut a,
            &mut mem,
            0,
            0x5_0000,
            (1 << 10) | (0b01 << 6) | (1u64 << 54),
        );

        let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    #[test]
    fn el1_stage2_translation_works_with_stage1_disabled() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            0x1234_5000,
            (1 << 10) | (0b11 << 6),
        );

        let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, 0x1234_5123);
    }

    /// A combined stage-1 + stage-2 translation is cached in the TLB, and the
    /// TLB hit path re-runs `check_permissions()` against the cached
    /// `ap` / `pxn` / `uxn`. When the stage-2 path returned a zeroed stage-1
    /// encoding, that re-check read as "no EL0 access", so the first EL0 access
    /// to a page walked and succeeded while every later one took a bogus
    /// level-3 permission fault — which stalled the L4Re bootstrap forever on
    /// sigma0's second instruction fetch.
    #[test]
    fn el0_stage2_tlb_hit_keeps_effective_permissions() {
        for access in [MmuAccess::Read, MmuAccess::Write, MmuAccess::Execute] {
            let mut a = Aarch64ArchState::new();
            a.current_el = 0;
            // TGE=1 bypasses stage 1 for EL0, so stage 2 is the only
            // restriction — exactly the regime Fiasco runs L4 tasks in.
            a.hcr_el2 = HCR_VM | HCR_TGE;
            a.vttbr_el2 = 0x8_0000;
            a.vtcr_el2 = 0;
            let mut mem = TestMem::new();
            map_stage2_l3_page(
                &mut mem,
                a.vttbr_el2,
                0x9_0000,
                0x4000,
                0x1234_5000,
                // AF | S2AP=RW | XN[1:0]=0b00 (executable at EL0 and EL1)
                (1 << 10) | (0b11 << 6),
            );

            let mut tlb = Tlb::new();
            let first = translate(&a, 0x4123, access, &mut mem, Some(&mut tlb))
                .unwrap_or_else(|e| panic!("{access:?}: first access faulted: {e:?}"));
            assert_eq!(first.pa, 0x1234_5123);

            let second = translate(&a, 0x4123, access, &mut mem, Some(&mut tlb))
                .unwrap_or_else(|e| panic!("{access:?}: TLB-hit access faulted: {e:?}"));
            assert_eq!(second.pa, 0x1234_5123);
        }
    }

    /// #58: the combined stage 1 + stage 2 TLB hit path re-checked the cached
    /// permissions with `check_permissions(..)?`, which always reports a
    /// stage-1 fault (no target EL, no IPA) even when stage 2 denied the access.
    /// The hypervisor then never saw the fault. A denied hit must fall through
    /// to the full walk so the miss path's stage/level/IPA reporting applies.
    #[test]
    fn stage2_write_to_read_only_page_on_tlb_hit_faults_to_el2() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            0x1234_5000,
            // AF | S2AP=read-only
            (1 << 10) | (0b01 << 6),
        );

        let expected = translate(&a, 0x4123, MmuAccess::Write, &mut mem, None).unwrap_err();
        assert_eq!(expected.target_el, Some(2));

        let mut tlb = Tlb::new();
        translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
        let fault = translate(&a, 0x4123, MmuAccess::Write, &mut mem, Some(&mut tlb))
            .expect_err("write to a stage-2 read-only page must fault");

        assert_eq!(fault.kind, FaultKind::Permission);
        assert_eq!(fault.level, 3);
        assert_eq!(fault.target_el, Some(2));
        assert_eq!(fault.ipa, expected.ipa);
        assert!(fault.ipa.is_some());
        assert_eq!(fault.far, expected.far);
        assert_eq!(fault.level, expected.level);
        assert_eq!(fault.kind, expected.kind);
    }

    /// Neighbouring case for #58: a stage-1 denial on a TLB hit is still a
    /// stage-1 fault, taken at EL1 (`target_el == None`), not routed to EL2.
    #[test]
    fn stage1_write_to_read_only_page_on_tlb_hit_stays_a_stage1_fault() {
        let mut a = make_state_mmu_on();
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        let ipa_page: u64 = 0x6000_0000;
        // AF | AP[2]=1 (read-only at EL1)
        map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, (1 << 10) | (1 << 7));
        map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            ipa_page,
            0x7000_0000,
            (1 << 10) | (0b11 << 6),
        );

        let mut tlb = Tlb::new();
        translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
        let fault = translate(&a, 0x4123, MmuAccess::Write, &mut mem, Some(&mut tlb))
            .expect_err("write to a stage-1 read-only page must fault");

        assert_eq!(fault.kind, FaultKind::Permission);
        assert_eq!(fault.target_el, None);
        assert_eq!(fault.ipa, None);
    }

    /// Stage-2 `XN[1:0]` is one two-bit field, not two independent per-EL
    /// execute-never bits: `0b10` denies execution at both ELs and `0b11`
    /// denies it only at EL1.
    #[test]
    fn stage2_xn_field_decodes_as_a_pair() {
        let perms = |xn: u64| stage2_permissions((1 << 10) | (0b11 << 6) | (xn << 53));

        for (xn, el0, el1) in [
            (0b00, true, true),
            (0b01, false, true),
            (0b10, false, false),
            (0b11, true, false),
        ] {
            let p = perms(xn);
            assert_eq!(p.el0_executable, el0, "XN={xn:#04b} EL0");
            assert_eq!(p.el1_executable, el1, "XN={xn:#04b} EL1");
        }
    }

    /// The composed encoding must still *deny* what stage 2 denies, both on the
    /// initial walk and on the later TLB hit.
    #[test]
    fn el0_stage2_tlb_hit_still_denies_what_stage2_denies() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 0;
        a.hcr_el2 = HCR_VM | HCR_TGE;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            0x1234_5000,
            // AF | S2AP=read-only | XN[1:0]=0b10 (not executable at either EL)
            (1 << 10) | (0b01 << 6) | (0b10 << 53),
        );

        let mut tlb = Tlb::new();
        // Prime the TLB with a permitted access.
        translate(&a, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();

        for denied in [MmuAccess::Write, MmuAccess::Execute] {
            let fault = translate(&a, 0x4123, denied, &mut mem, Some(&mut tlb))
                .expect_err(&format!("{denied:?} should have been denied"));
            assert_eq!(fault.kind, FaultKind::Permission, "{denied:?}");
        }
    }

    #[test]
    fn el1_stage1_and_stage2_translation_compose() {
        let mut a = make_state_mmu_on();
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        let ipa_page: u64 = 0x6000_0000;
        let pa_page: u64 = 0x7000_0000;
        map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);
        map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            ipa_page,
            pa_page,
            (1 << 10) | (0b11 << 6),
        );

        let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, pa_page | 0x123);
    }

    /// #66: the stage-1 walk read its tables at the IPA in TTBR0_EL1 as if it
    /// were a PA. Under stage 2 every table address is an IPA, so a guest whose
    /// RAM is not identity-mapped lost its first fetch after enabling the MMU.
    #[test]
    fn stage1_tables_are_read_through_stage2() {
        let mut a = make_state_mmu_on();
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);
        // Move the tables: they live at IPA + 0x5000_0000 only.
        for (addr, val) in std::mem::take(&mut mem.data) {
            mem.store_u64(addr + 0x5000_0000, val);
        }
        map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0x5000_0000);
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x6000_0000,
            0x7000_0000,
            (1 << 10) | (0b11 << 6),
        );

        let r = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(r.pa, 0x7000_0123);
    }

    /// #66: a stage-1 table that stage 2 does not map is a stage-2 fault on the
    /// walk: EL2, S1PTW set, HPFAR = the IPA of the descriptor, FAR = the VA.
    #[test]
    fn unmapped_stage1_table_faults_to_el2_with_s1ptw() {
        let mut a = make_state_mmu_on();
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);

        let f = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(f.target_el, Some(2));
        assert_eq!(f.ipa, Some(0x1_0000));
        assert_eq!(f.far, 0x4123);
        assert_eq!(f.iss_data(false), 0x86); // S1PTW | translation fault, level 2
        assert_eq!(f.iss_insn(), 0x86);
    }

    /// Neighbouring case for #66: when stage 2 fails on the output address, not
    /// on a table, S1PTW stays clear and the IPA is the page's.
    #[test]
    fn unmapped_output_page_faults_to_el2_without_s1ptw() {
        let mut a = make_state_mmu_on();
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x6000_0000, 1 << 10);
        map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);

        let f = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(f.target_el, Some(2));
        assert_eq!(f.ipa, Some(0x6000_0123));
        assert_eq!(f.iss_data(false), 0x06);
    }

    #[test]
    fn el0_tge_stage2_translation_uses_va_as_ipa() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        a.hcr_el2 = HCR_VM | HCR_TGE;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();

        // If EL0 under TGE incorrectly used the EL1 stage-1 tables, this VA
        // would resolve through ipa_page instead of using VA as IPA.
        let ipa_page: u64 = 0x6000_0000;
        let pa_page: u64 = 0x7000_0000;
        map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x4000,
            pa_page,
            (1 << 10) | (0b11 << 6),
        );

        let result = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, pa_page | 0x123);
    }

    #[test]
    fn el0_tge_stage2_fault_reports_ipa_from_va() {
        let mut a = make_state_mmu_on();
        a.current_el = 0;
        a.hcr_el2 = HCR_VM | HCR_TGE;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();

        let ipa_page: u64 = 0x6000_0000;
        map_lower_l3_page(&mut a, &mut mem, 0x4000, ipa_page, 1 << 10);

        let fault = translate(&a, 0x4123, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Translation);
        assert_eq!(fault.target_el, Some(2));
        assert_eq!(fault.ipa, Some(0x4123));
        assert_eq!(fault.far, 0x4123);
    }

    #[test]
    fn el1_stage2_fault_targets_el2() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        a.vtcr_el2 = 0;
        let mut mem = TestMem::new();

        let fault = translate(&a, 0x4000, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Translation);
        assert_eq!(fault.target_el, Some(2));
        assert_eq!(fault.ipa, Some(0x4000));
        assert_eq!(fault.far, 0x4000);
    }

    #[test]
    fn el1_stage2_translation_works_for_l4re_vm_basic_style_vtcr() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x7fec_4000;
        a.vtcr_el2 = 0x8005_3590;
        let mut mem = TestMem::new();

        let ipa = 0x0040_498c_u64;
        let pa = 0x4129_7000_u64 + 0x498c;

        let l1_base = a.vttbr_el2;
        let l2_base = 0x7fec_7000_u64;
        let l3_base = 0x7fec_8000_u64;

        let l1_index = ((ipa >> 30) & 0x1FF) * 8;
        let l2_index = ((ipa >> 21) & 0x1FF) * 8;
        let l3_index = ((ipa >> 12) & 0x1FF) * 8;

        mem.store_u64(l1_base + l1_index, l2_base | 0x3);
        mem.store_u64(l2_base + l2_index, l3_base | 0x3);
        mem.store_u64(
            l3_base + l3_index,
            (pa & !0xFFF) | (1 << 10) | (0b11 << 6) | 0x3,
        );

        let translated = translate(&a, ipa, MmuAccess::Execute, &mut mem, None).unwrap();
        assert_eq!(translated.pa, pa);
    }

    #[test]
    fn el1_stage2_translation_still_works_for_l0_root_style_sl0_2() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x7fec_4000;
        a.vtcr_el2 = 0x8005_3590;
        let mut mem = TestMem::new();

        let ipa = 0x0040_498c_u64;
        let pa = 0x4129_7000_u64 + 0x498c;

        let l0_base = a.vttbr_el2;
        let l1_base = 0x7fec_7000_u64;
        let l2_base = 0x7fed_4000_u64;
        let l3_base = 0x7fed_8000_u64;

        let l0_index = ((ipa >> 39) & 0x1FF) * 8;
        let l1_index = ((ipa >> 30) & 0x1FF) * 8;
        let l2_index = ((ipa >> 21) & 0x1FF) * 8;
        let l3_index = ((ipa >> 12) & 0x1FF) * 8;

        mem.store_u64(l0_base + l0_index, l1_base | 0x3);
        mem.store_u64(l1_base + l1_index, l2_base | 0x3);
        mem.store_u64(l2_base + l2_index, l3_base | 0x3);
        mem.store_u64(
            l3_base + l3_index,
            (pa & !0xFFF) | (1 << 10) | (0b11 << 6) | 0x3,
        );

        let translated = translate(&a, ipa, MmuAccess::Execute, &mut mem, None).unwrap();
        assert_eq!(translated.pa, pa);
    }

    #[test]
    fn el1_execute_faults_when_pxn_set() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, (1 << 10) | (1u64 << 53));

        let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    #[test]
    fn tlb_fast_path_rechecks_permissions_for_el0() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        let mut tlb = Tlb::new();
        map_lower_l3_page(&mut a, &mut mem, 0, 0x5_0000, 1 << 10);

        let warm = translate(&a, 0, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
        assert_eq!(warm.pa, 0x5_0000);

        a.current_el = 0;
        let fault = translate(&a, 0, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    #[test]
    fn epd1_blocks_upper_half_walk() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25 | (25 << 16) | (1 << 23);
        a.ttbr1_el1 = 0xA_0000;
        let mut mem = TestMem::new();

        let va = 0xFFFF_FF80_0000_0000u64;
        let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Translation);
        assert_eq!(fault.level, 0);
    }

    #[test]
    fn gap_address_faults_before_walk() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25 | (25 << 16);
        let mut mem = TestMem::new();

        let va = 0x0001_0000_0000_0000u64;
        let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::AddressSize);
        assert_eq!(fault.level, 0);
    }

    #[test]
    fn el2_non_vhe_uses_ttbr0_el2_single_space() {
        let mut a = make_state_mmu_on();
        a.current_el = 2;
        a.sctlr_el2 = 1;
        a.sctlr_el1 = 0;
        a.tcr_el2 = 25;
        a.ttbr0_el2 = 0x8_0000;
        let mut mem = TestMem::new();

        let l2_table = 0x8_1000;
        let l3_table = 0x8_2000;
        let page_pa = 0x9_0000;
        mem.store_u64(a.ttbr0_el2, l2_table | 0x3);
        mem.store_u64(l2_table, l3_table | 0x3);
        mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

        let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, page_pa);
    }

    #[test]
    fn el2_non_vhe_upper_half_faults() {
        let mut a = make_state_mmu_on();
        a.current_el = 2;
        a.sctlr_el2 = 1;
        a.sctlr_el1 = 0;
        a.tcr_el2 = 25;
        let mut mem = TestMem::new();

        let va = 0xFFFF_FF80_0000_0000u64;
        let fault = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::AddressSize);
        assert_eq!(fault.level, 0);
    }

    #[test]
    fn el2_vhe_uses_ttbr1_el2_for_upper_half() {
        let mut a = make_state_mmu_on();
        a.current_el = 2;
        a.sctlr_el2 = 1;
        a.sctlr_el1 = 0;
        a.hcr_el2 = HCR_E2H;
        a.tcr_el2 = 25 | (25 << 16);
        a.ttbr1_el2 = 0xA_0000;
        let mut mem = TestMem::new();

        let va = 0xFFFF_FF80_0000_0000u64;
        let l2_table = 0xA_1000;
        let l3_table = 0xA_2000;
        let page_pa = 0xB_0000;
        mem.store_u64(a.ttbr1_el2, l2_table | 0x3);
        mem.store_u64(l2_table, l3_table | 0x3);
        mem.store_u64(l3_table, page_pa | (1 << 10) | 0x3);

        let result = translate(&a, va, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, page_pa | (va & 0xFFF));
    }

    #[test]
    fn el3_uses_tcr_el3_and_ttbr0_el3() {
        let mut a = make_state_mmu_on();
        a.current_el = 3;
        a.sctlr_el3 = 1;
        a.sctlr_el1 = 0;
        a.tcr_el3 = 25;
        a.ttbr0_el3 = 0xC_0000;
        let mut mem = TestMem::new();

        let l2_table = 0xC_1000;
        let l3_table = 0xC_2000;
        let page_pa = 0xD_0000;
        mem.store_u64(a.ttbr0_el3, l2_table | 0x3);
        mem.store_u64(l2_table, l3_table | 0x3);
        mem.store_u64(l3_table, page_pa | (1 << 10) | (1u64 << 53) | 0x3);

        let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.pa, page_pa);

        let fault = translate(&a, 0, MmuAccess::Execute, &mut mem, None).unwrap_err();
        assert_eq!(fault.kind, FaultKind::Permission);
    }

    // -----------------------------------------------------------------------
    // Test: Attribute index extracted correctly.
    // -----------------------------------------------------------------------

    #[test]
    fn attr_index_extracted() {
        let mut a = make_state_mmu_on();
        a.tcr_el1 = 25;
        let mut mem = TestMem::new();

        let l1_base: u64 = 0x1_0000;
        a.ttbr0_el1 = l1_base;

        let l2_table: u64 = 0x2_0000;
        mem.store_u64(l1_base, l2_table | 0x3);
        let l3_table: u64 = 0x3_0000;
        mem.store_u64(l2_table, l3_table | 0x3);

        // Page with AttrIndx = 5 (bits[4:2] = 0b101).
        let page_pa: u64 = 0x5_0000;
        let attr_idx_val: u64 = 5 << 2; // AttrIndx[2:0] in bits[4:2]
        mem.store_u64(l3_table, page_pa | (1 << 10) | attr_idx_val | 0x3);

        let result = translate(&a, 0, MmuAccess::Read, &mut mem, None).unwrap();
        assert_eq!(result.attr_idx, 5);
    }

    // -----------------------------------------------------------------------
    // Issue #116: the TLB hit path.
    // -----------------------------------------------------------------------

    /// Issue #116: every translation, a TLB hit included, went through
    /// `translate_inner`, which takes the fifteen `MmuConfig` fields one by one
    /// and re-derives the stage-2 condition, the active regime, the TTBR and the
    /// ASID tag before it looks at the TLB. A hit cost ~18 ns where the lookup
    /// itself is ~2 ns, and an idle L4Re guest translates its fetch address on
    /// every dispatch. A hit must be answered without the full path.
    #[test]
    fn a_tlb_hit_is_answered_without_the_full_translation_path() {
        // Stage 1 at EL1.
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1234_5000, 1 << 10);
        let cfg = MmuConfig::from_arch(&a);
        let mut tlb = Tlb::new();
        translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
        FULL_TRANSLATIONS.with(|n| n.set(0));
        for off in (0..0x1000u64).step_by(0x40) {
            let pa = translate_cfg(
                &cfg,
                0x4000 | off,
                MmuAccess::Read,
                &mut mem,
                Some(&mut tlb),
            );
            assert_eq!(pa.unwrap(), 0x1234_5000 | off);
        }
        let full = FULL_TRANSLATIONS.with(|n| n.get());
        assert_eq!(full, 0, "{full} of 64 stage-1 TLB hits took the full path");

        // Stage 2 under a guest at EL1 (stage 1 + stage 2 combined entry).
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x5000, 1 << 10);
        a.hcr_el2 = HCR_VM;
        a.vttbr_el2 = 0x8_0000;
        map_stage1_tables_at_stage2(&mut mem, a.vttbr_el2, 0x9_0000, 0);
        map_stage2_l3_page(
            &mut mem,
            a.vttbr_el2,
            0x9_0000,
            0x5000,
            0x7_7000,
            (1 << 10) | (0b11 << 6),
        );
        let cfg = MmuConfig::from_arch(&a);
        let mut tlb = Tlb::new();
        translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb)).unwrap();
        FULL_TRANSLATIONS.with(|n| n.set(0));
        for _ in 0..64 {
            let pa = translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb));
            assert_eq!(pa.unwrap(), 0x7_7123);
        }
        let full = FULL_TRANSLATIONS.with(|n| n.get());
        assert_eq!(full, 0, "{full} of 64 stage-2 TLB hits took the full path");
    }

    /// A translation through a TLB that already holds the page must give what
    /// the full path gives without a TLB: the same PA, or the same fault with
    /// the same level, kind, target EL and IPA. Covers every regime the hit
    /// path distinguishes, so a faster hit cannot answer for the wrong one.
    #[test]
    fn a_tlb_hit_gives_what_the_full_translation_gives_in_every_regime() {
        const AF: u64 = 1 << 10;
        const AP_EL0_RW: u64 = 0b01 << 6;
        const AP_RO: u64 = 0b10 << 6;
        let upper = 0xFFFF_FF80_0000_4123u64;
        let stage1 = |leaf: u64, edit: &dyn Fn(&mut Aarch64ArchState)| {
            let mut a = make_state_mmu_on();
            let mut mem = TestMem::new();
            map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1234_5000, leaf);
            edit(&mut a);
            (a, mem)
        };
        let mut cases: Vec<(&str, Aarch64ArchState, TestMem, u64)> = Vec::new();
        let (a, m) = stage1(AF, &|_| {});
        cases.push(("EL1 lower", a, m, 0x4123));
        let (a, m) = stage1(AF, &|a| a.ttbr0_el1 |= 0x2A << 48);
        cases.push(("EL1 lower, ASID 42", a, m, 0x4123));
        let (a, m) = stage1(AF, &|a| {
            a.ttbr1_el1 = a.ttbr0_el1 | (0x7 << 48);
            a.tcr_el1 |= 1 << 22; // A1: the ASID comes from TTBR1
        });
        cases.push(("EL1 upper via TTBR1, A1", a, m, upper));
        let (a, m) = stage1(AF | AP_EL0_RW, &|a| a.current_el = 0);
        cases.push(("EL0, page EL0-accessible", a, m, 0x4123));
        let (a, m) = stage1(AF, &|a| a.current_el = 0);
        cases.push(("EL0, page EL1-only", a, m, 0x4123));
        let (a, m) = stage1(AF | AP_RO, &|_| {});
        cases.push(("EL1, read-only page", a, m, 0x4123));
        let (a, m) = stage1(AF, &|a| a.tcr_el1 |= 1 << 7);
        cases.push(("EL1, EPD0 set", a, m, 0x4123));
        let (a, m) = stage1(AF, &|_| {});
        cases.push(("EL1, VA outside both ranges", a, m, 0x0000_8000_0000_4123));
        let (a, m) = stage1(AF, &|a| {
            a.current_el = 2;
            a.sctlr_el2 = 1;
            a.tcr_el2 = 25;
            a.ttbr0_el2 = a.ttbr0_el1;
            a.sctlr_el1 = 0;
        });
        cases.push(("EL2, no E2H", a, m, 0x4123));
        let (a, m) = stage1(AF, &|a| {
            a.current_el = 2;
            a.sctlr_el2 = 1;
            a.hcr_el2 = HCR_E2H;
            a.tcr_el2 = 25 | (25 << 16);
            a.ttbr0_el2 = a.ttbr0_el1;
            a.ttbr1_el2 = a.ttbr0_el1;
        });
        cases.push(("EL2, E2H upper", a, m, upper));
        {
            let mut a = Aarch64ArchState::new();
            a.current_el = 0;
            a.hcr_el2 = HCR_VM | HCR_TGE;
            a.vttbr_el2 = 0x8_0000;
            let mut m = TestMem::new();
            map_stage2_l3_page(
                &mut m,
                a.vttbr_el2,
                0x9_0000,
                0x4000,
                0x1234_5000,
                AF | (0b11 << 6),
            );
            cases.push(("EL0, TGE: stage 2 only", a, m, 0x4123));
        }
        {
            let (mut a, mut m) = stage1(AF, &|_| {});
            a.hcr_el2 = HCR_VM;
            a.vttbr_el2 = 0x8_0000;
            map_stage1_tables_at_stage2(&mut m, a.vttbr_el2, 0x9_0000, 0);
            map_stage2_l3_page(
                &mut m,
                a.vttbr_el2,
                0x9_0000,
                0x1234_5000,
                0x7_7000,
                AF | (0b11 << 6),
            );
            cases.push(("EL1 guest, stage 1 + stage 2", a, m, 0x4123));
        }
        {
            let (mut a, mut m) = stage1(AF, &|_| {});
            a.hcr_el2 = HCR_VM;
            a.vttbr_el2 = 0x8_0000;
            map_stage1_tables_at_stage2(&mut m, a.vttbr_el2, 0x9_0000, 0);
            // Stage 2 maps the data page read-only.
            map_stage2_l3_page(
                &mut m,
                a.vttbr_el2,
                0x9_0000,
                0x1234_5000,
                0x7_7000,
                AF | (0b01 << 6),
            );
            cases.push(("EL1 guest, stage 2 read-only", a, m, 0x4123));
        }

        for (name, a, mut mem, va) in cases {
            let cfg = MmuConfig::from_arch(&a);
            for access in [MmuAccess::Read, MmuAccess::Write, MmuAccess::Execute] {
                let want = format!("{:?}", translate_cfg(&cfg, va, access, &mut mem, None));
                let mut tlb = Tlb::new();
                // Fill the TLB with a read where the page allows one, then ask.
                let _ = translate_cfg(&cfg, va, MmuAccess::Read, &mut mem, Some(&mut tlb));
                for round in 0..2 {
                    let got = format!(
                        "{:?}",
                        translate_cfg(&cfg, va, access, &mut mem, Some(&mut tlb))
                    );
                    assert_eq!(got, want, "{name}, {access:?}, round {round}");
                }
            }
        }
    }

    /// An entry filled under one address space must not answer for another
    /// that maps the same VA elsewhere: another ASID at EL1, or EL2's own
    /// tables. The tag the hit path computes has to be the one the full path
    /// filled the entry with.
    #[test]
    fn a_tlb_hit_never_answers_for_another_address_space() {
        let mut a = make_state_mmu_on();
        let mut mem = TestMem::new();
        map_lower_l3_page(&mut a, &mut mem, 0x4000, 0x1111_1000, 1 << 10);
        // A second tree at 0x5_0000.. mapping the same VA to another frame.
        mem.store_u64(0x5_0000, 0x6_0000 | 0x3);
        mem.store_u64(0x6_0000, 0x7_0000 | 0x3);
        mem.store_u64(0x7_0000 + 4 * 8, 0x2222_2000 | (1 << 10) | 0x3);
        let mut tlb = Tlb::new();
        let base = MmuConfig::from_arch(&a);
        let asid1 = MmuConfig {
            ttbr0_el1: base.ttbr0_el1 | (1 << 48),
            ..base
        };
        let asid2 = MmuConfig {
            ttbr0_el1: 0x5_0000 | (2 << 48),
            ..base
        };
        let el2 = MmuConfig {
            current_el: 2,
            sctlr_el2: 1,
            tcr_el2: 25,
            ttbr0_el2: 0x5_0000,
            ..base
        };
        for _ in 0..2 {
            for (cfg, want) in [
                (asid1, 0x1111_1123),
                (asid2, 0x2222_2123),
                (el2, 0x2222_2123),
            ] {
                let pa = translate_cfg(&cfg, 0x4123, MmuAccess::Read, &mut mem, Some(&mut tlb));
                assert_eq!(
                    pa.unwrap(),
                    want,
                    "EL{} TTBR0 {:#x}",
                    cfg.current_el,
                    cfg.ttbr0_el1
                );
            }
        }
    }
}
