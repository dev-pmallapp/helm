//! Privileged EL2/EL3 exception-routing tests adapted from ../helm.git.

use super::harness::*;

const BASE: u64 = CODE_BASE;
const ERET: u32 = 0xD69F_03E0;

fn encode_hvc(imm16: u32) -> u32 {
    0xD400_0002 | ((imm16 & 0xFFFF) << 5)
}
fn encode_smc(imm16: u32) -> u32 {
    0xD400_0003 | ((imm16 & 0xFFFF) << 5)
}
fn encode_svc(imm16: u32) -> u32 {
    0xD400_0001 | ((imm16 & 0xFFFF) << 5)
}
fn encode_msr(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000 | (1 << 20) | (o0 << 19) | (op1 << 16) | (crn << 12) | (crm << 8) | (op2 << 5) | rt
}

#[test]
fn hvc_from_el1_takes_exception_to_el2() {
    let (mut c, mut m) = cpu_with_code(&[encode_hvc(0)]);
    c.current_el = 1;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.pc, 0x8_0000 + 0x400);
    assert_eq!(c.elr_el2, BASE + 4);
    assert_eq!(c.esr_el2 >> 26, 0x16);
}

#[test]
fn hvc_undefined_when_hcd_set() {
    let (mut c, mut m) = cpu_with_code(&[encode_hvc(0)]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 29;
    c.vbar_el1 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1);
    assert_eq!(c.esr_el1 >> 26, 0x00);
    assert_eq!(c.pc, 0x8_0000 + 0x200);
}

#[test]
fn smc_from_el1_takes_exception_to_el3() {
    let (mut c, mut m) = cpu_with_code(&[encode_smc(0)]);
    c.current_el = 1;
    c.vbar_el3 = 0xC_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 3);
    assert_eq!(c.pc, 0xC_0000 + 0x400);
    assert_eq!(c.elr_el3, BASE + 4);
    assert_eq!(c.esr_el3 >> 26, 0x17);
}

#[test]
fn smc_from_el1_traps_to_el2_when_tsc() {
    let (mut c, mut m) = cpu_with_code(&[encode_smc(0)]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 19;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.pc, 0x8_0000 + 0x400);
    assert_eq!(c.esr_el2 >> 26, 0x17);
}

#[test]
fn smc_undefined_when_smd_set() {
    let (mut c, mut m) = cpu_with_code(&[encode_smc(0)]);
    c.current_el = 1;
    c.scr_el3 = 1 << 7;
    c.vbar_el1 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1);
    assert_eq!(c.esr_el1 >> 26, 0x00);
    assert_eq!(c.pc, 0x8_0000 + 0x200);
}

#[test]
fn eret_from_el3_to_el1() {
    let (mut c, mut m) = cpu_with_code(&[ERET]);
    c.current_el = 3;
    c.elr_el3 = 0x10_0000;
    c.spsr_el3 = (1 << 2) | 1;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1);
    assert!(c.spsel);
    assert_eq!(c.pc, 0x10_0000);
}

#[test]
fn eret_from_el2_to_el1() {
    let (mut c, mut m) = cpu_with_code(&[ERET]);
    c.current_el = 2;
    c.elr_el2 = 0x20_0000;
    c.spsr_el2 = (1 << 2) | 1;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1);
    assert_eq!(c.pc, 0x20_0000);
}

#[test]
fn vhe_redirects_sctlr_el1_to_sctlr_el2() {
    let insn = encode_msr(0, 3, 0, 1, 0, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 2;
    c.hcr_el2 = 1u64 << 34;
    c.x[0] = 0xDEAD_BEEF;

    step(&mut c, &mut m).unwrap();

    assert_ne!(c.sctlr_el1, 0xDEAD_BEEF);
    assert_eq!(c.sctlr_el2, 0xDEAD_BEEF);
}

#[test]
fn tvm_traps_sctlr_el1_write_to_el2() {
    let insn = encode_msr(0, 3, 0, 1, 0, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 26;
    c.vbar_el2 = 0x8_0000;
    c.x[0] = 0x1234_5678;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.esr_el2 >> 26, 0x18);
    assert_eq!(c.sctlr_el1, 0x0000_0800);
}

// HCR_EL2.TVM traps EL1 *writes* of the virtual-memory control registers and
// HCR_EL2.TRVM traps the *reads*. should_tvm_trap() looked only at TVM and had
// no notion of direction, so TVM also trapped reads, and the register set was
// missing AFSR0_EL1/AFSR1_EL1. Issue #95.
#[test]
fn tvm_does_not_trap_el1_read_of_sctlr_el1() {
    let insn = encode_mrs(0, 3, 0, 1, 0, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 26; // TVM only
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1, "an EL1 read is not trapped by TVM");
    assert_eq!(c.pc, BASE + 4, "the MRS retired and execution moved on");
}

#[test]
fn tvm_traps_el1_write_of_afsr0_el1() {
    let insn = encode_msr(0, 3, 0, 5, 1, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 26;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.esr_el2 >> 26, 0x18);
}

#[test]
fn trvm_traps_el1_read_of_sctlr_el1() {
    let insn = encode_mrs(0, 3, 0, 1, 0, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 30; // TRVM only
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.esr_el2 >> 26, 0x18);
}

#[test]
fn trvm_does_not_trap_el1_write_of_sctlr_el1() {
    let insn = encode_msr(0, 3, 0, 1, 0, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 1;
    c.hcr_el2 = 1 << 30; // TRVM only
    c.vbar_el2 = 0x8_0000;
    c.x[0] = 0x1234_5678;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 1, "an EL1 write is not trapped by TRVM");
}

#[test]
fn svc_el0_routes_to_el2_with_tge() {
    let (mut c, mut m) = cpu_with_code(&[encode_svc(0)]);
    c.current_el = 0;
    c.spsel = false;
    c.hcr_el2 = 1 << 27;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.pc, 0x8_0000 + 0x400);
    assert_eq!(c.esr_el2 >> 26, 0x15);
}

#[test]
fn el3_exception_entry_saves_full_state() {
    let (mut c, mut m) = cpu_with_code(&[encode_smc(0)]);
    c.current_el = 2;
    c.spsel = true;
    c.daif = 0x8;
    c.nzcv = 0x6000_0000;
    c.vbar_el3 = 0xC_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 3);
    let spsr = c.spsr_el3;
    assert_eq!(spsr & 0xF000_0000, 0x6000_0000);
    assert_eq!(spsr & 0x3C0, 0x200);
    assert_eq!((spsr >> 2) & 3, 2);
    assert_eq!(spsr & 1, 1);
    assert_eq!(c.daif, 0xF);
    assert!(c.spsel);
}

#[test]
fn smc_from_el2_routes_to_el3() {
    let (mut c, mut m) = cpu_with_code(&[encode_smc(0)]);
    c.current_el = 2;
    c.spsel = true;
    c.vbar_el3 = 0xC_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 3);
    assert_eq!(c.pc, 0xC_0000 + 0x400);
    assert_eq!(c.esr_el3 >> 26, 0x17);
}

#[test]
fn eret_from_el3_to_el2() {
    let (mut c, mut m) = cpu_with_code(&[ERET]);
    c.current_el = 3;
    c.elr_el3 = 0x30_0000;
    c.spsr_el3 = (2 << 2) | 1;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert!(c.spsel);
    assert_eq!(c.pc, 0x30_0000);
}

fn encode_mrs(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (1 << 21)
        | (1 << 20)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}

#[test]
fn vhe_redirects_esr_el1_read_to_esr_el2() {
    // MRS X0, ESR_EL1 (3, 0, 5, 2, 0)
    let insn = encode_mrs(0, 1, 0, 5, 2, 0);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 2;
    c.hcr_el2 = 1u64 << 34; // E2H
    c.esr_el1 = 0xAAAA_BBBB;
    c.esr_el2 = 0xDEAD_BEEF;

    step(&mut c, &mut m).unwrap();

    // With VHE, ESR_EL1 read should return ESR_EL2 value
    assert_eq!(c.x[0], 0xDEAD_BEEF);
}

#[test]
fn vhe_redirects_cpacr_el1_write_to_cptr_el2() {
    // MSR CPACR_EL1, X0 (3, 0, 1, 0, 2)
    let insn = encode_msr(0, 3, 0, 1, 0, 2);
    let (mut c, mut m) = cpu_with_code(&[insn]);
    c.current_el = 2;
    c.hcr_el2 = 1u64 << 34; // E2H
    c.cpacr_el1 = 0; // clear default
    c.cptr_el2 = 0;
    c.x[0] = 0x0030_0000; // FPEN=3

    step(&mut c, &mut m).unwrap();

    // With VHE, CPACR_EL1 write should go to CPTR_EL2
    assert_eq!(c.cptr_el2, 0x0030_0000);
    // cpacr_el1 should remain untouched
    assert_eq!(c.cpacr_el1, 0);
}

// #57: with `psci_via_engine` set, every HVC/SMC used to be returned as a PSCI
// firmware call before any EL2 routing, so a hypervisor's EL1 guest could never
// reach EL2. A call that EL2 traps belongs to the hypervisor, not the firmware.
#[test]
fn hvc_from_el1_reaches_el2_when_psci_via_engine() {
    let (mut c, mut m) = cpu_with_code(&[0xd400_0002]);
    c.current_el = 1;
    c.psci_via_engine = true;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.pc, 0x8_0000 + 0x400);
    assert_eq!(c.elr_el2, BASE + 4);
    assert_eq!(c.esr_el2, 0x5a00_0000);
}

#[test]
fn smc_from_el1_reaches_el2_when_psci_via_engine_and_tsc() {
    let (mut c, mut m) = cpu_with_code(&[0xd400_0003]);
    c.current_el = 1;
    c.psci_via_engine = true;
    c.hcr_el2 = 1 << 19;
    c.vbar_el2 = 0x8_0000;

    step(&mut c, &mut m).unwrap();

    assert_eq!(c.current_el, 2);
    assert_eq!(c.pc, 0x8_0000 + 0x400);
    assert_eq!(c.esr_el2, 0x5e00_0000);
}

// Neighbouring cases: no EL2 to take the call, so PSCI still gets it.
#[test]
fn hvc_from_el1_without_el2_vectors_is_still_a_psci_call() {
    let (mut c, mut m) = cpu_with_code(&[0xd400_0002]);
    c.current_el = 1;
    c.psci_via_engine = true;
    c.vbar_el2 = 0;

    let r = step(&mut c, &mut m);

    assert!(
        matches!(r, Err(helm_core::HartException::PsciCall { .. })),
        "{r:?}"
    );
}

#[test]
fn smc_from_el1_without_tsc_is_still_a_psci_call() {
    let (mut c, mut m) = cpu_with_code(&[0xd400_0003]);
    c.current_el = 1;
    c.psci_via_engine = true;
    c.vbar_el2 = 0x8_0000;

    let r = step(&mut c, &mut m);

    assert!(
        matches!(r, Err(helm_core::HartException::PsciCall { .. })),
        "{r:?}"
    );
}

// #67: a stage-2 data abort reported only DFSC and WnR. Without ISV and the
// register fields a hypervisor cannot emulate MMIO, so uvmm killed its guest on
// the first GIC distributor read.
#[test]
fn stage2_data_abort_syndrome_describes_single_register_accesses() {
    use crate::aarch64::exception::stage2_data_abort_isv as isv;
    assert_eq!(isv(0xb940_0000), 0x0180_0000); // LDR W0, [X0]
    assert_eq!(isv(0xf900_0c25), 0x01c5_8000); // STR X5, [X1, #0x18]
    assert_eq!(isv(0x3940_0022), 0x0102_0000); // LDRB W2, [X1]
    assert_eq!(isv(0x88df_fc02), 0x0182_4000); // LDAR W2, [X0]
    assert_eq!(isv(0xb980_0023), 0x01a3_8000); // LDRSW X3, [X1]
    assert_eq!(isv(0x7863_6841), 0x0141_0000); // LDRH W1, [X2, X3]
    assert_eq!(isv(0xb900_001f), 0x019f_0000); // STR WZR, [X0]
}

// Neighbouring cases: forms the architecture gives no valid syndrome.
#[test]
fn stage2_data_abort_syndrome_is_invalid_for_pairs_writeback_and_exclusives() {
    use crate::aarch64::exception::stage2_data_abort_isv as isv;
    assert_eq!(isv(0xa940_0400), 0); // LDP X0, X1, [X0]
    assert_eq!(isv(0xb840_4420), 0); // LDR W0, [X1], #4
    assert_eq!(isv(0xb840_4c20), 0); // LDR W0, [X1, #4]!
    assert_eq!(isv(0x885f_7c20), 0); // LDXR W0, [X1]
    assert_eq!(isv(0xb820_0041), 0); // LDADD W0, W1, [X2]
    assert_eq!(isv(0x3dc0_0020), 0); // LDR Q0, [X1]
}
