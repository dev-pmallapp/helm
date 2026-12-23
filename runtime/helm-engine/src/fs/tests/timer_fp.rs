//! Generic-timer firing, tick scaling, and FP/SIMD trap tests.

use super::*;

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
