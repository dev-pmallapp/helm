//! System-register and cache/AT instruction handling for FS mode.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::exception::{self};
use helm_arch::aarch64::insn::Opcode;
use helm_arch::aarch64::mmu::{self, MmuAccess, MmuConfig, Tlb};
use helm_arch::aarch64::vgic::{self, IcvAccess};
use helm_core::{AccessType, HartException, MemInterface};

use crate::aarch64_decode_cache::Aarch64DecodeCache;
use crate::address_space::HelmAddressSpace;
use helm_hw_intc::GicV3SharedState;
use std::sync::{Arc, Mutex};

use super::*;

/// ESR for a trapped MSR/MRS (EC 0x18).
pub(super) fn sysreg_trap_syndrome(insn: &helm_arch::aarch64::insn::Instruction) -> u32 {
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

pub(super) fn try_exec_gicv3_sysreg(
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
pub(super) fn try_exec_at_instruction(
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
        let write = op2 & 1 != 0;
        // AT S1E0R/S1E0W (op1=0, op2=2/3) check the walk with EL0's
        // permissions; S1E1R/W (op2=0/1) with EL1's. Issue #176.
        let is_s1e0 = op1 == 0 && matches!(op2, 0b010 | 0b011);
        let access = if write {
            mmu::MmuAccess::Write
        } else {
            mmu::MmuAccess::Read
        };
        // Walk page tables using physical memory — no TLB, no MMU wrapping.
        let result = if is_s12e1 {
            mmu::translate(a64, va, access, sys_mem, None).map(|r| r.pa)
        } else {
            let mut cfg = MmuConfig::from_arch(a64);
            let access = if is_s1e0 {
                cfg.unprivileged_access(write)
            } else {
                access
            };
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
            Err(fault) if fault.kind != mmu::FaultKind::Translation => {
                // A permission, access-flag or address-size fault is the
                // architectural answer to the AT (a bad user pointer, say):
                // report it rather than guessing a linear-map PA. Issue #176.
                let fst = fault.fault_status_code_pub();
                a64.par_el1 = 1 | ((fst as u64) << 1);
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

pub(super) fn try_exec_dc_zva_instruction(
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
