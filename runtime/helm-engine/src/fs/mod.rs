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
use helm_arch::aarch64::mmu::{self, MmuAccess, MmuConfig, Tlb};
use helm_arch::aarch64::vgic::{self};
use helm_arch::aarch64_execute;
use helm_core::{AccessType, HartException, MemInterface};
use helm_devices::MessageInterruptEmitter;
use helm_diag::sim_warn;
use helm_plugin::HelmPluginRegistry;
use helm_probe::{probe, BranchEvent, CpuFaultEvent, CpuProbes, CpuStepEvent, MemAccessEvent};
use helm_timing::TimingModel;

use crate::aarch64_decode_cache::{Aarch64DecodeCache, DecodedAarch64Insn};
use crate::address_space::HelmAddressSpace;
use helm_hw_intc::GicV3SharedState;
use std::sync::{Arc, Mutex};

mod diag;
#[cfg(feature = "jit")]
mod jit_mem;
mod page_table_tracker;
mod sysreg;
#[cfg(test)]
mod tests;
mod translating_mem;

use diag::*;
#[cfg(feature = "jit")]
pub(crate) use jit_mem::*;
use page_table_tracker::*;
use sysreg::*;
use translating_mem::*;

/// FS-mode CPU state (per-core).
pub struct FsState {
    /// Whether an external IRQ is pending (set by GIC irq_line AtomicBool).
    pub irq_pending: bool,
    /// The VIRQ output of this core's GICv2 virtual CPU interface, when the
    /// board has one. Sampled into `Aarch64ArchState::gic_virq` before each
    /// step, like `irq_pending` (#128).
    pub gic_virq_line: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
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
    /// Instruction-fetch translations FS dispatches already made, valid under
    /// the same `jit_tlb_key` as `jit_tlb` and cleared with it (#116).
    #[cfg(feature = "jit")]
    pub(crate) jit_fetch: JitFetchCache,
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
    /// Copy this core's GICv2 VIRQ line into the PE's virtual IRQ input. A
    /// board without a GICv2 virtual interface leaves the input alone.
    #[inline]
    pub(crate) fn sample_gic_virq(&self, a64: &mut Aarch64ArchState) {
        if let Some(line) = &self.gic_virq_line {
            a64.gic_virq = line.load(std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Create a new FS state.
    pub fn new() -> Self {
        Self {
            irq_pending: false,
            gic_virq_line: None,
            wfi_idle: false,
            tick: 0,
            tick_scale: 1,
            tlb: Tlb::new(),
            decode_cache: Aarch64DecodeCache::new(),
            #[cfg(feature = "jit")]
            jit_tlb: helm_jit::helpers::JitFsTlb::new(),
            #[cfg(feature = "jit")]
            jit_tlb_key: None,
            #[cfg(feature = "jit")]
            jit_fetch: JitFetchCache::new(),
            page_table_tracker: PageTableTracker::default(),
            timing_mem_model: crate::TimingMemModel::new(crate::TimingMemModelConfig::default()),
            user_stage2_insn_abort_events: 0,
            user_stage2_insn_abort_repeats: 0,
        }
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
            // other source of a full flush is an MSR to a translation register
            // (SCTLR/TCR/TTBR/VTTBR), which a hypervisor does on every switch;
            // that only selects another regime, which the tracker keys its
            // kept regimes by, so they stay (#112). Only a TLBI sets
            // `tlb_flush_broadcast`, and the engine clears it after the step.
            if a64.tlb_flush_broadcast {
                fs.page_table_tracker.clear();
            }
        }
        a64.tlb_flush_pending = false;
    }

    // 7. Advance tick counter.
    fs.tick += effective_tick_step(a64, fs);

    // 8. Update virtual counter (used by MRS CNTVCT_EL0)
    a64.cntvct_el0 = fs.tick;

    // 9. Drain any exception event captured during this step.
    drain_pending_exception_event(a64, plugins, vcpu_idx);

    Ok(())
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
