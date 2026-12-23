//! Diagnostics for FS mode: rate-limited abort logging, stage-2 walk traces,
//! and plugin exception-event draining.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::mmu::MmuFault;
use helm_core::{AccessType, MemInterface};
use helm_diag::sim_warn;
use helm_plugin::HelmPluginRegistry;

use crate::address_space::HelmAddressSpace;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use super::*;

// Low-address faults are almost always a real bug in the simulator rather than
// a recoverable guest condition. Log only a few to keep boot output usable.
pub(super) static LOW_ADDR_ABORT_LOG_BUDGET: AtomicU32 = AtomicU32::new(32);
pub(super) static USER_INSN_ABORT_LOG_BUDGET: AtomicU32 = AtomicU32::new(8);
pub(super) static USER_INSN_ABORT_REPEAT_TRACKER: OnceLock<Mutex<HashMap<(u64, u64, u64), u8>>> =
    OnceLock::new();

#[derive(Clone, Copy)]
pub(super) struct Stage2TraceStep {
    level: u8,
    desc_addr: u64,
    desc: u64,
}

pub(super) fn maybe_log_low_addr_abort(
    kind: &str,
    pc: u64,
    raw: u32,
    addr: u64,
    a64: &Aarch64ArchState,
) {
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

pub(super) fn stage2_trace_steps(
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

pub(super) fn stage2_trace_steps_from_level(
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

pub(super) fn maybe_log_user_insn_abort(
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

pub(super) fn aarch64_plugin_context(a64: &Aarch64ArchState) -> helm_plugin::runtime::ArchContext {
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
pub(super) fn drain_pending_exception_event(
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

pub(super) fn estimate_kernel_linear_map_pa(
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
