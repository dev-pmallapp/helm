//! AArch64 MMU page table walker (4KB granule, EL0/1/2/3 stage-1).
//!
//! Implements a 4-level page table walk for VA->PA translation.
//! Table walks use physical addresses (bypass the MMU) via `mem.read()`.
//!
//! # TLB
//! `Tlb` is a direct-mapped 256-entry software TLB indexed by VA bits [19:12].
//! Each entry stores the VA page base, PA page base, and a TTBR tag to detect
//! stale entries after context switches (TTBR write → `tlb.flush()`).

use helm_core::MemInterface;

use super::arch_state::Aarch64ArchState;

mod regime;
mod stage2;
mod tlb;
mod walk;

pub(crate) use regime::regime_el;
use regime::{active_regime, canonical_va, select_ttbr, select_ttbr_single, Stage1Permissions};
use stage2::{walk_stage2_and_check, Stage2Regime};
use tlb::{select_stage1_el1_ttbr, tlb_tag};
use walk::{check_permissions, permits, walk};

pub use tlb::{vttbr_vmid, Tlb, TlbStats};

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

    /// The access an unprivileged load or store (LDTR/STTR family) makes
    /// from this configuration's exception level.
    ///
    /// At EL1, and at EL2 when HCR_EL2.{E2H,TGE} = {1,1}, the access is
    /// checked with EL0 permissions; anywhere else it is an ordinary access.
    /// PSTATE.UAO would turn the EL0 check off, but it is not implemented
    /// here (ID_AA64MMFR2_EL1.UAO reads 0), so it is always 0. PAN restricts
    /// only privileged accesses, so it never applies. Issue #38.
    #[inline]
    pub fn unprivileged_access(&self, write: bool) -> MmuAccess {
        let el0_permissions = self.current_el == 1
            || (self.current_el == 2
                && self.hcr_el2 & (regime::HCR_E2H | HCR_TGE) == regime::HCR_E2H | HCR_TGE);
        match (el0_permissions, write) {
            (true, false) => MmuAccess::ReadUnpriv,
            (true, true) => MmuAccess::WriteUnpriv,
            (false, false) => MmuAccess::Read,
            (false, true) => MmuAccess::Write,
        }
    }

    #[inline]
    pub fn mmu_enabled(&self) -> bool {
        match regime_el(self.current_el, self.hcr_el2) {
            0 | 1 => (self.sctlr_el1 & 1 != 0) || (self.hcr_el2 & HCR_VM != 0),
            2 => self.sctlr_el2 & 1 != 0,
            3 => self.sctlr_el3 & 1 != 0,
            _ => false,
        }
    }
}

/// Access type for MMU permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmuAccess {
    Read,
    Write,
    Execute,
    /// A data read checked with EL0 permissions from a higher exception level:
    /// an LDTR-family load at EL1. Made by [`MmuConfig::unprivileged_access`].
    ReadUnpriv,
    /// A data write checked with EL0 permissions from a higher exception
    /// level: an STTR-family store at EL1.
    WriteUnpriv,
}

impl MmuAccess {
    /// Whether the access writes memory (ESR WnR, stage-2 write permission).
    #[inline]
    pub fn is_write(self) -> bool {
        matches!(self, MmuAccess::Write | MmuAccess::WriteUnpriv)
    }

    /// Whether the access is an instruction fetch (`TBID` applies to these).
    #[inline]
    pub fn is_instr(self) -> bool {
        matches!(self, MmuAccess::Execute)
    }
}

/// Report a fault against the VA the guest issued, tag included. FAR[63:56]
/// is UNKNOWN after a tagged access, so the original value is permitted.
#[cold]
fn with_original_va(mut f: MmuFault, va: u64) -> MmuFault {
    f.va = va;
    f.far = va;
    f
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
    tagged_va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    tlb: Option<&mut Tlb>,
) -> Result<TranslateResult, MmuFault> {
    let va = canonical_va(
        tagged_va,
        a.current_el,
        a.hcr_el2,
        a.tcr_el1,
        a.tcr_el2,
        a.tcr_el3,
        access.is_instr(),
    );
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
    .map_err(|f| with_original_va(f, tagged_va))
}

/// Like `translate()` but takes a `MmuConfig` snapshot instead of a full
/// `Aarch64ArchState`.  Returns just the PA (sufficient for FS-mode dispatch).
/// Avoids allocating a dummy `Aarch64ArchState` in `TranslatingMem`.
/// Like `translate()` but takes a `MmuConfig` snapshot instead of a full
/// `Aarch64ArchState`.  Returns `(PA, MmuFault)` so callers can propagate
/// the exact fault level and kind into ESR ISS fields.
pub fn translate_cfg(
    cfg: &MmuConfig,
    tagged_va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
    tlb: Option<&mut Tlb>,
) -> Result<u64, MmuFault> {
    // Canonicalise before the TLB lookup so a tagged VA and its untagged twin
    // share entries (issue #332). The fault keeps the VA as the guest issued it.
    let va = canonical_va(
        tagged_va,
        cfg.current_el,
        cfg.hcr_el2,
        cfg.tcr_el1,
        cfg.tcr_el2,
        cfg.tcr_el3,
        access.is_instr(),
    );
    translate_cfg_canonical(cfg, va, access, mem, tlb).map_err(|f| with_original_va(f, tagged_va))
}

/// [`translate_cfg`] on a VA that already has TBI applied.
#[inline]
fn translate_cfg_canonical(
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
    // EL0 under E2H+TGE is in the EL2&0 regime: no stage 2, EL2 tagging.
    let rel = regime_el(el, cfg.hcr_el2);
    let (tag, vmid) = if (cfg.hcr_el2 & HCR_VM) != 0
        && (rel == 0 || (rel == 1 && (cfg.hcr_el2 & HCR_TGE) == 0))
    {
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
            tlb_tag(ttbr, rel, cfg.tcr_el1, cfg.ttbr0_el1, cfg.ttbr1_el1),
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
    // The exception is E2H=TGE=1: EL0 is then in the EL2&0 regime, which has
    // no stage 2 (issue #177), so `rel` is 2 and this does not apply.
    let rel = regime_el(current_el, hcr_el2);
    if (hcr_el2 & HCR_VM) != 0 && (rel == 0 || (rel == 1 && (hcr_el2 & HCR_TGE) == 0)) {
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

    let tag = tlb_tag(ttbr, rel, tcr_el1, ttbr0_el1, ttbr1_el1);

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
    tagged_va: u64,
    access: MmuAccess,
    mem: &mut impl MemInterface,
) -> Result<u64, MmuFault> {
    if cfg.sctlr_el1 & 1 == 0 {
        return Ok(tagged_va);
    }
    // The AT instruction is an EL1&0 data-side lookup: apply TBI0/TBI1.
    let va = canonical_va(tagged_va, 1, 0, cfg.tcr_el1, 0, 0, false);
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
    .map_err(|f| with_original_va(f, tagged_va))
}

#[cfg(test)]
mod tests;
