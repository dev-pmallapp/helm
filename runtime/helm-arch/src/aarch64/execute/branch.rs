//! AArch64 execute — branch group.
#![allow(unused_imports, unused_variables)]
use super::helpers::*;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::exception;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::{AccessType, HartException, MemFault, MemInterface};
#[allow(unused_imports)]
use helm_diag::{sim_stub, sim_warn};
use helm_probe::{probe, BranchEvent, BranchKind, CpuProbes};

const HCR_HCD: u64 = 1 << 29;
const HCR_TWI: u64 = 1 << 13;
const HCR_TWE: u64 = 1 << 14;
const HCR_E2H: u64 = 1 << 34;
const SCTLR_NTWE: u64 = 1 << 18; // SCTLR_ELx.nTWE: WFE at EL0 is not trapped when set
const HCR_TSC: u64 = 1 << 19;
const HCR_TGE: u64 = 1 << 27;
const SCR_SMD: u64 = 1 << 7; // SCR_EL3.SMD (bit[7]): disable SMC at EL1/EL2
const SCR_HCE: u64 = 1 << 8; // SCR_EL3.HCE (bit[8]): HVC enable
const SCR_TWI: u64 = 1 << 12; // SCR_EL3.TWI (bit[12]): trap WFI to EL3
const SCR_TWE: u64 = 1 << 13; // SCR_EL3.TWE (bit[13]): trap WFE to EL3

// EC value for WFI/WFE/WFx traps (ARM DDI 0487, EC = 0x01).
const EC_WFX_TRAP: u32 = 0x01 << 26;

/// Classify an opcode into a [`BranchKind`] for probe events.
fn branch_kind(op: Opcode) -> BranchKind {
    match op {
        Opcode::B => BranchKind::DirectUncond,
        Opcode::BCond | Opcode::Cbz | Opcode::Cbnz | Opcode::Tbz | Opcode::Tbnz => {
            BranchKind::DirectCond
        }
        Opcode::Bl => BranchKind::Call,
        Opcode::Br | Opcode::BrAut | Opcode::BrAutZ => BranchKind::IndirectJump,
        Opcode::Blr | Opcode::BlrAut | Opcode::BlrAutZ => BranchKind::IndirectCall,
        Opcode::Ret | Opcode::RetAut => BranchKind::Return,
        Opcode::Eret | Opcode::EretAut => BranchKind::Return,
        _ => BranchKind::DirectUncond,
    }
}

#[allow(clippy::too_many_lines)]
pub fn exec_branch(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    mem: &mut impl MemInterface,
    probes: Option<&CpuProbes>,
) -> Result<bool, HartException> {
    use Opcode::*;
    let mut pc_written = false;
    match insn.opcode {
        // ── Branches ────────────────────────────────────────────────────────
        B => {
            a.pc = a.pc.wrapping_add(insn.imm as u64);
            pc_written = true;
        }
        Bl => {
            a.write_x(30, a.pc.wrapping_add(4)); // LR = PC+4
            a.pc = a.pc.wrapping_add(insn.imm as u64);
            pc_written = true;
        }
        Br => {
            a.pc = a.read_x(insn.rn);
            pc_written = true;
        }
        Blr => {
            a.write_x(30, a.pc.wrapping_add(4));
            a.pc = a.read_x(insn.rn);
            pc_written = true;
        }
        Ret => {
            a.pc = a.read_x(insn.rn); // default rn=30 (LR)
            pc_written = true;
        }
        BCond => {
            if a.eval_cond(insn.cond) {
                a.pc = a.pc.wrapping_add(insn.imm as u64);
                pc_written = true;
            }
        }
        Cbz => {
            let val = if insn.sf {
                a.read_x(insn.rd)
            } else {
                a.read_x(insn.rd) & 0xFFFF_FFFF
            };
            if val == 0 {
                a.pc = a.pc.wrapping_add(insn.imm as u64);
                pc_written = true;
            }
        }
        Cbnz => {
            let val = if insn.sf {
                a.read_x(insn.rd)
            } else {
                a.read_x(insn.rd) & 0xFFFF_FFFF
            };
            if val != 0 {
                a.pc = a.pc.wrapping_add(insn.imm as u64);
                pc_written = true;
            }
        }
        Tbz => {
            if a.read_x(insn.rn) & (1 << insn.imm2) == 0 {
                a.pc = a.pc.wrapping_add(insn.imm as u64);
                pc_written = true;
            }
        }
        Tbnz => {
            if a.read_x(insn.rn) & (1 << insn.imm2) != 0 {
                a.pc = a.pc.wrapping_add(insn.imm as u64);
                pc_written = true;
            }
        }

        // ── System / SVC ─────────────────────────────────────────────────────
        Svc => {
            if a.current_el >= 1 {
                let syndrome = exception::EC_SVC_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                let target_el = exception::route_sync_exception(a, exception::EC_SVC_A64);
                exception::exception_entry(a, target_el, syndrome, 0);
                pc_written = true;
            } else if (a.hcr_el2 & HCR_TGE) != 0
                || a.vbar_el1 != 0
                || a.vbar_el2 != 0
                || a.vbar_el3 != 0
            {
                let syndrome = exception::EC_SVC_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                let target_el = exception::route_sync_exception(a, exception::EC_SVC_A64);
                exception::exception_entry(a, target_el, syndrome, 0);
                pc_written = true;
            } else {
                // SE mode: raise EnvironmentCall for syscall handler.
                return Err(HartException::EnvironmentCall {
                    pc: a.pc,
                    nr: a.x[8], // AArch64 Linux: syscall nr in X8
                });
            }
        }
        Brk => {
            if a.current_el >= 1 {
                let syndrome = exception::EC_BRK_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                exception::exception_entry(
                    a,
                    exception::route_sync_exception(a, exception::EC_BRK_A64),
                    syndrome,
                    0,
                );
                pc_written = true;
            } else {
                // SE mode: stop simulation
                return Err(HartException::Breakpoint { pc: a.pc });
            }
        }
        Nop | Sev | Sevl | Bti | Esb | Sb => { /* no-op system hints */ }
        Wfe => {
            // Trap priority (ARM DDI 0487, WFE): SCTLR_ELx.nTWE at EL0, then
            // HCR_EL2.TWE, then SCR_EL3.TWE. TI (ISS[1:0]) = 0b01 for WFE.
            let iss = (1 << 24) | (0b1110 << 20) | 0b01;
            let e2h_tge = a.hcr_el2 & (HCR_E2H | HCR_TGE) == (HCR_E2H | HCR_TGE);
            if a.current_el == 0 {
                let (sctlr, el, vbar) = if e2h_tge {
                    (a.sctlr_el2, 2, a.vbar_el2)
                } else {
                    (a.sctlr_el1, 1, a.vbar_el1)
                };
                if sctlr & SCTLR_NTWE == 0 && vbar != 0 {
                    exception::exception_entry(a, el, EC_WFX_TRAP | (1 << 25) | iss, 0);
                    return Ok(true);
                }
            }
            if (a.hcr_el2 & HCR_TWE) != 0 && a.current_el < 2 && a.vbar_el2 != 0 {
                exception::exception_entry(a, 2, EC_WFX_TRAP | (1 << 25) | iss, 0);
                return Ok(true);
            }
            if (a.scr_el3 & SCR_TWE) != 0 && a.current_el < 3 && a.vbar_el3 != 0 {
                exception::exception_entry(a, 3, EC_WFX_TRAP | (1 << 25) | iss, 0);
                return Ok(true);
            }
            // No trap: complete at once. The architecture allows a spurious
            // wakeup, and sleeping here would strand cores waiting on SEV.
        }
        Wfi => {
            // SCR_EL3.TWI (bit[12]): trap WFI to EL3 when EL < 3.
            if (a.scr_el3 & SCR_TWI) != 0 && a.current_el < 3 && a.vbar_el3 != 0 {
                // EC = 0x01 (WFx trap), ISS bit[0] = 0 → WFI
                exception::exception_entry(a, 3, EC_WFX_TRAP | (1 << 25) | 0, 0);
                return Ok(true);
            }
            // HCR_EL2.TWI (bit[13]): trap WFI at EL1/EL0 to EL2.
            if (a.hcr_el2 & HCR_TWI) != 0 && a.current_el < 2 && a.vbar_el2 != 0 {
                // CV=1, COND=0b1110 (always), TI=0 (WFI)
                let iss = (1 << 24) | (0b1110 << 20);
                exception::exception_entry(a, 2, EC_WFX_TRAP | (1 << 25) | iss, 0);
                return Ok(true);
            }
            if a.current_el >= 1 {
                return Err(HartException::WaitForInterrupt);
            }
            // SE mode, no trap: no-op
        }
        Dmb | Dsb | Isb => { /* memory barriers -- no-op in single-threaded mode */ }
        Eret => {
            use crate::aarch64::exception::exception_return;
            exception_return(a);
            pc_written = true;
        }
        Hvc | Smc => {
            // A call that EL2 traps belongs to the hypervisor, not the PSCI firmware.
            let el2_takes_call = a.current_el == 1
                && a.vbar_el2 != 0
                && (insn.opcode == Hvc || (a.hcr_el2 & HCR_TSC) != 0);
            if a.psci_via_engine && !el2_takes_call {
                return Err(HartException::PsciCall {
                    conduit: if insn.opcode == Hvc { "hvc" } else { "smc" },
                    function: a.x[0] as u32,
                    arg1: a.x[1],
                    arg2: a.x[2],
                    arg3: a.x[3],
                });
            }
            // SCR_EL3.HCE (bit[8]): when 0 and EL3 is present (vbar_el3 set),
            // HVC at EL1 is UNDEFINED (ARM DDI 0487 D1.8.3).
            if insn.opcode == Hvc
                && a.current_el == 1
                && a.vbar_el3 != 0
                && (a.scr_el3 & SCR_HCE) == 0
            {
                exception::exception_entry(a, 1, exception::EC_UNKNOWN, 0);
                return Ok(true);
            }
            // HCR_EL2.HCD (bit[29]): when 1, HVC at EL1 is UNDEFINED.
            if insn.opcode == Hvc && a.current_el == 1 && (a.hcr_el2 & HCR_HCD) != 0 {
                exception::exception_entry(a, 1, exception::EC_UNKNOWN, 0);
                return Ok(true);
            }
            // SCR_EL3.SMD (bit[7]): when 1, SMC at EL1/EL2 is UNDEFINED (ARM DDI 0487 D1.8.4).
            if insn.opcode == Smc && (a.scr_el3 & SCR_SMD) != 0 {
                exception::exception_entry(a, a.current_el.max(1), exception::EC_UNKNOWN, 0);
                return Ok(true);
            }
            if insn.opcode == Hvc && a.current_el == 1 && a.vbar_el2 != 0 {
                let syndrome = exception::EC_HVC_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                exception::exception_entry(a, 2, syndrome, 0);
                return Ok(true);
            }
            if insn.opcode == Smc {
                // SMC at EL3 is UNDEFINED (cannot SMC into yourself, ARM DDI 0487 D1.8.4).
                if a.current_el == 3 {
                    exception::exception_entry(a, 3, exception::EC_UNKNOWN, 0);
                    return Ok(true);
                }
                if a.current_el == 1 && (a.hcr_el2 & HCR_TSC) != 0 && a.vbar_el2 != 0 {
                    let syndrome = exception::EC_SMC_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                    exception::exception_entry(a, 2, syndrome, 0);
                    return Ok(true);
                }
                if matches!(a.current_el, 1 | 2) && a.vbar_el3 != 0 {
                    let syndrome = exception::EC_SMC_A64 | (1 << 25) | (insn.imm as u32 & 0xFFFF);
                    exception::exception_entry(a, 3, syndrome, 0);
                    return Ok(true);
                }
            }

            // Inline PSCI firmware stub (SMCCC convention: function ID in x0, result in x0).
            // When no higher-EL vector is configured, keep the direct firmware
            // path used by FS boot.
            let func_id = a.x[0] as u32;
            let result: i64 = match func_id {
                0x8400_0000 => 0x0001_0001, // PSCI_VERSION → v1.1
                0x8400_0001 => 0x0000_0000, // CPU_SUSPEND → SUCCESS
                0x8400_0002 => 0x0000_0000, // CPU_OFF → SUCCESS (single-core stub)
                0x8400_0006 => 0x0000_0002, // MIGRATE_INFO_TYPE → TOS not present
                0x8400_000a => match a.x[1] as u32 {
                    0x8400_0000 | 0x8400_0001 | 0x8400_0002 | 0x8400_0003 | 0x8400_0006
                    | 0x8400_0008 | 0x8400_0009 | 0x8400_000a => 0x0000_0000,
                    _ => -1,
                },
                0x8400_0003 | 0xc400_0003 => -4, // CPU_ON → ALREADY_ON (single core)
                0xc400_0004 => 1,                // AFFINITY_INFO → CPU_OFF
                0x8400_0008 | 0x8400_0009 => {
                    // SYSTEM_OFF / SYSTEM_RESET → request simulator exit
                    return Err(HartException::Exit { code: 0 });
                }
                _ => -1, // PSCI_RET_NOT_SUPPORTED
            };
            a.x[0] = result as u64;
            // PC will be advanced by 4 by the normal return path (pc_written=false)
        }

        // ── Yield (hint) ────────────────────────────────────────────────
        Yield => {}

        // ── Combined pointer-authenticated branches (#295) ──────────────
        RetAut | BrAut | BlrAut | BrAutZ | BlrAutZ | EretAut => {
            pc_written = super::pauth::exec_pauth(insn, a, mem)?;
        }

        // ── MSR immediate ───────────────────────────────────────────────
        MsrImm => {
            // The op1:CRm:op2 fields encode which PSTATE field:
            //   op1=3, op2=6 -> DAIFSet (set DAIF bits where imm=1)
            //   op1=3, op2=7 -> DAIFClr (clear DAIF bits where imm=1)
            //   op1=0, op2=5 -> SPSel
            //   op1=3, op2=2 -> DIT
            //   op1=3, op2=1 -> SSBS
            let op1 = (insn.imm >> 16) & 7;
            let op2 = (insn.imm >> 5) & 7;
            let crm = (insn.imm >> 8) & 0xF; // imm4 value
            match (op1, op2) {
                (3, 6) => {
                    // DAIFSet
                    a.daif |= crm as u32;
                }
                (3, 7) => {
                    // DAIFClr
                    a.daif &= !(crm as u32);
                }
                (0, 5) => {
                    // SPSel
                    a.spsel = (crm & 1) != 0;
                }
                (3, 2) => {
                    // DIT: PSTATE.DIT = CRm<0> (FEAT_DIT, #315)
                    a.dit = (crm & 1) != 0;
                }
                (3, 1) => {
                    // SSBS: PSTATE.SSBS = CRm<0> (FEAT_SSBS, #361)
                    a.ssbs = (crm & 1) != 0;
                }
                _ => { /* unknown PSTATE field -- ignore */ }
            }
        }

        _ => return Err(illegal_instruction(insn)),
    }

    // Fire branch probe inline when probes are supplied and this is a
    // branch-class instruction that sets pc_written or is a conditional
    // branch that fell through.
    if let Some(probes) = probes {
        let is_branch_op = matches!(
            insn.opcode,
            Opcode::B
                | Opcode::Bl
                | Opcode::Br
                | Opcode::Blr
                | Opcode::Ret
                | Opcode::BCond
                | Opcode::Cbz
                | Opcode::Cbnz
                | Opcode::Tbz
                | Opcode::Tbnz
                | Opcode::Eret
                | Opcode::RetAut
                | Opcode::BrAut
                | Opcode::BrAutZ
                | Opcode::BlrAut
                | Opcode::BlrAutZ
                | Opcode::EretAut
        );
        if is_branch_op {
            let target = if pc_written {
                a.pc
            } else {
                insn.pc.wrapping_add(4)
            };
            probe!(
                probes.branch,
                BranchEvent {
                    pc: insn.pc,
                    target,
                    taken: pc_written,
                    kind: branch_kind(insn.opcode),
                }
            );
        }
    }

    Ok(pc_written)
}
