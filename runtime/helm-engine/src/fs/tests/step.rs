//! `step_aarch64_fs` end-to-end tests: IRQ/exception delivery, stage-2
//! faults, plugin callbacks, timers, FP/SIMD traps.

use super::*;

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
