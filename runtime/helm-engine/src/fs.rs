//! Full-system (FS) mode step loop for AArch64.
//!
//! Provides `step_aarch64_fs()` — a single instruction step that:
//! 1. Checks for pending IRQ (via GIC) and delivers exception if unmasked
//! 2. Translates PC via MMU → fetch → decode → execute
//! 3. Translates data accesses via MMU
//! 4. Checks generic timer against tick counter

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::exception::{self, *};
use helm_arch::aarch64::insn::Opcode;
use helm_arch::aarch64::mmu::MmuFault;
use helm_arch::aarch64::mmu::{self, MmuAccess, MmuConfig, Tlb, TlbStats};
use helm_arch::aarch64::vgic::{self, IcvAccess};
use helm_arch::aarch64_execute;
use helm_core::{AccessType, HartException, MemFault, MemInterface};
use helm_devices::MessageInterruptEmitter;
use helm_diag::sim_warn;
use helm_plugin::HelmPluginRegistry;
use helm_probe::{probe, BranchEvent, CpuFaultEvent, CpuProbes, CpuStepEvent, MemAccessEvent};
use helm_timing::TimingModel;

use crate::aarch64_decode_cache::{Aarch64DecodeCache, DecodedAarch64Insn};
use crate::address_space::{
    drain_all_pci_bus_remaps, process_all_virtio_pci_pending, HelmAddressSpace,
};
use helm_hw_intc::GicV3SharedState;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// FS-mode CPU state (per-core).
pub struct FsState {
    /// Whether an external IRQ is pending (set by GIC irq_line AtomicBool).
    pub irq_pending: bool,
    /// CPU executed WFI and is waiting for an interrupt before resuming.
    /// Cleared when `irq_pending` becomes true or a timer fires.
    pub wfi_idle: bool,
    /// Monotonic tick counter (incremented each instruction).
    pub tick: u64,
    /// Virtual-time scale factor: tick advances by this many per instruction.
    /// Default 1 gives cycle-accurate timing (62.5 MHz at 1 tick/insn).
    /// Higher values make delay loops and timer waits complete faster.
    pub tick_scale: u64,
    /// Software TLB — direct-mapped 256-entry VA→PA cache.
    pub tlb: Tlb,
    /// Small direct-mapped decode cache keyed by physical address + raw word.
    pub(crate) decode_cache: Aarch64DecodeCache,
    /// The JIT's inline TLB for this vCPU: which RAM pages compiled loads and
    /// stores may reach directly. A cache, not architectural state, so it is
    /// not checkpointed; it is rebuilt from `tlb` and the page tables as the
    /// guest runs.
    #[cfg(feature = "jit")]
    pub(crate) jit_tlb: helm_jit::helpers::JitFsTlb,
    /// What `jit_tlb` was filled under; see [`JitTlbKey`].
    #[cfg(feature = "jit")]
    pub(crate) jit_tlb_key: Option<JitTlbKey>,
    /// Cached set of currently reachable page-table pages for conservative
    /// TLB invalidation on guest page-table writes.
    page_table_tracker: PageTableTracker,
    pub(crate) timing_mem_model: crate::TimingMemModel,
    /// Count of low-VA EL1 instruction-abort events that look like user
    /// stage-2 mapping faults and are tracked for observability.
    pub user_stage2_insn_abort_events: u64,
    /// Count of tracked faults that repeated at the exact same (pc, va, ipa)
    /// and were therefore promoted to warning-level diagnostics.
    pub user_stage2_insn_abort_repeats: u64,
}

impl FsState {
    /// Create a new FS state.
    pub fn new() -> Self {
        Self {
            irq_pending: false,
            wfi_idle: false,
            tick: 0,
            tick_scale: 1,
            tlb: Tlb::new(),
            decode_cache: Aarch64DecodeCache::new(),
            #[cfg(feature = "jit")]
            jit_tlb: helm_jit::helpers::JitFsTlb::new(),
            #[cfg(feature = "jit")]
            jit_tlb_key: None,
            page_table_tracker: PageTableTracker::default(),
            timing_mem_model: crate::TimingMemModel::new(crate::TimingMemModelConfig::default()),
            user_stage2_insn_abort_events: 0,
            user_stage2_insn_abort_repeats: 0,
        }
    }
}

// Low-address faults are almost always a real bug in the simulator rather than
// a recoverable guest condition. Log only a few to keep boot output usable.
static LOW_ADDR_ABORT_LOG_BUDGET: AtomicU32 = AtomicU32::new(32);
static USER_INSN_ABORT_LOG_BUDGET: AtomicU32 = AtomicU32::new(8);
static USER_INSN_ABORT_REPEAT_TRACKER: OnceLock<Mutex<HashMap<(u64, u64, u64), u8>>> =
    OnceLock::new();

#[derive(Clone, Copy)]
struct Stage2TraceStep {
    level: u8,
    desc_addr: u64,
    desc: u64,
}

fn maybe_log_low_addr_abort(kind: &str, pc: u64, raw: u32, addr: u64, a64: &Aarch64ArchState) {
    if addr >= 0x1000 {
        return;
    }
    let remaining =
        LOW_ADDR_ABORT_LOG_BUDGET
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    if remaining.is_err() {
        return;
    }
    let (elr, spsr, far) = match a64.current_el {
        2 => (a64.elr_el2, a64.spsr_el2, a64.far_el2),
        3 => (a64.elr_el3, a64.spsr_el3, a64.far_el3),
        _ => (a64.elr_el1, a64.spsr_el1, a64.far_el1),
    };
    sim_warn!(
        component = "aarch64-low-addr-abort",
        pc = pc,
        "{kind} addr={addr:#x} raw={raw:#010x} \
         el={el} spsel={spsel} sp={sp:#x} \
         sp_el0={sp_el0:#x} sp_el1={sp_el1:#x} sp_el2={sp_el2:#x} sp_el3={sp_el3:#x} \
         lr={lr:#x} elr={elr:#x} spsr={spsr:#010x} far={far:#x} \
         hcr_el2={hcr:#x} scr_el3={scr:#x} vbar_el2={vbar2:#x} vbar_el1={vbar1:#x} \
         x0={x0:#x} x1={x1:#x} x2={x2:#x} x19={x19:#x} x20={x20:#x} \
         x21={x21:#x} x24={x24:#x} x26={x26:#x} x29={x29:#x}",
        kind = kind,
        addr = addr,
        raw = raw,
        el = a64.current_el,
        spsel = u8::from(a64.spsel),
        sp = a64.current_sp(),
        sp_el0 = a64.sp,
        sp_el1 = a64.sp_el1,
        sp_el2 = a64.sp_el2,
        sp_el3 = a64.sp_el3,
        lr = a64.x[30],
        elr = elr,
        spsr = spsr,
        far = far,
        hcr = a64.hcr_el2,
        scr = a64.scr_el3,
        vbar2 = a64.vbar_el2,
        vbar1 = a64.vbar_el1,
        x0 = a64.x[0],
        x1 = a64.x[1],
        x2 = a64.x[2],
        x19 = a64.x[19],
        x20 = a64.x[20],
        x21 = a64.x[21],
        x24 = a64.x[24],
        x26 = a64.x[26],
        x29 = a64.x[29],
    );
}

fn stage2_trace_steps(
    sys_mem: &mut HelmAddressSpace,
    ipa: u64,
    vtcr: u64,
    vttbr: u64,
) -> Vec<Stage2TraceStep> {
    let tg0 = match (vtcr >> 14) & 0x3 {
        0 => (12u32, 9u32),
        1 => (16u32, 13u32),
        2 => (14u32, 11u32),
        _ => (12u32, 9u32),
    };
    let page_shift = tg0.0;
    let bits_per_level = tg0.1;
    let sl0 = ((vtcr >> 6) & 0x3) as u32;
    let start_level = match ((vtcr >> 14) & 0x3, sl0) {
        (0, 0) => 2,
        (0, 1) => 1,
        (0, 2) => 0,
        (2, 0) => 3,
        (2, 1) => 2,
        (2, 2) => 1,
        (2, 3) => 0,
        (1, 0) => 3,
        (1, 1) => 2,
        (1, 2) => 1,
        _ => 2,
    } as u8;
    stage2_trace_steps_from_level(sys_mem, ipa, vttbr, page_shift, bits_per_level, start_level)
}

fn stage2_trace_steps_from_level(
    sys_mem: &mut HelmAddressSpace,
    ipa: u64,
    vttbr: u64,
    page_shift: u32,
    bits_per_level: u32,
    start_level: u8,
) -> Vec<Stage2TraceStep> {
    let oa_mask = 0x0000_FFFF_FFFF_F000u64 & !((1u64 << page_shift) - 1);
    let mut table_base = vttbr & oa_mask;
    let mut steps = Vec::new();
    for level in start_level..=3u8 {
        let shift = page_shift + (3 - level) as u32 * bits_per_level;
        let index_mask = (1u64 << bits_per_level) - 1;
        let index = (ipa >> shift) & index_mask;
        let desc_addr = table_base + index * 8;
        let desc = sys_mem.read(desc_addr, 8, AccessType::Load).unwrap_or(0);
        steps.push(Stage2TraceStep {
            level,
            desc_addr,
            desc,
        });
        if level < 3 && desc & 0x3 == 0x3 {
            table_base = desc & oa_mask;
            continue;
        }
        break;
    }
    steps
}

fn maybe_log_user_insn_abort(
    pc: u64,
    fault: &MmuFault,
    a64: &Aarch64ArchState,
    fs: &mut FsState,
    sys_mem: &mut HelmAddressSpace,
) {
    // Focus on user-style low virtual addresses where early task startup bugs
    // show up. Kernel text lives high in the VA space and would be too noisy.
    if a64.current_el != 1 || pc >= 0x1_0000_0000 {
        return;
    }
    fs.user_stage2_insn_abort_events = fs.user_stage2_insn_abort_events.saturating_add(1);
    let key = (pc, fault.va, fault.ipa.unwrap_or(0));
    let should_log = {
        let tracker = USER_INSN_ABORT_REPEAT_TRACKER.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = tracker.lock().unwrap();
        let count = guard.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        // Single-shot EL1->EL2 instruction aborts can be part of expected
        // user mapping population under the hypervisor. Only surface a warning
        // when the exact same fault repeats, which is a stronger signal of a
        // stuck or simulator-induced failure.
        *count == 2
    };
    if !should_log {
        return;
    }
    fs.user_stage2_insn_abort_repeats = fs.user_stage2_insn_abort_repeats.saturating_add(1);

    let remaining =
        USER_INSN_ABORT_LOG_BUDGET
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    if remaining.is_err() {
        return;
    }
    let stage2 = fault
        .ipa
        .map(|ipa| stage2_trace_steps(sys_mem, ipa, a64.vtcr_el2, a64.vttbr_el2));
    let stage2_summary = stage2
        .as_ref()
        .map(|steps| {
            steps
                .iter()
                .map(|step| format!("L{}@{:#x}={:#018x}", step.level, step.desc_addr, step.desc))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| "n/a".to_string());
    let alt_stage2_summary =
        if ((a64.vtcr_el2 >> 14) & 0x3) == 0 && ((a64.vtcr_el2 >> 6) & 0x3) == 2 {
            fault
                .ipa
                .map(|ipa| {
                    stage2_trace_steps_from_level(sys_mem, ipa, a64.vttbr_el2, 12, 9, 1)
                        .iter()
                        .map(|step| {
                            format!("L{}@{:#x}={:#018x}", step.level, step.desc_addr, step.desc)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_else(|| "n/a".to_string())
        } else {
            "n/a".to_string()
        };
    sim_warn!(
        component = "aarch64-user-insn-abort",
        pc = pc,
        "pc={pc:#x} va={va:#x} far={far:#x} level={level} kind={kind:?} target_el={target_el:?} ipa={ipa:?} \
         ttbr0_el1={ttbr0:#x} ttbr1_el1={ttbr1:#x} tcr_el1={tcr:#x} sctlr_el1={sctlr:#x} \
         hcr_el2={hcr:#x} vttbr_el2={vttbr:#x} vtcr_el2={vtcr:#x} \
         vbar_el1={vbar1:#x} sp_el0={sp0:#x} sp_el1={sp1:#x} lr={lr:#x} \
         stage2=[{stage2}] alt_stage2=[{alt_stage2}]",
        pc = pc,
        va = fault.va,
        far = fault.far,
        level = fault.level,
        kind = fault.kind,
        target_el = fault.target_el,
        ipa = fault.ipa,
        ttbr0 = a64.ttbr0_el1,
        ttbr1 = a64.ttbr1_el1,
        tcr = a64.tcr_el1,
        sctlr = a64.sctlr_el1,
        hcr = a64.hcr_el2,
        vttbr = a64.vttbr_el2,
        vtcr = a64.vtcr_el2,
        vbar1 = a64.vbar_el1,
        sp0 = a64.sp,
        sp1 = a64.sp_el1,
        lr = a64.x[30],
        stage2 = stage2_summary,
        alt_stage2 = alt_stage2_summary,
    );
}

fn aarch64_plugin_context(a64: &Aarch64ArchState) -> helm_plugin::runtime::ArchContext {
    helm_plugin::runtime::ArchContext::Aarch64 {
        x: a64.x,
        sp: a64.current_sp(),
        pc: a64.pc,
        nzcv: a64.nzcv,
        current_el: a64.current_el,
        tpidrro_el0: a64.tpidrro_el0,
    }
}

/// Drain any [`ExceptionEvent`] queued by the architecture during this step
/// and dispatch it to plugin `on_exception` subscribers.
///
/// The field is one-shot so a stale event from a prior step never replays:
/// the `take()` always runs even when no plugin is subscribed.
fn drain_pending_exception_event(
    a64: &mut Aarch64ArchState,
    plugins: &HelmPluginRegistry,
    vcpu_idx: usize,
) {
    let Some(event) = a64.pending_exception_event.take() else {
        return;
    };
    if !plugins.has_exception_callbacks() {
        return;
    }
    let context = aarch64_plugin_context(a64);
    plugins.fire_exception(&helm_plugin::runtime::ExceptionInfo {
        vcpu_idx,
        cause: match event.cause {
            helm_arch::aarch64::exception::ExceptionCause::Sync => {
                helm_plugin::runtime::ExceptionCause::Sync
            }
            helm_arch::aarch64::exception::ExceptionCause::Irq => {
                helm_plugin::runtime::ExceptionCause::Irq
            }
        },
        from_el: event.from_el,
        target_el: event.target_el,
        vector_pc: event.vector_pc,
        elr: event.elr,
        spsr: event.spsr,
        esr: event.esr,
        far: event.far,
        insn_count: 0,
        context,
    });
}

fn estimate_kernel_linear_map_pa(
    a64: &Aarch64ArchState,
    sys_mem: &HelmAddressSpace,
    va: u64,
) -> Option<u64> {
    let ram_base = sys_mem.ram.base;
    let ram_end: u64 = ram_base + sys_mem.ram.size_bytes;
    let t1sz = ((a64.tcr_el1 >> 16) & 0x3F) as u32;
    let va_bits = 64u32.saturating_sub(t1sz).max(25);
    let page_offset: u64 = (!0u64) << va_bits;
    let pa_est = va.wrapping_sub(page_offset).wrapping_add(ram_base);
    (pa_est >= ram_base && pa_est < ram_end).then_some(pa_est)
}

#[derive(Clone, Copy)]
struct PageTableSpan {
    base: u64,
    size: u64,
}

impl PageTableSpan {
    fn intersects(self, addr: u64, size: usize) -> bool {
        let end = addr.saturating_add(size.saturating_sub(1) as u64);
        let span_end = self.base + self.size;
        addr < span_end && end >= self.base
    }
}

/// Bits in [`PageTableTracker::pages`], one per 4 KiB page, modulo the size.
const PAGE_FILTER_BITS: u64 = 1 << 16;

/// Translation regimes whose tables the tracker keeps at once (#112). A
/// hypervisor and its guest need two; Linux processes each add one.
const TRACKED_REGIMES: usize = 4;

/// The page-table pages one translation regime reached at its last walk.
struct TrackedRegime {
    signature: u64,
    /// The table bases its walks start from.
    roots: Vec<u64>,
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
struct PageTableTracker {
    /// The table pages of every kept regime, deduplicated.
    spans: Vec<PageTableSpan>,
    /// Which pages hold a table, so that an ordinary store is dismissed with
    /// one bit test. Linux has hundreds of tables, and scanning `spans` on
    /// every store took a fifth of the run time. Pages 256 MiB apart share a
    /// bit; `spans` decides.
    pages: Vec<u64>,
    valid: bool,
    /// Kept regimes, least recently entered first; the running one is last.
    regimes: Vec<TrackedRegime>,
    /// Page-table writes seen so far.
    table_writes: u64,
    /// Page-table walks done to (re)learn a regime's tables (#112).
    #[cfg(test)]
    walks: usize,
}

impl PageTableTracker {
    fn clear(&mut self) {
        self.spans.clear();
        self.regimes.clear();
        self.valid = false;
    }

    /// Whether a write touches a page-table span.
    fn is_table(&self, addr: u64, size: usize) -> bool {
        let last = addr.saturating_add(size.saturating_sub(1) as u64);
        let marked = |addr: u64| {
            let bit = (addr >> 12) % PAGE_FILTER_BITS;
            self.pages[(bit / 64) as usize] >> (bit % 64) & 1 != 0
        };
        (marked(addr) || marked(last)) && self.spans.iter().any(|span| span.intersects(addr, size))
    }

    fn build_filter(&mut self) {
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
    fn may_inline_store(&self, mmu_cfg: &MmuConfig, pa: u64) -> bool {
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

    fn note_write(
        &mut self,
        sys_mem: &mut HelmAddressSpace,
        mmu_cfg: &MmuConfig,
        addr: u64,
        size: usize,
    ) -> bool {
        if !mmu_cfg.mmu_enabled() {
            return false;
        }
        let evicted = self.enter(sys_mem, mmu_cfg);
        let hit = self.is_table(addr, size);
        if hit {
            self.table_writes = self.table_writes.wrapping_add(1);
        }
        hit || evicted
    }

    /// Make `mmu_cfg`'s regime the running one, walking its tables if they are
    /// unknown or may have changed since they were walked.
    ///
    /// Returns whether a kept regime had to be dropped to make room. The TLB
    /// must then be emptied: a TTBR switch no longer does that (#116), so the
    /// dropped regime's entries could otherwise outlive the watch on its
    /// tables, and a store into them would go unnoticed. This keeps the rule
    /// that every cached translation belongs to a regime whose tables are
    /// watched.
    fn enter(&mut self, sys_mem: &mut HelmAddressSpace, mmu_cfg: &MmuConfig) -> bool {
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
            return false;
        }
        let mut evicted = false;
        let regime = match self.regimes.iter().position(|r| r.signature == signature) {
            Some(idx) => {
                let regime = self.regimes.remove(idx);
                if regime.walked_at == self.table_writes {
                    self.regimes.push(regime);
                    return false;
                }
                self.walk(sys_mem, mmu_cfg, signature)
            }
            None => {
                if self.regimes.len() == TRACKED_REGIMES {
                    self.regimes.remove(0);
                    evicted = true;
                }
                self.walk(sys_mem, mmu_cfg, signature)
            }
        };
        self.regimes.push(regime);
        self.rebuild_union();
        evicted
    }

    /// Whether a kept regime walks a tree from the table at `root`, so that
    /// stores into that tree are seen. A tree switched away from may keep its
    /// TLB entries only then (#116).
    fn watches_root(&self, root: u64) -> bool {
        self.valid && self.regimes.iter().any(|r| r.roots.contains(&root))
    }

    fn walk(
        &mut self,
        sys_mem: &mut HelmAddressSpace,
        mmu_cfg: &MmuConfig,
        signature: u64,
    ) -> TrackedRegime {
        let mut spans = Vec::new();
        let mut seen = HashSet::new();
        let roots = active_translation_roots(mmu_cfg);
        for &root in &roots {
            collect_table_spans(sys_mem, root, &mut seen, &mut spans);
        }
        #[cfg(test)]
        {
            self.walks += 1;
        }
        TrackedRegime {
            signature,
            roots: roots.iter().map(|r| r.table_base).collect(),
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
struct TranslationRoot {
    table_base: u64,
    start_level: u8,
}

fn active_translation_roots(mmu_cfg: &MmuConfig) -> Vec<TranslationRoot> {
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

fn collect_table_spans(
    sys_mem: &mut HelmAddressSpace,
    root: TranslationRoot,
    seen: &mut HashSet<(u64, u64)>,
    spans: &mut Vec<PageTableSpan>,
) {
    collect_table_spans_inner(sys_mem, root.table_base, root.start_level, seen, spans);
}

fn collect_table_spans_inner(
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

fn start_level(ia_bits: u32) -> u8 {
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

fn table_addr_mask() -> u64 {
    0x0000_FFFF_FFFF_F000u64
}

fn page_table_tracker_signature(mmu_cfg: &MmuConfig) -> u64 {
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

/// Memory wrapper that translates VA→PA using a snapshotted MMU config.
pub struct TranslatingMem<'a> {
    pub sys_mem: &'a mut HelmAddressSpace,
    mmu_cfg: MmuConfig,
    tlb: &'a mut Tlb,
    decode_cache: &'a mut Aarch64DecodeCache,
    page_table_tracker: &'a mut PageTableTracker,
    mmu_probes: Option<&'a CpuProbes>,
    pci_msi: Option<&'a MessageInterruptEmitter>,
}

#[derive(Clone, Copy)]
struct MemAccessRecord {
    pc: u64,
    vaddr: u64,
    paddr: u64,
    size: u8,
    is_store: bool,
    is_atomic: bool,
    value_before: Option<u64>,
    value_after: Option<u64>,
}

impl Default for MemAccessRecord {
    fn default() -> Self {
        Self {
            pc: 0,
            vaddr: 0,
            paddr: 0,
            size: 0,
            is_store: false,
            is_atomic: false,
            value_before: None,
            value_after: None,
        }
    }
}

impl<'a> TranslatingMem<'a> {
    fn new(
        sys_mem: &'a mut HelmAddressSpace,
        mmu_cfg: MmuConfig,
        tlb: &'a mut Tlb,
        decode_cache: &'a mut Aarch64DecodeCache,
        page_table_tracker: &'a mut PageTableTracker,
        mmu_probes: Option<&'a CpuProbes>,
        pci_msi: Option<&'a MessageInterruptEmitter>,
    ) -> Self {
        Self {
            sys_mem,
            mmu_cfg,
            tlb,
            decode_cache,
            page_table_tracker,
            mmu_probes,
            pci_msi,
        }
    }

    #[inline]
    fn translate_va(&mut self, va: u64, access: MmuAccess) -> Result<u64, MemFault> {
        if !self.mmu_cfg.mmu_enabled() {
            return Ok(va);
        }
        let before = self
            .mmu_probes
            .filter(|probes| probes.mmu.has_listeners())
            .map(|_| self.tlb.stats());
        let result = mmu::translate_cfg(&self.mmu_cfg, va, access, self.sys_mem, Some(self.tlb));
        if let (Some(probes), Some(before)) = (self.mmu_probes, before) {
            emit_mmu_translate_probe(
                probes,
                va,
                access,
                MmuActivityDelta::between(before, self.tlb.stats()),
            );
        }
        result.map_err(|fault| mmu_fault_to_mem_fault(&fault, access))
    }
}

/// Convert an MMU fault to a `MemFault`, preserving the ISS for correct ESR injection.
#[inline]
fn mmu_fault_to_mem_fault(fault: &MmuFault, access: MmuAccess) -> MemFault {
    let is_write = access == MmuAccess::Write;
    let iss = fault.iss_data(is_write);
    MemFault::PageFault {
        addr: fault.va,
        iss,
        target_el: fault.target_el,
        ipa: fault.ipa,
    }
}

#[inline]
fn hpfar_from_ipa(ipa: u64) -> u64 {
    (ipa >> 12) << 4
}

#[derive(Clone, Copy)]
struct MmuActivityDelta {
    tlb_hit: bool,
    tlb_miss: bool,
    stage1_walk: bool,
    stage2_walk: bool,
}

impl MmuActivityDelta {
    #[inline]
    fn between(before: TlbStats, after: TlbStats) -> Self {
        Self {
            tlb_hit: after.hits > before.hits,
            tlb_miss: after.misses > before.misses,
            stage1_walk: after.stage1_walks > before.stage1_walks,
            stage2_walk: after.stage2_walks > before.stage2_walks,
        }
    }

    #[inline]
    fn is_empty(self) -> bool {
        !self.tlb_hit && !self.tlb_miss && !self.stage1_walk && !self.stage2_walk
    }
}

#[inline]
fn mmu_access_kind(access: MmuAccess) -> helm_probe::MmuAccessKind {
    match access {
        MmuAccess::Read => helm_probe::MmuAccessKind::Read,
        MmuAccess::Write => helm_probe::MmuAccessKind::Write,
        MmuAccess::Execute => helm_probe::MmuAccessKind::Execute,
    }
}

#[inline]
fn emit_mmu_translate_probe(
    probes: &CpuProbes,
    va: u64,
    access: MmuAccess,
    delta: MmuActivityDelta,
) {
    if !probes.mmu.has_listeners() || delta.is_empty() {
        return;
    }
    probe!(
        probes.mmu,
        helm_probe::MmuTranslateEvent {
            va,
            access: mmu_access_kind(access),
            tlb_hit: delta.tlb_hit,
            tlb_miss: delta.tlb_miss,
            stage1_walk: delta.stage1_walk,
            stage2_walk: delta.stage2_walk,
        }
    );
}

#[inline]
fn data_abort_ec(source_el: u8, target_el: u8) -> u32 {
    if target_el > source_el {
        EC_DATA_ABORT_EL0
    } else {
        EC_DATA_ABORT_EL1
    }
}

#[inline]
fn insn_abort_ec(source_el: u8, target_el: u8) -> u32 {
    if target_el > source_el {
        EC_INSN_ABORT_EL0
    } else {
        EC_INSN_ABORT_EL1
    }
}

impl<'a> MemInterface for TranslatingMem<'a> {
    fn read(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let mmu_access = match ty {
            AccessType::Fetch => MmuAccess::Execute,
            _ => MmuAccess::Read,
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        let mut value = 0u64;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.translate_va(cur_addr, mmu_access)?;
            let chunk_val = self.sys_mem.read(pa, chunk, ty)?;
            value |= chunk_val << (shift * 8);
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(value)
    }

    fn write(&mut self, addr: u64, size: usize, val: u64, ty: AccessType) -> Result<(), MemFault> {
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.translate_va(cur_addr, MmuAccess::Write)?;
            let chunk_bits = chunk * 8;
            let chunk_mask = if chunk_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << chunk_bits) - 1
            };
            let chunk_val = (val >> (shift * 8)) & chunk_mask;
            self.decode_cache.invalidate_range(pa, chunk);
            let mmio = self.sys_mem.address_map.lookup(pa).is_some();
            self.sys_mem.write(pa, chunk, chunk_val, ty)?;
            if mmio {
                let _ = drain_all_pci_bus_remaps(self.sys_mem);
                let _ = process_all_virtio_pci_pending(self.sys_mem, self.pci_msi);
            }
            if self
                .page_table_tracker
                .note_write(self.sys_mem, &self.mmu_cfg, pa, chunk)
            {
                self.tlb.flush();
            }
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(())
    }
}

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

/// Re-derive every valid entry of `tlb` from the page tables and panic on any
/// that no longer describes where its page lives. For `jit-tlb-verify` runs
/// and tests: a wrong entry is a silent miscompare, this makes it a crash.
#[cfg(all(feature = "jit", any(test, feature = "jit-tlb-verify")))]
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
struct JitInlineTlb<'a> {
    tlb: &'a mut helm_jit::helpers::JitFsTlb,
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
            ..
        } = fs;
        let probes = &*self.probes;
        let mut inline = JitInlineTlb {
            tlb: jit_tlb,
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
fn count_fs_jit_helper_call() {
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
fn fill_jit_inline_tlb(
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
    // adding this one.
    let generation = mem.tlb.generation();
    if generation != key.tlb_generation {
        inline.tlb.clear();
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

struct InstrumentedTranslatingMem<'a> {
    inner: TranslatingMem<'a>,
    records: [MemAccessRecord; 8],
    count: usize,
    pc: u64,
}

impl<'a> InstrumentedTranslatingMem<'a> {
    fn new(
        sys_mem: &'a mut HelmAddressSpace,
        mmu_cfg: MmuConfig,
        tlb: &'a mut Tlb,
        decode_cache: &'a mut Aarch64DecodeCache,
        page_table_tracker: &'a mut PageTableTracker,
        pc: u64,
        mmu_probes: Option<&'a CpuProbes>,
        pci_msi: Option<&'a MessageInterruptEmitter>,
    ) -> Self {
        Self {
            inner: TranslatingMem::new(
                sys_mem,
                mmu_cfg,
                tlb,
                decode_cache,
                page_table_tracker,
                mmu_probes,
                pci_msi,
            ),
            records: [MemAccessRecord::default(); 8],
            count: 0,
            pc,
        }
    }

    fn push(&mut self, rec: MemAccessRecord) {
        if self.count < self.records.len() {
            self.records[self.count] = rec;
            self.count += 1;
        }
    }

    fn recorded(&self) -> &[MemAccessRecord] {
        &self.records[..self.count]
    }
}

impl<'a> MemInterface for InstrumentedTranslatingMem<'a> {
    fn read(&mut self, addr: u64, size: usize, ty: AccessType) -> Result<u64, MemFault> {
        let mmu_access = match ty {
            AccessType::Fetch => MmuAccess::Execute,
            _ => MmuAccess::Read,
        };
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        let mut value = 0u64;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.inner.translate_va(cur_addr, mmu_access)?;
            let chunk_val = self.inner.sys_mem.read(pa, chunk, ty)?;
            self.push(MemAccessRecord {
                pc: self.pc,
                vaddr: cur_addr,
                paddr: pa,
                size: chunk as u8,
                is_store: false,
                is_atomic: ty == AccessType::Atomic,
                value_before: Some(chunk_val),
                value_after: None,
            });
            value |= chunk_val << (shift * 8);
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(value)
    }

    fn write(&mut self, addr: u64, size: usize, val: u64, ty: AccessType) -> Result<(), MemFault> {
        let mut remaining = size;
        let mut cur_addr = addr;
        let mut shift = 0usize;
        while remaining > 0 {
            let page_remaining = 0x1000usize - ((cur_addr as usize) & 0xFFF);
            let chunk = remaining.min(page_remaining);
            let pa = self.inner.translate_va(cur_addr, MmuAccess::Write)?;
            let old = self
                .inner
                .sys_mem
                .read(pa, chunk, AccessType::Load)
                .unwrap_or(0);
            let chunk_bits = chunk * 8;
            let chunk_mask = if chunk_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << chunk_bits) - 1
            };
            let chunk_val = (val >> (shift * 8)) & chunk_mask;
            self.inner.decode_cache.invalidate_range(pa, chunk);
            let mmio = self.inner.sys_mem.address_map.lookup(pa).is_some();
            self.inner.sys_mem.write(pa, chunk, chunk_val, ty)?;
            if mmio {
                let _ = drain_all_pci_bus_remaps(self.inner.sys_mem);
                let _ = process_all_virtio_pci_pending(self.inner.sys_mem, self.inner.pci_msi);
            }
            if self.inner.page_table_tracker.note_write(
                self.inner.sys_mem,
                &self.inner.mmu_cfg,
                pa,
                chunk,
            ) {
                self.inner.tlb.flush();
            }
            self.push(MemAccessRecord {
                pc: self.pc,
                vaddr: cur_addr,
                paddr: pa,
                size: chunk as u8,
                is_store: true,
                is_atomic: ty == AccessType::Atomic,
                value_before: Some(old),
                value_after: Some(chunk_val),
            });
            cur_addr += chunk as u64;
            remaining -= chunk;
            shift += chunk;
        }
        Ok(())
    }
}

/// Execute one FS-mode AArch64 instruction.
///
/// Returns `Ok(())` on success, `Err` on exception (WFI, abort, etc.).
/// The caller should handle `WaitForInterrupt` by advancing the event queue.
pub fn step_aarch64_fs<T: TimingModel>(
    a64: &mut Aarch64ArchState,
    sys_mem: &mut HelmAddressSpace,
    fs: &mut FsState,
    timing: &mut T,
    probes: &CpuProbes,
    plugins: &HelmPluginRegistry,
    vcpu_idx: usize,
    gicv3: Option<&Arc<Mutex<GicV3SharedState>>>,
    pci_msi: Option<&MessageInterruptEmitter>,
) -> Result<(), HartException> {
    // 1. Check for pending IRQ: deliver if unmasked
    if fs.irq_pending && !exception::physical_irq_masked(a64) {
        let target_el = exception::route_physical_irq(a64);
        let vector_offset = exception::irq_vector_offset(a64, target_el);
        exception::irq_entry_with_offset(a64, target_el, vector_offset);
        fs.irq_pending = false;
        drain_pending_exception_event(a64, plugins, vcpu_idx);
        return Ok(());
    }
    if vgic::virtual_irq_taken(a64) {
        let vector_offset = exception::irq_vector_offset(a64, 1);
        exception::irq_entry_with_offset(a64, 1, vector_offset);
        drain_pending_exception_event(a64, plugins, vcpu_idx);
        return Ok(());
    }

    let pc = a64.pc;

    // 2. Fetch: translate PC via MMU (with TLB), then read instruction
    let fetch_stats_before = if probes.mmu.has_listeners() {
        Some(fs.tlb.stats())
    } else {
        None
    };
    let fetch_result = mmu::translate(a64, pc, MmuAccess::Execute, sys_mem, Some(&mut fs.tlb));
    if let Some(before) = fetch_stats_before {
        emit_mmu_translate_probe(
            probes,
            pc,
            MmuAccess::Execute,
            MmuActivityDelta::between(before, fs.tlb.stats()),
        );
    }
    let fetch_pa = match fetch_result {
        Ok(r) => r.pa,
        Err(fault) => {
            maybe_log_user_insn_abort(pc, &fault, a64, fs, sys_mem);
            let target_el = fault
                .target_el
                .unwrap_or_else(|| exception::route_sync_exception(a64, EC_INSN_ABORT_EL1));
            let ec = insn_abort_ec(a64.current_el, target_el);
            let iss = fault.iss_insn();
            let syndrome = ec | (1 << 25) | iss;
            if let Some(ipa) = fault.ipa {
                a64.hpfar_el2 = hpfar_from_ipa(ipa);
            }
            exception::exception_entry(a64, target_el, syndrome, fault.far);
            // Don't return error — exception was delivered internally
            probe!(
                probes.fault,
                CpuFaultEvent {
                    pc,
                    raw: 0,
                    kind: "insn-abort"
                }
            );
            if plugins.has_fault_callbacks() {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw: 0,
                    kind: helm_plugin::runtime::FaultKind::MemoryFault,
                    message: format!("instruction abort at {pc:#x}: {fault:?}"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            return Ok(());
        }
    };

    let raw = sys_mem
        .read(fetch_pa, 4, AccessType::Fetch)
        .map_err(|_| HartException::InstructionAccessFault { addr: pc })? as u32;
    let decoded = if let Some(decoded) = fs.decode_cache.lookup(fetch_pa, raw) {
        decoded
    } else {
        let decoded = match DecodedAarch64Insn::decode(raw, pc) {
            Ok(decoded) => decoded,
            Err(_) => {
                return Err(HartException::IllegalInstruction { pc, raw });
            }
        };
        fs.decode_cache.insert(fetch_pa, decoded);
        decoded
    };

    // 4. Snapshot MMU config before execute (avoids borrow conflict on a64)
    let mmu_cfg = MmuConfig::from_arch(a64);

    // 4b. CPTR_EL2.TFP: trap FP/SIMD from EL0/EL1 to EL2
    if decoded.is_fp_simd && a64.current_el < 2 {
        let e2h = (a64.hcr_el2 >> 34) & 1 != 0;
        let trapped = if e2h {
            // VHE layout: FPEN at bits [21:20]
            let fpen = (a64.cptr_el2 >> 20) & 3;
            fpen != 3
        } else {
            // Non-VHE: TFP at bit 10
            (a64.cptr_el2 >> 10) & 1 != 0
        };
        if trapped {
            let syndrome = EC_FP_SIMD_TRAP | (1 << 25); // IL=1
            exception::exception_entry(a64, 2, syndrome, 0);
            return Ok(());
        }
    }

    let has_mem_probe = probes.mem.has_listeners();
    let has_post_step_probe = probes.post_step.has_listeners();
    let has_branch_probe = probes.branch.has_listeners();
    let has_fault_probe = probes.fault.has_listeners();
    let has_mem_callbacks = plugins.has_mem_callbacks();
    let has_insn_callbacks = plugins.has_insn_callbacks();
    let has_branch_callbacks = plugins.has_branch_callbacks();
    let has_fault_callbacks = plugins.has_fault_callbacks();

    let record_mem = has_mem_callbacks
        || has_mem_probe
        || (T::model_caps().needs_mem_access_timing && decoded.records_mem_access);
    // 5. Execute with translating memory (TLB shared between fetch and data accesses)
    let exec_result =
        if let Some(pc_written) = try_exec_gicv3_sysreg(&decoded.insn, a64, vcpu_idx, gicv3) {
            Ok(pc_written)
        } else if let Some(exec_result) = try_exec_dc_zva_instruction(
            &decoded.insn,
            a64,
            sys_mem,
            &mut fs.decode_cache,
            &mut fs.tlb,
            &mut fs.page_table_tracker,
        ) {
            exec_result
        } else if let Some(pc_written) = try_exec_at_instruction(&decoded.insn, a64, sys_mem) {
            Ok(pc_written)
        } else if record_mem {
            let mut tmem = InstrumentedTranslatingMem::new(
                sys_mem,
                mmu_cfg,
                &mut fs.tlb,
                &mut fs.decode_cache,
                &mut fs.page_table_tracker,
                pc,
                Some(probes),
                pci_msi,
            );
            let exec_result = aarch64_execute(&decoded.insn, a64, &mut tmem, Some(probes));
            for rec in tmem.recorded() {
                timing.on_mem_access(&crate::estimate_timing_mem_access(
                    &mut fs.timing_mem_model,
                    rec.vaddr,
                    rec.size as usize,
                    rec.is_store,
                    rec.is_atomic,
                ));
                plugins.fire_mem_access(
                    vcpu_idx,
                    &helm_plugin::runtime::MemInfo {
                        pc: rec.pc,
                        raw,
                        opcode_name: decoded.opcode_name,
                        class: decoded.class,
                        vaddr: rec.vaddr,
                        paddr: rec.paddr,
                        size: rec.size,
                        is_store: rec.is_store,
                        is_atomic: rec.is_atomic,
                        value_before: rec.value_before,
                        value_after: rec.value_after,
                    },
                );
                probe!(
                    probes.mem,
                    MemAccessEvent {
                        addr: rec.vaddr,
                        size: rec.size,
                        is_store: rec.is_store,
                        pc,
                    }
                );
            }
            exec_result
        } else {
            let mut tmem = TranslatingMem::new(
                sys_mem,
                mmu_cfg,
                &mut fs.tlb,
                &mut fs.decode_cache,
                &mut fs.page_table_tracker,
                Some(probes),
                pci_msi,
            );
            aarch64_execute(&decoded.insn, a64, &mut tmem, Some(probes))
        };

    match exec_result {
        Ok(pc_written) => {
            if !pc_written {
                a64.pc = a64.pc.wrapping_add(4);
            }
            if decoded.is_branch {
                let target = a64.pc;
                timing.on_branch(pc_written, decoded.predict_branch(pc, target));
            }
            timing.on_insn(&crate::aarch64_timing_info_for::<T>(&decoded, pc));
            if has_post_step_probe || has_insn_callbacks {
                probe!(
                    probes.post_step,
                    CpuStepEvent {
                        pc,
                        raw,
                        insn_class: decoded.probe_class,
                        is_stub: decoded.is_stub,
                    }
                );
                if has_insn_callbacks {
                    plugins.fire_insn_exec(
                        vcpu_idx,
                        &helm_plugin::runtime::PluginInsnInfo {
                            pc,
                            raw,
                            size: 4,
                            class: decoded.class,
                            opcode_name: decoded.opcode_name,
                            is_stub: decoded.is_stub,
                            context: aarch64_plugin_context(a64),
                        },
                    );
                }
            }
            if (has_branch_probe || has_branch_callbacks) && decoded.is_branch {
                let target = a64.pc;
                probe!(
                    probes.branch,
                    BranchEvent {
                        pc,
                        target,
                        taken: pc_written,
                        kind: decoded.probe_branch_kind,
                    }
                );
                if has_branch_callbacks {
                    plugins.fire_branch(
                        vcpu_idx,
                        &helm_plugin::runtime::BranchInfo {
                            pc,
                            target,
                            taken: pc_written,
                            kind: decoded.plugin_branch_kind,
                        },
                    );
                }
            }
            if matches!(decoded.insn.opcode, Opcode::Brk) {
                sim_warn!(
                    component = "aarch64-brk",
                    pc = pc,
                    "BRK #{} x0={:#x} lr={:#x}",
                    decoded.insn.imm,
                    a64.x[0],
                    a64.x[30]
                );
                if has_fault_callbacks {
                    plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                        vcpu_idx,
                        pc,
                        raw,
                        kind: helm_plugin::runtime::FaultKind::Breakpoint,
                        message: format!("guest BRK at {pc:#x}"),
                        insn_count: fs.tick,
                        context: aarch64_plugin_context(a64),
                    });
                }
            }
        }
        Err(HartException::WaitForInterrupt) => {
            a64.pc = a64.pc.wrapping_add(4);
            return Err(HartException::WaitForInterrupt);
        }
        Err(HartException::EnvironmentCall { pc: _, nr: _ }) => {
            probe!(
                probes.fault,
                CpuFaultEvent {
                    pc,
                    raw,
                    kind: "svc"
                }
            );
            // SVC from EL0 in FS mode
            let syndrome = EC_SVC_A64 | (1 << 25) | (decoded.insn.imm as u32 & 0xFFFF);
            let target_el = exception::route_sync_exception(a64, EC_SVC_A64);
            exception::exception_entry(a64, target_el, syndrome, 0);
        }
        Err(HartException::LoadAccessFault { addr }) => {
            maybe_log_low_addr_abort("load-abort", pc, raw, addr, a64);
            if has_fault_probe {
                probes.fault.notify(&CpuFaultEvent {
                    pc,
                    raw,
                    kind: "data-abort",
                });
            }
            if has_fault_callbacks {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw,
                    kind: helm_plugin::runtime::FaultKind::MemoryFault,
                    message: format!("load access fault at {addr:#x}"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            let target_el = exception::route_sync_exception(a64, EC_DATA_ABORT_EL1);
            let ec = data_abort_ec(a64.current_el, target_el);
            let iss = 0b000101; // Translation fault L1
            let syndrome = ec | (1 << 25) | iss;
            exception::exception_entry(a64, target_el, syndrome, addr);
        }
        Err(HartException::StoreAccessFault { addr }) => {
            maybe_log_low_addr_abort("store-abort", pc, raw, addr, a64);
            if has_fault_probe {
                probes.fault.notify(&CpuFaultEvent {
                    pc,
                    raw,
                    kind: "store-abort",
                });
            }
            if has_fault_callbacks {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw,
                    kind: helm_plugin::runtime::FaultKind::MemoryFault,
                    message: format!("store/AMO access fault at {addr:#x}"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            let target_el = exception::route_sync_exception(a64, EC_DATA_ABORT_EL1);
            let ec = data_abort_ec(a64.current_el, target_el);
            let iss = (1 << 6) | 0b000101; // WnR=1, Translation fault L1
            let syndrome = ec | (1 << 25) | iss;
            exception::exception_entry(a64, target_el, syndrome, addr);
        }
        Err(HartException::DataAbort {
            addr,
            iss,
            target_el,
            ipa,
        }) => {
            maybe_log_low_addr_abort("data-abort", pc, raw, addr, a64);
            if has_fault_probe {
                probes.fault.notify(&CpuFaultEvent {
                    pc,
                    raw,
                    kind: "data-abort",
                });
            }
            if has_fault_callbacks {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw,
                    kind: helm_plugin::runtime::FaultKind::MemoryFault,
                    message: format!("data abort at {addr:#x} iss={iss:#x}"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            let target_el = target_el
                .unwrap_or_else(|| exception::route_sync_exception(a64, EC_DATA_ABORT_EL1));
            let ec = data_abort_ec(a64.current_el, target_el);
            // Only a stage-2 abort carries the access syndrome, and not one on a
            // stage-1 table walk (S1PTW, bit 7).
            let isv = if target_el == 2 && ipa.is_some() && iss & (1 << 7) == 0 {
                stage2_data_abort_isv(raw)
            } else {
                0
            };
            let syndrome = ec | (1 << 25) | isv | iss;
            if let Some(ipa) = ipa {
                a64.hpfar_el2 = hpfar_from_ipa(ipa);
            }
            exception::exception_entry(a64, target_el, syndrome, addr);
        }
        Err(HartException::InstructionAbort {
            addr,
            iss,
            target_el,
            ipa,
        }) => {
            if has_fault_probe {
                probes.fault.notify(&CpuFaultEvent {
                    pc,
                    raw,
                    kind: "insn-abort",
                });
            }
            if has_fault_callbacks {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw,
                    kind: helm_plugin::runtime::FaultKind::MemoryFault,
                    message: format!("instruction abort at {addr:#x} iss={iss:#x}"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            let target_el = target_el
                .unwrap_or_else(|| exception::route_sync_exception(a64, EC_INSN_ABORT_EL1));
            let ec = insn_abort_ec(a64.current_el, target_el);
            let syndrome = ec | (1 << 25) | iss;
            if let Some(ipa) = ipa {
                a64.hpfar_el2 = hpfar_from_ipa(ipa);
            }
            exception::exception_entry(a64, target_el, syndrome, addr);
        }
        Err(HartException::IllegalInstruction { pc, raw }) => {
            // Route undefined instructions through the kernel's exception
            // vector (architecturally correct: UNDEF -> synchronous exception).
            // EC=0 (Unknown reason), IL=1 (32-bit instruction length)
            if has_fault_probe {
                probes.fault.notify(&CpuFaultEvent {
                    pc,
                    raw,
                    kind: "undef",
                });
            }
            if has_fault_callbacks {
                plugins.fire_fault(&helm_plugin::runtime::FaultInfo {
                    vcpu_idx,
                    pc,
                    raw,
                    kind: helm_plugin::runtime::FaultKind::IllegalInstruction,
                    message: format!("undefined instruction at {pc:#x} (raw={raw:#010x})"),
                    insn_count: fs.tick,
                    context: aarch64_plugin_context(a64),
                });
            }
            let syndrome = EC_UNKNOWN | (1 << 25);
            let target_el = exception::route_sync_exception(a64, EC_UNKNOWN);
            // An UNDEF delivered to the guest is a guest-visible architectural
            // event that nothing else reports: it is not a decode *stub*, so it
            // never reaches `note_unimplemented_instruction()`, and the probe
            // and plugin hooks above only fire for a listener that is already
            // attached. Without this the guest just sees SIGILL and the opcode
            // Helm refused is unrecoverable from the outside.
            sim_warn!(
                component = "aarch64-undef-insn",
                pc = pc,
                "undefined instruction raw={raw:#010x} \
                 el={el} target_el={target_el:?}",
                raw = raw,
                el = a64.current_el,
                target_el = target_el,
            );
            exception::exception_entry(a64, target_el, syndrome, 0);
        }
        Err(e) => return Err(e),
    }

    // 6. Invalidate software TLB if any TLBI/DC/IC instruction was executed.
    // Linux always issues TLBI after modifying page tables; honouring it is
    // required for correctness even in a functional (no-cache) simulation.
    if a64.tlb_flush_pending {
        if let Some(va) = a64.tlb_flush_va.take() {
            fs.tlb.invalidate_va(va);
        } else if let Some(asid) = a64.tlb_flush_asid.take() {
            fs.tlb.flush_asid(asid);
        } else if let Some(vmid) = a64.tlb_flush_vmid.take() {
            // VMID-scoped invalidation only drops entries belonging to the
            // current guest, matching the architectural intent of TLBI
            // VMALLE1 / VMALLS12E1 issued by EL2 software when retiring or
            // recycling a stage-2 context.
            fs.tlb.flush_vmid(vmid);
        } else if let Some((vmid, ipa_page)) = a64.tlb_flush_ipa.take() {
            // TLBI IPAS2E1{IS} / IPAS2LE1{IS}: drop only the entries inside
            // `vmid` whose stage-2 mapping went through `ipa_page`.
            fs.tlb.flush_ipa(vmid, ipa_page);
        } else {
            fs.tlb.flush();
            // A TLBI of everything says the guest changed its tables in ways
            // it may not have stored through the tracker: start over. The
            // other source of a full flush is an MSR that changes SCTLR, TCR,
            // VTCR, or VTTBR's table base (#116); that only selects another
            // regime, which the tracker keys its kept regimes by, so they stay
            // (#112). Only a TLBI sets `tlb_flush_broadcast`, and the engine
            // clears it after the step.
            if a64.tlb_flush_broadcast {
                fs.page_table_tracker.clear();
            }
        }
        a64.tlb_flush_pending = false;
    }
    // A TTBR write switched table trees without a flush (#116). The old
    // tree's entries may stay only if the tracker watches that tree, so a
    // store into it would still empty the TLB. A stage-2 guest's TTBR holds
    // an IPA, which the tracker cannot watch.
    if let Some((old, el1)) = a64.ttbr_switched_from.take() {
        let guest_ipa = el1 && a64.hcr_el2 & 1 != 0;
        if guest_ipa || !fs.page_table_tracker.watches_root(old & table_addr_mask()) {
            fs.tlb.flush();
        }
    }

    // 7. Advance tick counter.
    fs.tick += effective_tick_step(a64, fs);

    // 8. Update virtual counter (used by MRS CNTVCT_EL0)
    a64.cntvct_el0 = fs.tick;

    // 9. Drain any exception event captured during this step.
    drain_pending_exception_event(a64, plugins, vcpu_idx);

    Ok(())
}

/// ESR for a trapped MSR/MRS (EC 0x18).
fn sysreg_trap_syndrome(insn: &helm_arch::aarch64::insn::Instruction) -> u32 {
    let encoded = insn.imm as u32;
    let op0 = (encoded >> 14) & 0x3;
    let op1 = (encoded >> 11) & 0x7;
    let crn = (encoded >> 7) & 0xF;
    let crm = (encoded >> 3) & 0xF;
    let op2 = encoded & 0x7;
    let rt = insn.raw & 0x1F;
    let read = u32::from(insn.opcode == Opcode::Mrs);
    (0x18 << 26)
        | (1 << 25)
        | (op0 << 20)
        | (op2 << 17)
        | (op1 << 14)
        | (crn << 10)
        | (rt << 5)
        | (crm << 1)
        | read
}

fn try_exec_gicv3_sysreg(
    insn: &helm_arch::aarch64::insn::Instruction,
    a64: &mut Aarch64ArchState,
    vcpu_idx: usize,
    gicv3: Option<&Arc<Mutex<GicV3SharedState>>>,
) -> Option<bool> {
    if a64.current_el == 1
        && matches!(insn.opcode, Opcode::Mrs | Opcode::Msr)
        && helm_hw_intc::gicv3::sysregs::is_icc_reg(insn.imm as u32)
    {
        let encoded = insn.imm as u32;
        let is_read = insn.opcode == Opcode::Mrs;
        let write = (!is_read).then(|| a64.read_x(insn.rd));
        match vgic::icv_access(a64, encoded, write) {
            IcvAccess::Physical => {}
            IcvAccess::TrapToEl2 => {
                exception::exception_entry(a64, 2, sysreg_trap_syndrome(insn), 0);
                return Some(true);
            }
            IcvAccess::Virtual { value, deactivate } => {
                if is_read {
                    a64.write_x(insn.rd, value);
                }
                if let Some(intid) = deactivate {
                    gicv3?.lock().unwrap().cpu_deactivate(vcpu_idx, intid);
                }
                return Some(false);
            }
        }
    }
    match insn.opcode {
        Opcode::Mrs => {
            let shared = gicv3?;
            let encoded = insn.imm as u32;
            if !helm_hw_intc::gicv3::sysregs::is_icc_reg(encoded) {
                return None;
            }
            let mut shared = shared.lock().unwrap();
            let val = helm_hw_intc::gicv3::sysregs::icc_read(&mut shared, vcpu_idx, encoded)?;
            a64.write_x(insn.rd, val);
            Some(false)
        }
        Opcode::Msr => {
            let shared = gicv3?;
            let encoded = insn.imm as u32;
            if !helm_hw_intc::gicv3::sysregs::is_icc_reg(encoded) {
                return None;
            }
            let mut shared = shared.lock().unwrap();
            let val = a64.read_x(insn.rd);
            helm_hw_intc::gicv3::sysregs::icc_write(&mut shared, vcpu_idx, encoded, val)
                .then_some(false)
        }
        _ => None,
    }
}

/// Handle AT S1E1R/W instructions using physical memory (bypasses MMU).
///
/// The AT instruction performs a page table walk using physical addresses
/// (the same as `mmu::translate`). It must use `sys_mem` (raw physical memory)
/// NOT `TranslatingMem` — using TranslatingMem would cause infinite recursion
/// (AT → translate → mem.read → translate → ...).
///
/// Returns `Some(false)` if the instruction was an AT, `None` otherwise.
fn try_exec_at_instruction(
    insn: &helm_arch::aarch64::insn::Instruction,
    a64: &mut Aarch64ArchState,
    sys_mem: &mut HelmAddressSpace,
) -> Option<bool> {
    if insn.opcode != Opcode::Sys {
        return None;
    }
    let raw = insn.raw;
    let op0 = (raw >> 19) & 0x3;
    let op1 = (raw >> 16) & 0x7;
    let crn = (raw >> 12) & 0xF;
    let crm = (raw >> 8) & 0xF;
    let op2 = (raw >> 5) & 0x7;
    let rt = raw & 0x1F;

    // AT: op0 in {0b00, 0b01}, CRn=0b0111, CRm=0b1000
    // S1E1R/W: op0=0b00. S1E0R/W: op0=0b00 (op1 differs). S12E1/S12E0: op0=0b01.
    if !(crn == 0b0111 && crm == 0b1000 && op0 <= 0b01) {
        return None;
    }

    let va = a64.read_x(rt);
    let is_s12e1 = op0 == 0b01 && op1 == 0 && matches!(op2, 0b100 | 0b101);
    if !a64.mmu_enabled() && !is_s12e1 {
        a64.par_el1 = va & 0x0000_FFFF_FFFF_F000;
    } else {
        let access = if op2 & 1 != 0 {
            mmu::MmuAccess::Write
        } else {
            mmu::MmuAccess::Read
        };
        // Walk page tables using physical memory — no TLB, no MMU wrapping.
        let result = if is_s12e1 {
            mmu::translate(a64, va, access, sys_mem, None).map(|r| r.pa)
        } else {
            let mut cfg = MmuConfig::from_arch(a64);
            if cfg.current_el == 1 && cfg.hcr_el2 & 1 != 0 {
                mmu::translate_stage1_cfg(&cfg, va, access, sys_mem)
            } else {
                cfg.hcr_el2 = 0;
                mmu::translate_cfg(&cfg, va, access, sys_mem, None)
            }
        };
        match result {
            Ok(result) => {
                a64.par_el1 = result & 0x0000_FFFF_FFFF_F000;
            }
            Err(_fault) => {
                // The page table walk failed. On real hardware AT always
                // performs a fresh walk (never uses the TLB) so it would
                // succeed for any VA the kernel has mapped in its page
                // tables. Our walker can fail during early boot when the
                // kernel's `init_pg_dir` covers only a subset of RAM.
                //
                // The kernel uses AT inside `is_spurious_el1_translation_fault()`
                // to decide whether a data/instruction abort is real or stale-TLB.
                // If AT reports failure (PAR_EL1.F=1), the kernel treats the
                // fault as genuine and enters the abort handler — which during
                // early init causes a hang or panic.
                //
                // Strategy: derive PAGE_OFFSET from TCR_EL1.T1SZ to convert
                // the kernel VA to a candidate PA, then accept it if it lands
                // in the RAM region. This works for any VA_BITS configuration
                // (39, 48, 52, ...) because T1SZ fully encodes the split.
                // If the VA doesn't map to RAM, report the real fault status
                // so the kernel can handle truly invalid accesses.
                if let Some(pa_est) = estimate_kernel_linear_map_pa(a64, sys_mem, va) {
                    a64.par_el1 = pa_est & 0x0000_FFFF_FFFF_F000;
                } else {
                    let fst = _fault.fault_status_code_pub();
                    a64.par_el1 = 1 | ((fst as u64) << 1);
                }
            }
        }
    }
    Some(false)
}

fn try_exec_dc_zva_instruction(
    insn: &helm_arch::aarch64::insn::Instruction,
    a64: &mut Aarch64ArchState,
    sys_mem: &mut HelmAddressSpace,
    decode_cache: &mut Aarch64DecodeCache,
    tlb: &mut Tlb,
    page_table_tracker: &mut PageTableTracker,
) -> Option<Result<bool, HartException>> {
    if insn.opcode != Opcode::DcZva {
        return None;
    }

    let block_size = 64u64;
    let va = a64.read_x(insn.rd);
    let aligned_va = va & !(block_size - 1);
    let aligned_pa = if !a64.mmu_enabled() {
        aligned_va
    } else {
        match mmu::translate(a64, aligned_va, MmuAccess::Write, sys_mem, None) {
            Ok(result) => result.pa & !(block_size - 1),
            Err(fault) => {
                if let Some(pa_est) = estimate_kernel_linear_map_pa(a64, sys_mem, aligned_va) {
                    pa_est & !(block_size - 1)
                } else {
                    return Some(Err(HartException::DataAbort {
                        addr: aligned_va,
                        iss: fault.iss_data(true),
                        target_el: fault.target_el,
                        ipa: fault.ipa,
                    }));
                }
            }
        }
    };

    decode_cache.invalidate_range(aligned_pa, block_size as usize);
    let mmu_cfg = MmuConfig::from_arch(a64);
    for off in (0..block_size).step_by(8) {
        if sys_mem
            .write(aligned_pa + off, 8, 0, AccessType::Store)
            .is_err()
        {
            return Some(Err(HartException::StoreAccessFault {
                addr: aligned_pa + off,
            }));
        }
    }
    if page_table_tracker.note_write(sys_mem, &mmu_cfg, aligned_pa, block_size as usize) {
        tlb.flush();
    }

    Some(Ok(false))
}

/// Check and fire the generic timer if conditions are met.
///
/// Call this periodically (e.g. every 1024 instructions) to evaluate both
/// the physical (INTID 30) and virtual (INTID 27) generic timers.
///
/// Maintains `CNTP_CTL_EL0.ISTATUS` (bit 2) and `CNTV_CTL_EL0.ISTATUS` (bit 2)
/// so the Linux ISR can confirm the timer fired by reading CTL.ISTATUS.
///
/// Returns `(p_fire, v_fire, h_fire)`: whether physical, virtual, or
/// hypervisor-physical timer should assert. Caller must assert/deassert the
/// corresponding PPIs in the GIC.
pub fn check_timers(a64: &mut Aarch64ArchState, fs: &mut FsState) -> (bool, bool, bool) {
    // Physical timer (CNTP): INTID 30
    let p_ctl = a64.cntp_ctl_el0;
    let p_cond = (p_ctl & 1 != 0) && a64.cntp_cval_el0 <= fs.tick; // ENABLE && deadline met
                                                                   // Maintain ISTATUS (bit 2) — read-only to SW, set by hardware
    if p_cond {
        a64.cntp_ctl_el0 |= 4;
    } else {
        a64.cntp_ctl_el0 &= !4;
    }
    let p_fire = p_cond && (p_ctl & 2 == 0); // ENABLE && deadline && !IMASK

    // Virtual timer (CNTV): INTID 27
    let v_ctl = a64.cntv_ctl_el0;
    let v_cond = (v_ctl & 1 != 0) && a64.cntv_cval_el0 <= fs.tick;
    if v_cond {
        a64.cntv_ctl_el0 |= 4;
    } else {
        a64.cntv_ctl_el0 &= !4;
    }
    let v_fire = v_cond && (v_ctl & 2 == 0);

    // Hypervisor physical timer (CNTHP): INTID 26 / PPI 10
    let h_ctl = a64.cnthp_ctl_el2;
    let h_cond = (h_ctl & 1 != 0) && a64.cnthp_cval_el2 <= fs.tick;
    if h_cond {
        a64.cnthp_ctl_el2 |= 4;
    } else {
        a64.cnthp_ctl_el2 &= !4;
    }
    let h_fire = h_cond && (h_ctl & 2 == 0);

    (p_fire, v_fire, h_fire)
}

#[inline]
fn effective_tick_step(a64: &Aarch64ArchState, fs: &FsState) -> u64 {
    let phys_timer_live = (a64.cntp_ctl_el0 & 1 != 0) && (a64.cntp_ctl_el0 & 2 == 0);
    let virt_timer_live = (a64.cntv_ctl_el0 & 1 != 0) && (a64.cntv_ctl_el0 & 2 == 0);
    let hyp_timer_live = (a64.cnthp_ctl_el2 & 1 != 0) && (a64.cnthp_ctl_el2 & 2 == 0);

    // Global tick scaling is safe for early boot delay loops, but once the
    // guest has a live generic timer it can outrun the timer IRQ handler and
    // corrupt the kernel's interrupt return path. Fall back to the base rate
    // while timer IRQ delivery is active.
    if phys_timer_live || virt_timer_live || hyp_timer_live {
        1
    } else {
        fs.tick_scale
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::address_space::HelmAddressSpace;
    use crate::platform::arm_virt;
    use crate::FlatMem;
    use helm_arch::aarch64::insn::Opcode;
    use helm_core::MemInterface;
    use helm_diag::{install_monitor, uninstall_monitor, DiagSink};
    use helm_hw_intc::build_gicv2_mp;
    use helm_hw_pci::{config::PciConfigSpace, Bdf, PciBus, PciEndpoint};
    use helm_hw_virtio::pci::build_virtio_pci_rng_pair;
    use helm_platform::aarch64::virt::PCIE_MSI_ADDR;
    use helm_plugin::api::{HelmPlugin, HelmPluginArgs};
    use helm_plugin::HelmPluginRegistry;
    use helm_timing::VirtualTiming;
    use std::io::BufRead;
    use std::sync::{Arc, Mutex};

    fn make_fs_env() -> (
        Aarch64ArchState,
        HelmAddressSpace,
        FsState,
        CpuProbes,
        HelmPluginRegistry,
    ) {
        let mut a64 = Aarch64ArchState::new();
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 0; // MMU disabled

        let ram = FlatMem::new(0, 0x40_0000);
        let sys_mem = HelmAddressSpace::new(ram);
        let fs = FsState::new();
        let probes = CpuProbes::default();
        let plugins = HelmPluginRegistry::new();

        (a64, sys_mem, fs, probes, plugins)
    }

    fn step_fs(
        a64: &mut Aarch64ArchState,
        sys_mem: &mut HelmAddressSpace,
        fs: &mut FsState,
        probes: &CpuProbes,
        plugins: &HelmPluginRegistry,
    ) -> Result<(), HartException> {
        let mut timing = VirtualTiming::default();
        step_aarch64_fs(
            a64,
            sys_mem,
            fs,
            &mut timing,
            probes,
            plugins,
            0,
            None,
            None,
        )
    }

    fn store_u64(sys_mem: &mut HelmAddressSpace, addr: u64, value: u64) {
        sys_mem.ram.load_bytes(addr, &value.to_le_bytes());
    }

    fn map_l3_page(
        sys_mem: &mut HelmAddressSpace,
        root: u64,
        l2_table: u64,
        l3_table: u64,
        va: u64,
        pa: u64,
        leaf_extra: u64,
    ) {
        let l1_index = ((va >> 30) & 0x1FF) * 8;
        let l2_index = ((va >> 21) & 0x1FF) * 8;
        let l3_index = ((va >> 12) & 0x1FF) * 8;
        store_u64(sys_mem, root + l1_index, l2_table | 0x3);
        store_u64(sys_mem, l2_table + l2_index, l3_table | 0x3);
        store_u64(
            sys_mem,
            l3_table + l3_index,
            (pa & !0xFFF) | leaf_extra | 0x3,
        );
    }

    fn map_l3_leaf(
        sys_mem: &mut HelmAddressSpace,
        l3_table: u64,
        va: u64,
        pa: u64,
        leaf_extra: u64,
    ) {
        let l3_index = ((va >> 12) & 0x1FF) * 8;
        store_u64(
            sys_mem,
            l3_table + l3_index,
            (pa & !0xFFF) | leaf_extra | 0x3,
        );
    }

    fn map_stage2_l3_page(
        sys_mem: &mut HelmAddressSpace,
        vttbr: u64,
        l3_table: u64,
        ipa: u64,
        pa: u64,
        leaf_extra: u64,
    ) {
        let l2_index = ((ipa >> 21) & 0x1FF) * 8;
        let l3_index = ((ipa >> 12) & 0x1FF) * 8;
        store_u64(sys_mem, vttbr + l2_index, l3_table | 0x3);
        store_u64(
            sys_mem,
            l3_table + l3_index,
            (pa & !0xFFF) | leaf_extra | 0x3,
        );
    }

    fn encode_sys(rt: u32, op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
        0xD508_0000 | (op0 << 19) | (op1 << 16) | (crn << 12) | (crm << 8) | (op2 << 5) | rt
    }

    struct TestPciEndpoint {
        config: PciConfigSpace,
        vendor: u16,
        device: u16,
        class: u32,
    }

    impl TestPciEndpoint {
        fn new(vendor_id: u16, device_id: u16, class_code: u32) -> Self {
            Self {
                config: PciConfigSpace::new(vendor_id, device_id, class_code, 0x00),
                vendor: vendor_id,
                device: device_id,
                class: class_code,
            }
        }

        fn with_bar0(mut self, base: u32, size: u32) -> Self {
            self.config.set_bar_size(0, size);
            self.config.write(0x10, 4, base);
            self
        }
    }

    impl PciEndpoint for TestPciEndpoint {
        fn config_read(&self, offset: u16, size: usize) -> u32 {
            let off = offset as usize;
            match size {
                1 => self.config.data_ref().get(off).copied().unwrap_or(0) as u32,
                2 => self
                    .config
                    .data_ref()
                    .get(off..off + 2)
                    .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as u32)
                    .unwrap_or(0),
                4 => self
                    .config
                    .data_ref()
                    .get(off..off + 4)
                    .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                    .unwrap_or(0),
                _ => 0,
            }
        }

        fn config_write(&mut self, offset: u16, size: usize, val: u32) {
            self.config.write(offset, size, val);
        }

        fn vendor_id(&self) -> u16 {
            self.vendor
        }

        fn device_id(&self) -> u16 {
            self.device
        }

        fn class_code(&self) -> u32 {
            self.class
        }

        fn bar_base(&self, bar_index: u8) -> Option<u64> {
            self.config.bar_address(bar_index as usize)
        }

        fn bar_size(&self, bar_index: u8) -> Option<u64> {
            self.config.bar_size(bar_index as usize)
        }
    }

    struct MockBarDevice {
        last_write_offset: u64,
        last_write_val: u64,
    }

    impl MockBarDevice {
        fn new() -> Self {
            Self {
                last_write_offset: u64::MAX,
                last_write_val: 0,
            }
        }
    }

    impl helm_devices::Device for MockBarDevice {
        fn read(&mut self, _offset: u64, _size: usize) -> u64 {
            0
        }

        fn write(&mut self, offset: u64, _size: usize, val: u64) {
            self.last_write_offset = offset;
            self.last_write_val = val;
        }

        fn region_size(&self) -> u64 {
            0x1000
        }
    }

    /// The page filter in front of the exact check may only skip work: missing
    /// a store to a page table leaves stale translations in the TLB. Issue #32.
    #[test]
    fn page_table_writes_are_detected_exactly_whatever_the_filter_says() {
        let alias = PAGE_FILTER_BITS << 12;
        let bases = [0x4000_0000u64, 0x4000_3000, 0x4000_3000 + 5 * alias];
        let mut tracker = PageTableTracker::default();
        for base in bases {
            tracker.spans.push(PageTableSpan { base, size: 4096 });
        }
        tracker.build_filter();

        for base in bases.into_iter().chain([0x4000_0000 + alias, 0x4800_0000]) {
            for offset in -20i64..4120 {
                for size in [1, 4, 8, 16] {
                    let addr = base.wrapping_add_signed(offset);
                    let exact = tracker.spans.iter().any(|s| s.intersects(addr, size));
                    assert_eq!(tracker.is_table(addr, size), exact, "{addr:#x}+{size}");
                }
            }
        }
    }

    // ── #112: one tracker for every recently used translation regime ────────
    //
    // Layout shared by the tests below (39-bit VAs, 4 KiB granule, start level 1):
    // the EL1 regime's tables at 0x10_000 (L1), 0x11_000 (L2), 0x12_000 (L3),
    // mapping EL1_VA to EL1_OLD_PA; the EL2 regime's tables at 0x20_000..,
    // mapping EL2_ALIAS_VA onto the EL1 L3 table, as a hypervisor maps its
    // guest's memory; DATA_PA is ordinary RAM.
    const EL1_ROOT: u64 = 0x10_000;
    const EL1_L2: u64 = 0x11_000;
    const EL1_L3: u64 = 0x12_000;
    const EL1_VA: u64 = 0x1000_0000;
    const EL1_OLD_PA: u64 = 0x130_000;
    const EL1_NEW_PA: u64 = 0x140_000;
    const EL2_ROOT: u64 = 0x20_000;
    // A different direct-mapped TLB slot from EL1_VA, so EL2's own accesses do
    // not evict the EL1 entry the test is about.
    const EL2_ALIAS_VA: u64 = 0x7000_5000;
    const DATA_PA: u64 = 0x200_000;
    const AF: u64 = 1 << 10;

    fn two_regime_env() -> (HelmAddressSpace, MmuConfig, MmuConfig) {
        let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x40_0000));
        map_l3_page(
            &mut sys_mem,
            EL1_ROOT,
            EL1_L2,
            EL1_L3,
            EL1_VA,
            EL1_OLD_PA,
            AF,
        );
        map_l3_page(
            &mut sys_mem,
            EL2_ROOT,
            0x21_000,
            0x22_000,
            EL2_ALIAS_VA,
            EL1_L3,
            AF,
        );
        store_u64(&mut sys_mem, EL1_OLD_PA, 0x1111_2222_3333_4444);
        store_u64(&mut sys_mem, EL1_NEW_PA, 0xAAAA_BBBB_CCCC_DDDD);

        let mut a64 = Aarch64ArchState::new();
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (1 << 23); // T0SZ=25, TTBR1 walks disabled
        a64.ttbr0_el1 = EL1_ROOT;
        a64.sctlr_el2 = 1;
        a64.tcr_el2 = 25;
        a64.ttbr0_el2 = EL2_ROOT;
        a64.current_el = 1;
        let el1 = MmuConfig::from_arch(&a64);
        a64.current_el = 2;
        let el2 = MmuConfig::from_arch(&a64);
        (sys_mem, el1, el2)
    }

    /// Issue #112: the tracker held the tables of one regime only, so every
    /// switch between a hypervisor at EL2 and its guest at EL1 threw the other
    /// regime's tables away and walked them again on the first store after the
    /// switch back: 6.3% of host time on an idle L4Re guest.
    #[test]
    fn tracker_walks_each_regime_once_however_often_the_guest_switches() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        let mut tracker = PageTableTracker::default();
        for _ in 0..10 {
            assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
            assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
        }
        assert!(
            tracker.walks <= 2,
            "{} page-table walks for 20 stores in two regimes",
            tracker.walks
        );
    }

    /// Issue #112: while EL2 was active only EL2's tables were tracked, so a
    /// hypervisor store into its guest's page table did not flush the TLB and
    /// the guest kept translating through the old descriptor.
    #[test]
    fn a_store_at_el2_into_an_el1_page_table_reaches_the_next_el1_access() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        let mut tlb = Tlb::new();
        let mut decode_cache = Aarch64DecodeCache::new();
        let mut tracker = PageTableTracker::default();
        let mut access = |cfg: MmuConfig, write: Option<(u64, u64)>, read: u64| {
            let mut mem = TranslatingMem::new(
                &mut sys_mem,
                cfg,
                &mut tlb,
                &mut decode_cache,
                &mut tracker,
                None,
                None,
            );
            if let Some((va, val)) = write {
                mem.write(va, 8, val, AccessType::Store).unwrap();
            }
            mem.read(read, 8, AccessType::Load).unwrap()
        };

        // The guest runs (it stores, which is when the tracker learns its
        // regime) and reads through the descriptor, caching it in the TLB.
        let data_va = EL1_VA + 8;
        assert_eq!(
            access(el1, Some((data_va, 7)), EL1_VA),
            0x1111_2222_3333_4444
        );
        // The hypervisor stores to the guest's table: EL1 data in the
        // descriptor for EL1_VA now points at EL1_NEW_PA.
        let desc_alias = EL2_ALIAS_VA + ((EL1_VA >> 12) & 0x1FF) * 8;
        access(el2, Some((desc_alias, EL1_NEW_PA | AF | 0x3)), desc_alias);
        assert_eq!(access(el1, None, EL1_VA), 0xAAAA_BBBB_CCCC_DDDD);
    }

    /// Neighbouring case to the one above: ordinary data stores in either regime
    /// must not count as page-table writes (each one would flush the TLB).
    #[test]
    fn data_stores_in_either_regime_are_not_page_table_writes() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        let mut tracker = PageTableTracker::default();
        assert!(tracker.note_write(&mut sys_mem, &el1, EL1_L3, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el1, EL1_OLD_PA, 8));
    }

    /// Issue #112 guard: a new table base programmed while its regime is not
    /// running (a hypervisor switching its guest's address space) is a regime
    /// the tracker has not seen; its tables must be walked before they count.
    #[test]
    fn a_table_base_changed_while_its_regime_is_inactive_is_tracked() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        map_l3_page(
            &mut sys_mem,
            0x30_000,
            0x31_000,
            0x32_000,
            EL1_VA,
            EL1_OLD_PA,
            AF,
        );
        let mut el1_b = el1;
        el1_b.ttbr0_el1 = 0x30_000;
        let mut tracker = PageTableTracker::default();
        assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
        assert!(tracker.note_write(&mut sys_mem, &el1_b, 0x32_000, 8));
        assert!(tracker.note_write(&mut sys_mem, &el1_b, 0x31_000, 8));
    }

    /// Issue #112 guard: a table the running regime links into its own tree is
    /// tracked once that regime is entered again, as when every switch walked.
    #[test]
    fn a_table_a_regime_links_itself_is_tracked_after_a_switch_back() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        let mut tracker = PageTableTracker::default();
        assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
        // EL1 links a new L3 table at 0x13_000 for the next 2 MiB.
        let next_l2_slot = EL1_L2 + (((EL1_VA >> 21) & 0x1FF) + 1) * 8;
        store_u64(&mut sys_mem, next_l2_slot, 0x13_000 | 0x3);
        assert!(tracker.note_write(&mut sys_mem, &el1, next_l2_slot, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
        assert!(tracker.note_write(&mut sys_mem, &el1, 0x13_000, 8));
    }

    /// Issue #112: while EL2 was active only EL2's tables were tracked, so a
    /// hypervisor store that links a new table into its guest's tree was not
    /// seen as a page-table write at all (no TLB flush). Once the guest runs
    /// again, its new table must be tracked too.
    #[test]
    fn a_table_el2_links_into_the_el1_tree_is_tracked_back_at_el1() {
        let (mut sys_mem, el1, el2) = two_regime_env();
        let mut tracker = PageTableTracker::default();
        assert!(!tracker.note_write(&mut sys_mem, &el1, DATA_PA, 8));
        assert!(!tracker.note_write(&mut sys_mem, &el2, DATA_PA, 8));
        let next_l2_slot = EL1_L2 + (((EL1_VA >> 21) & 0x1FF) + 1) * 8;
        store_u64(&mut sys_mem, next_l2_slot, 0x13_000 | 0x3);
        assert!(tracker.note_write(&mut sys_mem, &el2, next_l2_slot, 8));
        assert!(tracker.note_write(&mut sys_mem, &el1, 0x13_000, 8));
    }

    /// Issue #112: an `MSR` to a translation register asks for a full TLB
    /// flush, and the flush made the tracker forget every regime. Fiasco writes
    /// `TTBR0_EL2` on every switch, so the tables were walked again on every
    /// timer tick even with the regimes cached. A new register value is a new
    /// regime anyway; only a `TLBI` of everything (the neighbouring case
    /// below) should make the tracker forget.
    #[test]
    fn a_translation_register_write_does_not_make_the_tracker_forget() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let data_va = 0xFFFF_FF80_0000_2000u64;
        let (ttbr_a, ttbr_b) = (0x50_000u64, 0x60_000u64); // empty user trees
        a64.pc = kernel_va;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.ttbr0_el1 = ttbr_a;
        a64.x[1] = data_va;
        a64.x[5] = ttbr_b;
        a64.x[6] = ttbr_a;
        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            kernel_va,
            kernel_pa,
            AF,
        );
        map_l3_leaf(&mut sys_mem, 0x12_000, data_va, 0x200_000, AF);
        let program = [
            0xF900_0020u32, // STR X0, [X1]          regime A: walked
            0xD518_2005,    // MSR TTBR0_EL1, X5
            0xF900_0020,    // STR X0, [X1]          regime B: walked
            0xD518_2006,    // MSR TTBR0_EL1, X6
            0xF900_0020,    // STR X0, [X1]          regime A again: known
            0xD508_871F,    // TLBI VMALLE1
            0xF900_0020,    // STR X0, [X1]          forgotten: walked
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(kernel_pa + idx as u64 * 4, &insn.to_le_bytes());
        }
        for _ in 0..5 {
            assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        }
        assert_eq!(
            fs.page_table_tracker.walks, 2,
            "walks after two regimes and a switch back"
        );
        for _ in 0..2 {
            assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        }
        assert_eq!(
            fs.page_table_tracker.walks, 3,
            "a TLBI of everything must still forget"
        );
    }

    // ── #116: translation-register writes and the software TLB ──────────────

    const KERNEL_VA_116: u64 = 0xFFFF_FF80_0000_1000;
    const KERNEL_PA_116: u64 = 0x100_000;
    const TREE_A: u64 = 0x50_000;
    const TREE_B: u64 = 0x60_000;
    /// Mapped by both trees, to different pages: a hit from the wrong tree
    /// reads the wrong value.
    const SHARED_VA: u64 = 0x40_5000;
    /// Mapped by tree B only, in another direct-mapped TLB slot than
    /// `SHARED_VA`, so B's accesses do not evict A's entry.
    const B_ONLY_VA: u64 = 0x40_7000;
    const A_VALUE: u64 = 0xAAAA_0000_0000_AAAA;
    const B_VALUE: u64 = 0xBBBB_0000_0000_BBBB;
    const B_ONLY_VALUE: u64 = 0xB0B0_0000_0000_B0B0;
    /// A kernel data page (TTBR1) for stores, so that each tree's regime does
    /// what a running process does: load and store.
    const KERNEL_DATA_VA_116: u64 = KERNEL_VA_116 + 0x1000;

    /// An EL1 kernel at TTBR1 (`TCR_EL1.A1` = 1, so the ASID comes from TTBR1
    /// and stays put while TTBR0 changes, as with Linux) and two user trees for
    /// TTBR0. `program` is loaded at the kernel entry point.
    fn two_tree_el1_env(program: &[u32]) -> (Aarch64ArchState, HelmAddressSpace, FsState) {
        let (mut a64, mut sys_mem, fs, _, _) = make_fs_env();
        a64.pc = KERNEL_VA_116;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16) | (1 << 22);
        a64.ttbr1_el1 = 0x10_000 | (1 << 48);
        a64.ttbr0_el1 = TREE_A;
        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1 & !(0xFFFF << 48),
            0x11_000,
            0x12_000,
            KERNEL_VA_116,
            KERNEL_PA_116,
            AF,
        );
        map_l3_page(
            &mut sys_mem,
            TREE_A,
            0x51_000,
            0x52_000,
            SHARED_VA,
            0x200_000,
            AF,
        );
        map_l3_page(
            &mut sys_mem,
            TREE_B,
            0x61_000,
            0x62_000,
            SHARED_VA,
            0x300_000,
            AF,
        );
        map_l3_leaf(&mut sys_mem, 0x62_000, B_ONLY_VA, 0x380_000, AF);
        map_l3_leaf(&mut sys_mem, 0x12_000, KERNEL_DATA_VA_116, 0x110_000, AF);
        store_u64(&mut sys_mem, 0x200_000, A_VALUE);
        store_u64(&mut sys_mem, 0x300_000, B_VALUE);
        store_u64(&mut sys_mem, 0x380_000, B_ONLY_VALUE);
        a64.x[1] = SHARED_VA;
        a64.x[7] = B_ONLY_VA;
        a64.x[5] = TREE_B;
        a64.x[6] = TREE_A;
        a64.x[10] = KERNEL_DATA_VA_116;
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(KERNEL_PA_116 + idx as u64 * 4, &insn.to_le_bytes());
        }
        (a64, sys_mem, fs)
    }

    fn step_n(
        a64: &mut Aarch64ArchState,
        sys_mem: &mut HelmAddressSpace,
        fs: &mut FsState,
        n: usize,
    ) {
        let probes = CpuProbes::default();
        let plugins = HelmPluginRegistry::new();
        for _ in 0..n {
            assert!(step_fs(a64, sys_mem, fs, &probes, &plugins).is_ok());
        }
    }

    /// Issue #116: every `MSR` to a TTBR emptied the whole TLB, although the
    /// TLB key (table base + ASID) already keeps two trees' translations apart.
    /// Fiasco writes TTBR0_EL2 on every switch, so an idle guest re-walked its
    /// tables after every timer tick: 13.4% of host time in MMU walks.
    #[test]
    fn a_ttbr0_switch_and_back_keeps_the_first_trees_translations() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]   tree A: walks
            0xF900_0140, // STR X0, [X10]  kernel data, under tree A's regime
            0xD518_2005, // MSR TTBR0_EL1, X5
            0xF940_00E3, // LDR X3, [X7]   tree B, another TLB slot
            0xF900_0140, // STR X0, [X10]  under tree B's regime
            0xD518_2006, // MSR TTBR0_EL1, X6
            0xF940_0024, // LDR X4, [X1]   tree A again
        ]);
        step_n(&mut a64, &mut sys_mem, &mut fs, 6);
        let walks = fs.tlb.stats().stage1_walks;
        step_n(&mut a64, &mut sys_mem, &mut fs, 1);
        assert_eq!(a64.x[2], A_VALUE);
        assert_eq!(a64.x[3], B_ONLY_VALUE);
        assert_eq!(a64.x[4], A_VALUE);
        assert_eq!(
            fs.tlb.stats().stage1_walks,
            walks,
            "back on tree A, its fetch and load translations were walked again"
        );
    }

    /// Guard for #116: keeping translations across TTBR writes must never let
    /// one tree's entry answer for the other, whichever way the switch goes.
    #[test]
    fn ttbr0_el1_switches_never_translate_through_the_other_tree() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]   tree A
            0xD518_2005, // MSR TTBR0_EL1, X5
            0xF940_0023, // LDR X3, [X1]   tree B, same VA
            0xD518_2006, // MSR TTBR0_EL1, X6
            0xF940_0024, // LDR X4, [X1]   tree A, same VA
        ]);
        step_n(&mut a64, &mut sys_mem, &mut fs, 5);
        assert_eq!((a64.x[2], a64.x[3], a64.x[4]), (A_VALUE, B_VALUE, A_VALUE));
    }

    /// Guard for #116: tree A's entries outlive a switch to tree B only while
    /// its tables are watched, so B remapping a page in A's tables must still
    /// be seen back on A -- here A stored first, so its regime is watched.
    #[test]
    fn a_store_from_another_tree_into_a_watched_tree_reaches_it() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]   tree A
            0xF900_0140, // STR X0, [X10]  tree A's regime is now watched
            0xD518_2005, // MSR TTBR0_EL1, X5
            0xF900_0168, // STR X8, [X11]  through B, into A's L3 entry for SHARED_VA
            0xD518_2006, // MSR TTBR0_EL1, X6
            0xF940_0024, // LDR X4, [X1]   tree A: must see the remap
        ]);
        remap_tree_a_through_tree_b(&mut a64, &mut sys_mem);
        step_n(&mut a64, &mut sys_mem, &mut fs, 6);
        assert_eq!(a64.x[2], A_VALUE);
        assert_eq!(
            a64.x[4], B_ONLY_VALUE,
            "tree A kept a translation its tables no longer hold"
        );
    }

    /// Guard for #116: as above, but tree A never stored, so no tracked regime
    /// walks its tables and its entries must not outlive the switch.
    #[test]
    fn a_store_from_another_tree_into_an_unwatched_tree_reaches_it() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]   tree A, loads only
            0xD518_2005, // MSR TTBR0_EL1, X5
            0xF900_0168, // STR X8, [X11]  through B, into A's L3 entry for SHARED_VA
            0xD518_2006, // MSR TTBR0_EL1, X6
            0xF940_0024, // LDR X4, [X1]   tree A: must see the remap
        ]);
        remap_tree_a_through_tree_b(&mut a64, &mut sys_mem);
        step_n(&mut a64, &mut sys_mem, &mut fs, 5);
        assert_eq!(a64.x[2], A_VALUE);
        assert_eq!(
            a64.x[4], B_ONLY_VALUE,
            "tree A kept a translation its tables no longer hold"
        );
    }

    /// Guard for #116: a regime pushed out of the tracker by newer ones is no
    /// longer watched, so its entries must go with it. Tree A stores (watched),
    /// three more trees and tree B follow, B's arrival drops A from the
    /// tracker, and B then remaps a page of A's.
    #[test]
    fn a_tree_dropped_from_the_tracker_takes_its_translations_with_it() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]   tree A
            0xF900_0140, // STR X0, [X10]  tree A watched
            0xD518_200C, // MSR TTBR0_EL1, X12
            0xF900_0140, // STR X0, [X10]
            0xD518_200D, // MSR TTBR0_EL1, X13
            0xF900_0140, // STR X0, [X10]
            0xD518_200E, // MSR TTBR0_EL1, X14
            0xF900_0140, // STR X0, [X10]  tracker full: A, C, D, E
            0xD518_2005, // MSR TTBR0_EL1, X5
            0xF900_0168, // STR X8, [X11]  B pushes A out, then remaps A's page
            0xD518_2006, // MSR TTBR0_EL1, X6
            0xF940_0024, // LDR X4, [X1]   tree A: must see the remap
        ]);
        // Three more user trees with nothing mapped.
        (a64.x[12], a64.x[13], a64.x[14]) = (0x70_000, 0x71_000, 0x72_000);
        remap_tree_a_through_tree_b(&mut a64, &mut sys_mem);
        step_n(&mut a64, &mut sys_mem, &mut fs, 12);
        assert_eq!(a64.x[2], A_VALUE);
        assert_eq!(
            a64.x[4], B_ONLY_VALUE,
            "tree A kept a translation its tables no longer hold"
        );
    }

    /// Give tree B a writable window onto tree A's L3 table and set up X8/X11
    /// so `STR X8, [X11]` points A's `SHARED_VA` at `B_ONLY_VALUE`'s page.
    fn remap_tree_a_through_tree_b(a64: &mut Aarch64ArchState, sys_mem: &mut HelmAddressSpace) {
        let window_va = 0x40_9000u64; // another TLB slot again
        map_l3_leaf(sys_mem, 0x62_000, window_va, 0x52_000, AF);
        a64.x[11] = window_va + ((SHARED_VA >> 12) & 0x1FF) * 8;
        a64.x[8] = 0x380_000 | AF | 0x3;
    }

    /// Guard for #116: EL2 without VHE has no ASID, so its entries are told
    /// apart by table base alone. A TTBR0_EL2 switch must still reach the new
    /// tree and, back again, the old one.
    #[test]
    fn ttbr0_el2_switches_translate_through_the_current_tree() {
        let (mut a64, mut sys_mem, mut fs, _, _) = make_fs_env();
        let code_va = 0x7000_1000u64;
        a64.pc = code_va;
        a64.current_el = 2;
        a64.spsel = true;
        a64.sctlr_el2 = 1;
        a64.tcr_el2 = 25;
        a64.ttbr0_el2 = TREE_A;
        for (root, l2, l3, pa, value) in [
            (TREE_A, 0x51_000, 0x52_000, 0x200_000, A_VALUE),
            (TREE_B, 0x61_000, 0x62_000, 0x300_000, B_VALUE),
        ] {
            map_l3_page(&mut sys_mem, root, l2, l3, SHARED_VA, pa, AF);
            // Both trees map the code, as a hypervisor's would.
            map_l3_page(
                &mut sys_mem,
                root,
                l2 + 0x10_000,
                l3 + 0x10_000,
                code_va,
                KERNEL_PA_116,
                AF,
            );
            store_u64(&mut sys_mem, pa, value);
        }
        a64.x[1] = SHARED_VA;
        a64.x[5] = TREE_B;
        a64.x[6] = TREE_A;
        let program = [
            0xF940_0022u32, // LDR X2, [X1]
            0xD51C_2005,    // MSR TTBR0_EL2, X5
            0xF940_0023,    // LDR X3, [X1]
            0xD51C_2006,    // MSR TTBR0_EL2, X6
            0xF940_0024,    // LDR X4, [X1]
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(KERNEL_PA_116 + idx as u64 * 4, &insn.to_le_bytes());
        }
        step_n(&mut a64, &mut sys_mem, &mut fs, 5);
        assert_eq!((a64.x[2], a64.x[3], a64.x[4]), (A_VALUE, B_VALUE, A_VALUE));
    }

    /// Issue #116: a hypervisor restores a guest's SCTLR_EL1 and TCR_EL1 on
    /// every world switch, usually with the values they already hold. Such a
    /// write cannot change any translation, yet it emptied the TLB.
    #[test]
    fn rewriting_sctlr_and_tcr_with_their_values_keeps_the_tlb() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]
            0xD518_1008, // MSR SCTLR_EL1, X8
            0xD518_2049, // MSR TCR_EL1, X9
            0xF940_0024, // LDR X4, [X1]
        ]);
        a64.x[8] = a64.sctlr_el1;
        a64.x[9] = a64.tcr_el1;
        step_n(&mut a64, &mut sys_mem, &mut fs, 3);
        let walks = fs.tlb.stats().stage1_walks;
        step_n(&mut a64, &mut sys_mem, &mut fs, 1);
        assert_eq!(a64.x[4], A_VALUE);
        assert_eq!(
            fs.tlb.stats().stage1_walks,
            walks,
            "an unchanged write emptied the TLB"
        );
    }

    /// Guard for #116: TCR fields (T0SZ, granule, EPD, ...) are not part of the
    /// TLB key, so a TCR write that changes the value must still empty it.
    #[test]
    fn a_changed_tcr_still_empties_the_tlb() {
        let (mut a64, mut sys_mem, mut fs) = two_tree_el1_env(&[
            0xF940_0022, // LDR X2, [X1]
            0xD518_2049, // MSR TCR_EL1, X9
            0xF940_0024, // LDR X4, [X1]
        ]);
        // TBI0 changes the value without breaking either walk.
        a64.x[9] = a64.tcr_el1 | (1 << 37);
        step_n(&mut a64, &mut sys_mem, &mut fs, 2);
        let walks = fs.tlb.stats().stage1_walks;
        step_n(&mut a64, &mut sys_mem, &mut fs, 1);
        assert_eq!(a64.x[4], A_VALUE);
        assert!(
            fs.tlb.stats().stage1_walks > walks,
            "a changed TCR kept translations made under the old one"
        );
    }

    #[test]
    fn irq_delivered_when_unmasked() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.vbar_el1 = 0x1000;
        a64.pc = 0x2000;
        a64.daif = 0;

        fs.irq_pending = true;

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x1000 + 0x280);
        assert!(!fs.irq_pending);
    }

    // #68: step_aarch64_fs tested only PSTATE.I, so a guest that masked its IRQs
    // never took the hypervisor's physical IRQ.
    #[test]
    fn guest_with_irqs_masked_still_takes_the_hypervisors_irq_at_el2() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 1;
        a64.hcr_el2 = 1 << 4; // IMO
        a64.vbar_el1 = 0x1000;
        a64.vbar_el2 = 0x3000;
        a64.pc = 0x2000;
        a64.daif = 0x2;
        fs.irq_pending = true;

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 2);
        assert_eq!(a64.pc, 0x3000 + 0x480);
        assert!(!fs.irq_pending);
    }

    // Neighbouring case: an IRQ that targets EL1 stays held back by PSTATE.I.
    #[test]
    fn guest_irq_for_el1_stays_masked_by_pstate_i() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 1;
        a64.vbar_el1 = 0x1000;
        a64.pc = 0x2000;
        a64.daif = 0x2;
        fs.irq_pending = true;

        let _ = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(fs.irq_pending);
        assert_ne!(a64.pc, 0x1000 + 0x280);
    }

    /// An EL1 guest under a hypervisor with one pending Group 1 list register.
    fn guest_with_pending_virtual_irq(a64: &mut Aarch64ArchState) {
        a64.current_el = 1;
        a64.hcr_el2 = 1 << 4; // IMO
        a64.ich_hcr_el2 = 1; // EN
        a64.ich_vmcr_el2 = (1 << 1) | (0xF0 << 24); // VENG1, VPMR
        a64.ich_lr_el2[0] = (1 << 62) | (1 << 60) | (0xA0 << 48) | 27;
        a64.vbar_el1 = 0x1000;
        a64.vbar_el2 = 0x3000;
        a64.pc = 0x2000;
    }

    // #69: a pending list register never raised an IRQ, so a guest waiting for
    // its timer slept forever.
    #[test]
    fn pending_list_register_enters_el1_at_the_irq_vector() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        guest_with_pending_virtual_irq(&mut a64);
        a64.daif = 0;

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 1);
        assert_eq!(a64.pc, 0x1000 + 0x280);
        assert_eq!(a64.elr_el1, 0x2000);
    }

    // Neighbouring case: PSTATE.I holds the virtual IRQ back.
    #[test]
    fn masked_list_register_does_not_enter_the_irq_vector() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        guest_with_pending_virtual_irq(&mut a64);
        a64.daif = 0x2;
        sys_mem
            .ram
            .load_bytes(0x2000, &0xd503_201fu32.to_le_bytes()); // NOP

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x2004);
    }

    // #69: a guest's ICC_SGI1R_EL1 write went to the physical GIC. Under IMO it
    // traps to EL2, which emulates the SGI for the guest's other vCPUs.
    #[test]
    fn guest_sgi_write_traps_to_el2_at_the_msr() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 1;
        a64.hcr_el2 = 1 << 4; // IMO
        a64.vbar_el2 = 0x3000;
        a64.pc = 0x2000;
        a64.x[0] = 0x1_0001;
        sys_mem
            .ram
            .load_bytes(0x2000, &0xd518_cba0u32.to_le_bytes()); // MSR ICC_SGI1R_EL1, X0

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 2);
        assert_eq!(a64.pc, 0x3000 + 0x400);
        assert_eq!(a64.elr_el2, 0x2000);
        // EC 0x18, IL, Op0 = 3, Op2 = 5, Op1 = 0, CRn = 12, Rt = 0, CRm = 11, write.
        assert_eq!(a64.esr_el2, 0x623A_3016);
    }

    // #69: WFI ignored HCR_EL2.TWI, so a guest's idle loop stalled its vCPU
    // instead of letting the hypervisor schedule another.
    #[test]
    fn wfi_under_twi_traps_to_el2_at_the_wfi() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 1;
        a64.hcr_el2 = 1 << 13; // TWI
        a64.vbar_el2 = 0x3000;
        a64.pc = 0x2000;
        sys_mem
            .ram
            .load_bytes(0x2000, &0xd503_207fu32.to_le_bytes()); // WFI

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 2);
        assert_eq!(a64.elr_el2, 0x2000);
        assert_eq!(a64.esr_el2 >> 26, 0x01);
        // EC 0x01, IL, CV, COND = 0b1110 (always), TI = 0 (WFI).
        assert_eq!(a64.esr_el2, 0x07E0_0000);
    }

    // Neighbouring case: without TWI a WFI still idles the vCPU.
    #[test]
    fn wfi_without_twi_still_waits_for_an_interrupt() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 1;
        a64.vbar_el2 = 0x3000;
        a64.pc = 0x2000;
        sys_mem
            .ram
            .load_bytes(0x2000, &0xd503_207fu32.to_le_bytes()); // WFI

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(matches!(result, Err(HartException::WaitForInterrupt)));
        assert_eq!(a64.current_el, 1);
    }

    #[test]
    fn on_exception_callback_fires_for_irq_entry() {
        use helm_plugin::runtime::{ExceptionCause as PCause, ExceptionInfo};
        use std::sync::{Arc, Mutex};

        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.vbar_el1 = 0x1000;
        a64.pc = 0x2000;
        a64.daif = 0;
        fs.irq_pending = true;

        let captured: Arc<Mutex<Vec<(PCause, u8, u8, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cb = Arc::clone(&captured);
        plugins.on_exception(Box::new(move |info: &ExceptionInfo| {
            captured_cb.lock().unwrap().push((
                info.cause,
                info.from_el,
                info.target_el,
                info.vector_pc,
            ));
        }));

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());

        let events = captured.lock().unwrap().clone();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, PCause::Irq);
        assert_eq!(events[0].1, 1); // from_el
        assert_eq!(events[0].2, 1); // target_el (no HCR.IMO/SCR.IRQ -> EL1)
        assert_eq!(events[0].3, 0x1000 + 0x280); // VBAR_EL1 + IRQ_EL1_SP1
                                                 // The architecture event field has been drained.
        assert!(a64.pending_exception_event.is_none());
    }

    #[test]
    fn on_exception_callback_does_not_replay_stale_event() {
        use helm_plugin::runtime::ExceptionInfo;
        use std::sync::{Arc, Mutex};

        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.pc = 0x1000;

        // NOP at PC; no exception expected from this step.
        let nop: u32 = 0xD503201F;
        sys_mem.ram.load_bytes(0x1000, &nop.to_le_bytes());

        let count: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let count_cb = Arc::clone(&count);
        plugins.on_exception(Box::new(move |_info: &ExceptionInfo| {
            *count_cb.lock().unwrap() += 1;
        }));

        // Pre-load a stale event that a prior step might have left behind.
        a64.pending_exception_event = Some(helm_arch::aarch64::exception::ExceptionEvent {
            cause: helm_arch::aarch64::exception::ExceptionCause::Sync,
            from_el: 1,
            target_el: 2,
            vector_pc: 0,
            elr: 0,
            spsr: 0,
            esr: 0,
            far: 0,
        });

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());

        // Stale event was drained-and-fired exactly once; no new event.
        assert_eq!(*count.lock().unwrap(), 1);
        assert!(a64.pending_exception_event.is_none());

        // Run another NOP step — no further events should fire.
        sys_mem.ram.load_bytes(0x1004, &nop.to_le_bytes());
        let _ = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert_eq!(*count.lock().unwrap(), 1);
    }

    #[test]
    fn irq_suppressed_when_masked() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.vbar_el1 = 0x1000;
        a64.pc = 0x2000;
        a64.daif = 0x2; // IRQ masked

        fs.irq_pending = true;

        // Write a NOP instruction at PC
        let nop: u32 = 0xD503201F;
        sys_mem.ram.load_bytes(0x2000, &nop.to_le_bytes());

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x2004);
        assert!(fs.irq_pending);
    }

    #[test]
    fn fs_step_executes_nop() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.pc = 0x1000;

        let nop: u32 = 0xD503201F;
        sys_mem.ram.load_bytes(0x1000, &nop.to_le_bytes());

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x1004);
        assert_eq!(fs.tick, 1);
    }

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
    fn decode_cache_rechecks_raw_word_after_code_change() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.pc = 0x1000;

        let nop: u32 = 0xD503201F;
        sys_mem.ram.load_bytes(0x1000, &nop.to_le_bytes());
        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());

        a64.pc = 0x1000;
        let undef: u32 = 0;
        sys_mem.ram.load_bytes(0x1000, &undef.to_le_bytes());
        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(matches!(
            result,
            Err(HartException::IllegalInstruction { pc: 0x1000, raw: 0 })
        ));
    }

    #[test]
    fn fs_step_executes_eret_sequence() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.x[0] = 0xE11;
        a64.x[30] = 0x2000;

        let program = [
            0xD518_4000u32, // msr spsr_el1, x0
            0xD518_403Eu32, // msr elr_el1, x30
            0xD69F_03E0u32, // eret
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(0x1000 + (idx as u64 * 4), &insn.to_le_bytes());
        }

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.spsr_el1, 0xE11);

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.elr_el1, 0x2000);
        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x2000);
        // SPSR_EL1 = 0xE11: bits[3:2]=0b00 → EL0, bit[0]=1 → SPSel=1
        assert_eq!(a64.current_el, 0);
        assert!(a64.spsel);
    }

    #[test]
    fn fs_step_after_eret_fetches_from_user_ttbr0_mapping() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let user_va = 0x0000_0000_0000_4000u64;
        let user_pa = 0x120_000u64;

        a64.pc = kernel_va;
        a64.x[0] = 0xE11;
        a64.x[30] = user_va;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.ttbr0_el1 = 0x40_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            kernel_va,
            kernel_pa,
            1 << 10,
        );
        map_l3_page(
            &mut sys_mem,
            a64.ttbr0_el1,
            0x41_000,
            0x42_000,
            user_va,
            user_pa,
            (1 << 10) | (0b01 << 6),
        );

        let program = [
            0xD518_4000u32, // msr spsr_el1, x0
            0xD518_403Eu32, // msr elr_el1, x30
            0xD69F_03E0u32, // eret
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(kernel_pa + (idx as u64 * 4), &insn.to_le_bytes());
        }
        let nop: u32 = 0xD503_201F;
        sys_mem.ram.load_bytes(user_pa, &nop.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.current_el, 0);
        assert_eq!(a64.pc, user_va);

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.pc, user_va + 4);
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

    #[test]
    fn fs_step_after_eret_traps_on_user_uxn_fetch() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let user_va = 0x0000_0000_0000_4000u64;
        let user_pa = 0x120_000u64;

        a64.pc = kernel_va;
        a64.x[0] = 0xE11;
        a64.x[30] = user_va;
        a64.vbar_el1 = 0x80_000;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.ttbr0_el1 = 0x40_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            kernel_va,
            kernel_pa,
            1 << 10,
        );
        map_l3_page(
            &mut sys_mem,
            a64.ttbr0_el1,
            0x41_000,
            0x42_000,
            user_va,
            user_pa,
            (1 << 10) | (0b01 << 6) | (1u64 << 54),
        );

        let program = [
            0xD518_4000u32, // msr spsr_el1, x0
            0xD518_403Eu32, // msr elr_el1, x30
            0xD69F_03E0u32, // eret
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(kernel_pa + (idx as u64 * 4), &insn.to_le_bytes());
        }
        let nop: u32 = 0xD503_201F;
        sys_mem.ram.load_bytes(user_pa, &nop.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.current_el, 0);
        assert_eq!(a64.pc, user_va);

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.current_el, 1);
        assert_eq!(a64.pc, a64.vbar_el1 + SYNC_EL0_64);
        assert_eq!(a64.elr_el1, user_va);
        assert_eq!(a64.esr_el1 & 0xFC00_0000, EC_INSN_ABORT_EL0);
        assert_ne!(a64.esr_el1 & (1 << 25), 0);
    }

    #[test]
    fn fs_step_stage2_fetch_fault_traps_to_el2() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let guest_va = 0xFFFF_FF80_0000_1000u64;
        let guest_ipa = 0x20_0000u64;

        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = guest_va;
        a64.vbar_el2 = 0x80_000;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.hcr_el2 = 1;
        a64.vttbr_el2 = 0x40_000;
        a64.vtcr_el2 = 0;
        // The stage-1 tables themselves are read through stage 2 (#66).
        for table in [0x10_000u64, 0x11_000, 0x12_000] {
            map_stage2_l3_page(
                &mut sys_mem,
                a64.vttbr_el2,
                0x41_000,
                table,
                table,
                (1 << 10) | (0b11 << 6),
            );
        }

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            guest_va,
            guest_ipa,
            1 << 10,
        );

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.current_el, 2);
        assert_eq!(a64.pc, a64.vbar_el2 + SYNC_EL0_64);
        assert_eq!(a64.far_el2, guest_va);
        assert_eq!(a64.hpfar_el2, hpfar_from_ipa(guest_ipa));
        assert_eq!(a64.esr_el2 & 0xFC00_0000, EC_INSN_ABORT_EL0);
    }

    #[test]
    fn fs_low_va_stage2_fetch_fault_updates_user_fault_stats() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let guest_va = 0x0040_498cu64;

        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = guest_va;
        a64.vbar_el2 = 0x80_000;
        // Stage-1 disabled, stage-2 enabled: VA is used as IPA and the
        // missing stage-2 mapping should be tracked as a user-style fault.
        a64.sctlr_el1 = 0;
        a64.hcr_el2 = 1;
        a64.vttbr_el2 = 0x40_000;
        a64.vtcr_el2 = 0;

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(fs.user_stage2_insn_abort_events, 1);
        assert_eq!(fs.user_stage2_insn_abort_repeats, 0);

        // Repeating the exact same fault should count as a repeated signal.
        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = guest_va;
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(fs.user_stage2_insn_abort_events, 2);
        assert_eq!(fs.user_stage2_insn_abort_repeats, 1);
    }

    #[test]
    fn fs_step_stage2_data_fault_traps_to_el2() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let code_va = 0xFFFF_FF80_0000_1000u64;
        let code_ipa = 0x20_0000u64;
        let code_pa = 0x21_0000u64;
        let data_va = 0xFFFF_FF80_0000_5000u64;
        let data_ipa = 0x30_0000u64;

        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = code_va;
        a64.vbar_el2 = 0x80_000;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.hcr_el2 = 1;
        a64.vttbr_el2 = 0x40_000;
        a64.vtcr_el2 = 0;
        // The stage-1 tables themselves are read through stage 2 (#66).
        for table in [0x10_000u64, 0x11_000, 0x12_000] {
            map_stage2_l3_page(
                &mut sys_mem,
                a64.vttbr_el2,
                0x41_000,
                table,
                table,
                (1 << 10) | (0b11 << 6),
            );
        }
        a64.x[1] = data_va;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            code_va,
            code_ipa,
            1 << 10,
        );
        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            data_va,
            data_ipa,
            1 << 10,
        );
        map_stage2_l3_page(
            &mut sys_mem,
            a64.vttbr_el2,
            0x41_000,
            code_ipa,
            code_pa,
            (1 << 10) | (0b11 << 6),
        );

        let ldr_x0_x1: u32 = 0xF940_0020;
        sys_mem.ram.load_bytes(code_pa, &ldr_x0_x1.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.current_el, 2);
        assert_eq!(a64.pc, a64.vbar_el2 + SYNC_EL0_64);
        assert_eq!(a64.far_el2, data_va);
        assert_eq!(a64.hpfar_el2, hpfar_from_ipa(data_ipa));
        assert_eq!(a64.esr_el2 & 0xFC00_0000, EC_DATA_ABORT_EL0);
        // LDR X0, [X1]: IL, then ISV, SAS=3, SRT=0, SF (#67), then the DFSC.
        assert_eq!(a64.esr_el2 & 0x03FF_C000, 0x03C0_8000);
    }

    #[test]
    fn fs_at_s1e1r_ignores_stage2_and_reports_ipa() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let code_va = 0xFFFF_FF80_0000_1000u64;
        let code_ipa = 0x20_0000u64;
        let code_pa = 0x21_0000u64;
        let target_va = 0xFFFF_FF80_0000_5000u64;
        let target_ipa = 0x30_0000u64;
        let target_pa = 0x31_0000u64;

        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = code_va;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.hcr_el2 = 1;
        a64.vttbr_el2 = 0x40_000;
        a64.vtcr_el2 = 0;
        // The stage-1 tables themselves are read through stage 2 (#66).
        for table in [0x10_000u64, 0x11_000, 0x12_000] {
            map_stage2_l3_page(
                &mut sys_mem,
                a64.vttbr_el2,
                0x41_000,
                table,
                table,
                (1 << 10) | (0b11 << 6),
            );
        }
        a64.x[0] = target_va;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            code_va,
            code_ipa,
            1 << 10,
        );
        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            target_va,
            target_ipa,
            1 << 10,
        );
        map_stage2_l3_page(
            &mut sys_mem,
            a64.vttbr_el2,
            0x41_000,
            code_ipa,
            code_pa,
            (1 << 10) | (0b11 << 6),
        );
        map_stage2_l3_page(
            &mut sys_mem,
            a64.vttbr_el2,
            0x41_000,
            target_ipa,
            target_pa,
            (1 << 10) | (0b11 << 6),
        );

        let at_s1e1r_x0 = encode_sys(0, 1, 0, 7, 8, 0);
        sys_mem.ram.load_bytes(code_pa, &at_s1e1r_x0.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.par_el1, target_ipa & 0x0000_FFFF_FFFF_F000);
    }

    #[test]
    fn fs_at_s12e1r_reports_stage2_pa() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let code_va = 0xFFFF_FF80_0000_1000u64;
        let code_ipa = 0x20_0000u64;
        let code_pa = 0x21_0000u64;
        let target_va = 0xFFFF_FF80_0000_5000u64;
        let target_ipa = 0x30_0000u64;
        let target_pa = 0x31_0000u64;

        a64.current_el = 1;
        a64.spsel = true;
        a64.pc = code_va;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;
        a64.hcr_el2 = 1;
        a64.vttbr_el2 = 0x40_000;
        a64.vtcr_el2 = 0;
        // The stage-1 tables themselves are read through stage 2 (#66).
        for table in [0x10_000u64, 0x11_000, 0x12_000] {
            map_stage2_l3_page(
                &mut sys_mem,
                a64.vttbr_el2,
                0x41_000,
                table,
                table,
                (1 << 10) | (0b11 << 6),
            );
        }
        a64.x[0] = target_va;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            code_va,
            code_ipa,
            1 << 10,
        );
        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            target_va,
            target_ipa,
            1 << 10,
        );
        map_stage2_l3_page(
            &mut sys_mem,
            a64.vttbr_el2,
            0x41_000,
            code_ipa,
            code_pa,
            (1 << 10) | (0b11 << 6),
        );
        map_stage2_l3_page(
            &mut sys_mem,
            a64.vttbr_el2,
            0x41_000,
            target_ipa,
            target_pa,
            (1 << 10) | (0b11 << 6),
        );

        let at_s12e1r_x0 = encode_sys(0, 1, 0, 7, 8, 4);
        sys_mem.ram.load_bytes(code_pa, &at_s12e1r_x0.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.par_el1, target_pa & 0x0000_FFFF_FFFF_F000);
    }

    #[test]
    fn fs_step_dc_zva_on_linear_map_zeroes_guest_memory() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let zva_pa = 0x20_0000u64;
        let zva_va = ((!0u64) << 39).wrapping_add(zva_pa);

        a64.pc = kernel_va;
        a64.x[0] = zva_va;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            kernel_va,
            kernel_pa,
            1 << 10,
        );

        let dc_zva_x0: u32 = 0xD50B_7420;
        sys_mem.ram.load_bytes(kernel_pa, &dc_zva_x0.to_le_bytes());
        for i in 0..8u64 {
            sys_mem
                .ram
                .load_bytes(zva_pa + i * 8, &u64::MAX.to_le_bytes());
        }

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 1);
        assert_eq!(a64.pc, kernel_va + 4);
        for i in 0..8u64 {
            assert_eq!(
                sys_mem.read(zva_pa + i * 8, 8, AccessType::Load).unwrap(),
                0
            );
        }
    }

    #[test]
    fn fs_step_dc_zva_on_non_linear_unmapped_va_raises_data_abort() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let fault_va = 0x0000_0000_1234_5000u64;

        a64.pc = kernel_va;
        a64.x[0] = fault_va;
        a64.vbar_el1 = 0x80_000;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            0x11_000,
            0x12_000,
            kernel_va,
            kernel_pa,
            1 << 10,
        );

        let dc_zva_x0: u32 = 0xD50B_7420;
        sys_mem.ram.load_bytes(kernel_pa, &dc_zva_x0.to_le_bytes());

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());
        assert_eq!(a64.current_el, 1);
        assert_eq!(a64.pc, a64.vbar_el1 + SYNC_EL1_SP1);
        assert_eq!(a64.elr_el1, kernel_va);
        assert_eq!(a64.far_el1, fault_va);
        assert_eq!(a64.esr_el1 & 0xFC00_0000, EC_DATA_ABORT_EL1);
        assert_ne!(a64.esr_el1 & (1 << 25), 0);
    }

    #[test]
    fn fs_step_page_table_write_invalidates_stale_tlb_translation() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let target_va = 0xFFFF_FF80_0001_0000u64;
        let old_pa = 0x130_000u64;
        let new_pa = 0x140_000u64;
        let l2_table = 0x11_000u64;
        let l3_table = 0x12_000u64;
        let pte_alias_va = 0xFFFF_FF80_0000_8000u64;

        a64.pc = kernel_va;
        a64.x[1] = target_va;
        a64.x[2] = pte_alias_va + (((target_va >> 12) & 0x1FF) * 8);
        a64.x[0] = (new_pa & !0xFFF) | (1 << 10) | 0x3;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            l2_table,
            l3_table,
            kernel_va,
            kernel_pa,
            1 << 10,
        );
        map_l3_leaf(&mut sys_mem, l3_table, target_va, old_pa, 1 << 10);
        map_l3_leaf(&mut sys_mem, l3_table, pte_alias_va, l3_table, 1 << 10);

        let program = [
            0xF940_0023u32, // LDR X3, [X1]
            0xF900_0040u32, // STR X0, [X2]
            0xF940_0024u32, // LDR X4, [X1]
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(kernel_pa + (idx as u64 * 4), &insn.to_le_bytes());
        }
        sys_mem
            .ram
            .load_bytes(old_pa, &0x1111_2222_3333_4444u64.to_le_bytes());
        sys_mem
            .ram
            .load_bytes(new_pa, &0xAAAA_BBBB_CCCC_DDDDu64.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.x[3], 0x1111_2222_3333_4444);
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(
            sys_mem
                .read(
                    l3_table + (((target_va >> 12) & 0x1FF) * 8),
                    8,
                    AccessType::Load
                )
                .unwrap(),
            a64.x[0]
        );
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.x[4], 0xAAAA_BBBB_CCCC_DDDD);
    }

    #[test]
    fn fs_step_dc_zva_page_table_write_invalidates_stale_tlb_translation() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        let kernel_va = 0xFFFF_FF80_0000_1000u64;
        let kernel_pa = 0x100_000u64;
        let target_va = 0xFFFF_FF80_0001_0000u64;
        let old_pa = 0x130_000u64;
        let l2_table = 0x11_000u64;
        let l3_table = 0x12_000u64;
        let pte_alias_va = 0xFFFF_FF80_0000_8000u64;
        let pte_alias_addr = pte_alias_va + (((target_va >> 12) & 0x1FF) * 8);

        a64.pc = kernel_va;
        a64.vbar_el1 = 0x80_000;
        a64.x[1] = target_va;
        a64.x[2] = pte_alias_addr;
        a64.current_el = 1;
        a64.spsel = true;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr1_el1 = 0x10_000;

        map_l3_page(
            &mut sys_mem,
            a64.ttbr1_el1,
            l2_table,
            l3_table,
            kernel_va,
            kernel_pa,
            1 << 10,
        );
        map_l3_leaf(&mut sys_mem, l3_table, target_va, old_pa, 1 << 10);
        map_l3_leaf(&mut sys_mem, l3_table, pte_alias_va, l3_table, 1 << 10);

        let program = [
            0xF940_0023u32, // LDR X3, [X1]
            0xD50B_7422u32, // DC ZVA, X2
            0xF940_0024u32, // LDR X4, [X1]
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(kernel_pa + (idx as u64 * 4), &insn.to_le_bytes());
        }
        sys_mem
            .ram
            .load_bytes(old_pa, &0x1111_2222_3333_4444u64.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.x[3], 0x1111_2222_3333_4444);

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(
            sys_mem
                .read(
                    l3_table + ((((target_va >> 12) & 0x1FF) & !0x7) * 8),
                    8,
                    AccessType::Load
                )
                .unwrap(),
            0
        );

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.pc, a64.vbar_el1 + SYNC_EL1_SP1);
        assert_eq!(a64.elr_el1, kernel_va + 8);
        assert_eq!(a64.far_el1, target_va);
        assert_eq!(a64.esr_el1 & 0xFC00_0000, EC_DATA_ABORT_EL1);
        assert_eq!(a64.x[4], 0);
    }

    #[test]
    fn eret_decodes_and_executes_directly() {
        let insn = helm_arch::aarch64_decode(0xD69F_03E0, 0x1008).unwrap();
        assert_eq!(insn.opcode, Opcode::Eret);

        let mut a64 = Aarch64ArchState::new();
        a64.pc = 0x1008;
        a64.current_el = 1;
        a64.spsel = true;
        a64.elr_el1 = 0x2000;
        a64.spsr_el1 = 0xE11;

        let mut mem = FlatMem::new(0, 0);
        let result = helm_arch::aarch64_execute(&insn, &mut a64, &mut mem, None);
        assert!(result.is_ok());
        assert_eq!(a64.pc, 0x2000);
    }

    #[test]
    fn fs_step_ldr_pre_index_updates_base_once() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.x[1] = 0x2000;

        sys_mem
            .ram
            .load_bytes(0x1000, &0xF841_8C24u32.to_le_bytes()); // LDR X4, [X1, #24]!
        sys_mem
            .ram
            .load_bytes(0x2018, &0x1122_3344_5566_7788u64.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.x[4], 0x1122_3344_5566_7788);
        assert_eq!(
            a64.x[1], 0x2018,
            "pre-index writeback must add imm exactly once"
        );
        assert_eq!(a64.pc, 0x1004);
    }

    #[test]
    fn fs_step_ldr_pre_index_high_address_updates_base_once() {
        let mut a64 = Aarch64ArchState::new();
        a64.current_el = 0;
        a64.spsel = true;
        a64.sctlr_el1 = 0; // MMU disabled
        a64.pc = 0x1000;
        a64.x[1] = 0xA000_0200;

        let ram = FlatMem::new(0xA000_0000, 0x40_0000);
        let mut sys_mem = HelmAddressSpace::new(ram);
        let mut fs = FsState::new();
        let probes = CpuProbes::default();
        let plugins = HelmPluginRegistry::new();

        sys_mem
            .ram
            .load_bytes(0x1000, &0xF841_8C24u32.to_le_bytes()); // LDR X4, [X1, #24]!
        sys_mem
            .ram
            .load_bytes(0xA000_0218, &0x8877_6655_4433_2211u64.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert_eq!(a64.x[4], 0x8877_6655_4433_2211);
        assert_eq!(
            a64.x[1], 0xA000_0218,
            "high-address pre-index writeback must add imm exactly once"
        );
        assert_eq!(a64.pc, 0x1004);
    }

    #[test]
    fn fs_step_fires_plugin_fault_for_guest_brk() {
        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.vbar_el1 = 0x8000;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_fault = Arc::clone(&seen);
        plugins.on_fault(Box::new(move |info| {
            seen_fault
                .lock()
                .unwrap()
                .push((info.pc, info.raw, info.kind));
        }));

        let brk: u32 = 0xD421_0000;
        sys_mem.ram.load_bytes(0x1000, &brk.to_le_bytes());

        let result = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
        assert!(result.is_ok());

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, 0x1000);
        assert_eq!(seen[0].1, brk);
        assert_eq!(seen[0].2, helm_plugin::runtime::FaultKind::Breakpoint);
    }

    #[test]
    fn fs_step_fires_mem_callbacks_for_load_store() {
        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.x[2] = 0x4000;
        a64.x[0] = 0x1122_3344_5566_7788;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_mem = Arc::clone(&seen);
        plugins.on_mem_access(
            helm_plugin::runtime::MemFilter::All,
            Box::new(move |_vcpu, info| {
                seen_mem.lock().unwrap().push((
                    info.pc,
                    info.raw,
                    info.class,
                    info.vaddr,
                    info.size,
                    info.is_store,
                    info.is_atomic,
                ));
            }),
        );

        let program = [
            0xF9000040u32, // STR X0, [X2]
            0xF9400041u32, // LDR X1, [X2]
        ];
        for (idx, insn) in program.iter().enumerate() {
            sys_mem
                .ram
                .load_bytes(0x1000 + (idx as u64 * 4), &insn.to_le_bytes());
        }

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0],
            (
                0x1000,
                0xF900_0040,
                helm_plugin::runtime::InsnClass::Store,
                0x4000,
                8,
                true,
                false
            )
        );
        assert_eq!(
            seen[1],
            (
                0x1004,
                0xF940_0041,
                helm_plugin::runtime::InsnClass::Load,
                0x4000,
                8,
                false,
                false
            )
        );
        assert_eq!(a64.x[1], a64.x[0]);
    }

    #[test]
    fn fs_step_watchpoint_plugin_logs_real_guest_accesses() {
        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.x[2] = 0x4000;
        a64.x[0] = 0x1122_3344_5566_7788;

        let path = std::env::temp_dir().join("helm-watchpoint-fs-step.log");
        std::fs::remove_file(&path).ok();
        let uri = format!("file:{}", path.display());

        {
            let (sink, monitor) = DiagSink::open(&uri).unwrap();
            install_monitor(monitor);

            let mut plugin =
                helm_plugin::builtins::debug::Watchpoint::with_addr(0x4000, 8, false, None);
            plugin.install(
                &mut plugins,
                &HelmPluginArgs::parse("dump=atexit,window=8,log-limit=8"),
            );

            let program = [
                0xF9000040u32, // STR X0, [X2]
                0xF9400041u32, // LDR X1, [X2]
            ];
            for (idx, insn) in program.iter().enumerate() {
                sys_mem
                    .ram
                    .load_bytes(0x1000 + (idx as u64 * 4), &insn.to_le_bytes());
            }

            assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
            assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

            plugin.atexit();
            uninstall_monitor();
            drop(sink);
        }

        let file = std::fs::File::open(&path).unwrap();
        let lines: Vec<_> = std::io::BufReader::new(file)
            .lines()
            .map(|line| line.unwrap())
            .collect();
        assert!(
            lines.iter().any(|line| line.contains("watchpoint")),
            "watchpoint dump missing: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("reason=atexit") && line.contains("hits=2")),
            "watchpoint summary missing or wrong: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("va=0x0000000000004000")),
            "watchpoint access line missing expected VA: {lines:?}"
        );

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn fs_step_fires_insn_callbacks() {
        let (mut a64, mut sys_mem, mut fs, probes, mut plugins) = make_fs_env();
        a64.pc = 0x1000;
        a64.x[0] = 1;
        a64.x[1] = 2;
        a64.tpidrro_el0 = 0xfeed_cafe;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_insn = Arc::clone(&seen);
        plugins.on_insn_exec(Box::new(move |_vcpu, info| {
            seen_insn.lock().unwrap().push((
                info.pc,
                info.raw,
                info.class,
                info.opcode_name,
                info.context.clone(),
            ));
        }));

        let add_x2_x0_x1 = 0x8B01_0002u32; // ADD X2, X0, X1
        sys_mem.ram.load_bytes(0x1000, &add_x2_x0_x1.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, 0x1000);
        assert_eq!(seen[0].1, add_x2_x0_x1);
        assert_eq!(seen[0].2, helm_plugin::runtime::InsnClass::IntAlu);
        assert!(!seen[0].3.is_empty());
        assert!(matches!(
            seen[0].4,
            helm_plugin::runtime::ArchContext::Aarch64 {
                pc: 0x1004,
                current_el: 1,
                tpidrro_el0: 0xfeed_cafe,
                ..
            }
        ));
        assert_eq!(a64.x[2], 3);
    }

    #[test]
    fn timer_fires_when_conditions_met() {
        let mut a64 = Aarch64ArchState::new();
        let mut fs = FsState::new();
        fs.tick = 1000;

        a64.cntp_ctl_el0 = 1; // ENABLE=1, IMASK=0
        a64.cntp_cval_el0 = 500;

        let (p_fire, v_fire, h_fire) = check_timers(&mut a64, &mut fs);
        assert!(p_fire, "physical timer must fire");
        assert!(!v_fire, "virtual timer must not fire (disabled)");
        assert!(!h_fire, "hypervisor timer must not fire (disabled)");
        assert_eq!(a64.cntp_ctl_el0 & 4, 4, "ISTATUS must be set");
    }

    #[test]
    fn timer_suppressed_when_masked() {
        let mut a64 = Aarch64ArchState::new();
        let mut fs = FsState::new();
        fs.tick = 1000;

        a64.cntp_ctl_el0 = 3; // ENABLE=1, IMASK=1
        a64.cntp_cval_el0 = 500;

        let (p_fire, _, _) = check_timers(&mut a64, &mut fs);
        assert!(!p_fire, "masked timer must not fire");
        assert_eq!(
            a64.cntp_ctl_el0 & 4,
            4,
            "ISTATUS still set even when masked"
        );
    }

    #[test]
    fn tick_scale_applies_before_timer_irq_delivery_is_live() {
        let mut a64 = Aarch64ArchState::new();
        let mut fs = FsState::new();
        fs.tick_scale = 100;

        assert_eq!(effective_tick_step(&a64, &fs), 100);

        a64.cntp_ctl_el0 = 0b11; // enabled but masked
        assert_eq!(effective_tick_step(&a64, &fs), 100);
    }

    #[test]
    fn tick_scale_is_disabled_while_generic_timer_irq_is_live() {
        let mut a64 = Aarch64ArchState::new();
        let mut fs = FsState::new();
        fs.tick_scale = 100;

        a64.cntp_ctl_el0 = 0b01; // enabled, unmasked
        assert_eq!(effective_tick_step(&a64, &fs), 1);

        a64.cntp_ctl_el0 = 0;
        a64.cntv_ctl_el0 = 0b01; // enabled, unmasked
        assert_eq!(effective_tick_step(&a64, &fs), 1);

        a64.cntv_ctl_el0 = 0;
        a64.cnthp_ctl_el2 = 0b01; // enabled, unmasked
        assert_eq!(effective_tick_step(&a64, &fs), 1);
    }

    #[test]
    fn hypervisor_timer_fires_when_conditions_met() {
        let mut a64 = Aarch64ArchState::new();
        let mut fs = FsState::new();
        fs.tick = 1000;

        a64.cnthp_ctl_el2 = 1; // ENABLE=1, IMASK=0
        a64.cnthp_cval_el2 = 500;

        let (p_fire, v_fire, h_fire) = check_timers(&mut a64, &mut fs);
        assert!(!p_fire, "physical timer must not fire (disabled)");
        assert!(!v_fire, "virtual timer must not fire (disabled)");
        assert!(h_fire, "hypervisor timer must fire");
        assert_eq!(a64.cnthp_ctl_el2 & 4, 4, "ISTATUS must be set");
    }

    #[test]
    fn fp_simd_at_el0_traps_when_cptr_el2_tfp_set() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 0;
        a64.pc = 0x1000;
        a64.vbar_el2 = 0x2_0000;
        a64.cptr_el2 = 1 << 10; // TFP = 1

        // FADD D0, D1, D2  =>  0x1E622820
        let fadd = 0x1E62_2820u32;
        sys_mem.ram.load_bytes(0x1000, &fadd.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        // Must have trapped to EL2 at VBAR_EL2 + SYNC_EL0_64 (0x400)
        assert_eq!(a64.current_el, 2, "must trap to EL2");
        assert_eq!(a64.pc, 0x2_0000 + 0x400, "PC at sync vector from EL0");
        let ec = (a64.esr_el2 >> 26) & 0x3F;
        assert_eq!(ec, 0x07, "EC must be 0x07 (FP/SIMD trap)");
        assert_ne!(a64.esr_el2 & (1 << 25), 0, "IL must be 1");
    }

    #[test]
    fn fp_simd_at_el0_executes_when_cptr_el2_tfp_clear() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 0;
        a64.pc = 0x1000;
        a64.vbar_el2 = 0x2_0000;
        a64.cptr_el2 = 0; // TFP = 0 (FP/SIMD allowed)

        // FADD D0, D1, D2  =>  0x1E622820
        let fadd = 0x1E62_2820u32;
        sys_mem.ram.load_bytes(0x1000, &fadd.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        // Must remain at EL0, advancing PC
        assert_eq!(a64.current_el, 0, "must stay at EL0");
        assert_eq!(a64.pc, 0x1004, "PC must advance past FADD");
    }

    #[test]
    fn fp_simd_at_el2_not_trapped_despite_tfp() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 2;
        a64.pc = 0x1000;
        a64.cptr_el2 = 1 << 10; // TFP = 1

        // FADD D0, D1, D2  =>  0x1E622820
        let fadd = 0x1E62_2820u32;
        sys_mem.ram.load_bytes(0x1000, &fadd.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        // TFP only traps EL0/EL1 -> EL2; at EL2 itself, no trap
        assert_eq!(a64.current_el, 2, "must stay at EL2");
        assert_eq!(a64.pc, 0x1004, "PC must advance past FADD");
    }

    #[test]
    fn simd_ldp_at_el0_traps_when_cptr_el2_tfp_set() {
        let (mut a64, mut sys_mem, mut fs, probes, plugins) = make_fs_env();
        a64.current_el = 0;
        a64.pc = 0x1000;
        a64.x[1] = 0x2000;
        a64.vbar_el2 = 0x2_0000;
        a64.cptr_el2 = 1 << 10; // TFP = 1

        // LDP Q27, Q30, [X1, #0x20]  =>  0xAD41783B
        let ldp_q = 0xAD41_783Bu32;
        sys_mem.ram.load_bytes(0x1000, &ldp_q.to_le_bytes());

        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());

        assert_eq!(a64.current_el, 2, "must trap to EL2");
        assert_eq!(a64.pc, 0x2_0000 + 0x400, "PC at sync vector from EL0");
        let ec = (a64.esr_el2 >> 26) & 0x3F;
        assert_eq!(ec, 0x07, "EC must be 0x07 (FP/SIMD trap)");
    }
}
