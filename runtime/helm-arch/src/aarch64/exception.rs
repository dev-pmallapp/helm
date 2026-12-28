//! AArch64 exception entry and return.

use super::arch_state::Aarch64ArchState;

/// Cause that triggered an exception entry.
///
/// Distinguishes synchronous exceptions (HVC/SVC/SMC/aborts/sysreg traps)
/// from physical IRQ delivery so plugins can subscribe to either flavour
/// without re-decoding the syndrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionCause {
    /// Synchronous exception with the given ESR_ELx syndrome.
    Sync,
    /// Physical IRQ delivered via the IRQ vector slot.
    Irq,
}

/// Captured by [`exception_entry_with_offset`] / [`exception_entry_el1`] each
/// time an EL transition happens, so the engine can broadcast a single
/// `on_exception` plugin/probe event without instrumenting every call site.
///
/// The fields snapshot the entry state *after* PSTATE has been saved and
/// the new PC has been computed: `from_el` is the originating EL,
/// `target_el` is the entered EL, `vector_pc` is the PC of the vector
/// dispatched to (i.e. `VBAR_ELx + offset`), `elr` is the saved return
/// address, `spsr` is the saved PSTATE encoding, `esr` is the syndrome
/// (`0` for IRQ entries that don't update ESR), and `far` is the saved
/// fault address (`0` if not applicable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExceptionEvent {
    pub cause: ExceptionCause,
    pub from_el: u8,
    pub target_el: u8,
    pub vector_pc: u64,
    pub elr: u64,
    pub spsr: u32,
    pub esr: u32,
    pub far: u64,
}

// Exception vector offsets (from VBAR_EL1)
pub const SYNC_EL1_SP0: u64 = 0x000; // Synchronous, from EL1, using SP_EL0
pub const IRQ_EL1_SP0: u64 = 0x080;
pub const FIQ_EL1_SP0: u64 = 0x100;
pub const SERROR_EL1_SP0: u64 = 0x180;
pub const SYNC_EL1_SP1: u64 = 0x200; // Synchronous, from EL1, using SP_EL1
pub const IRQ_EL1_SP1: u64 = 0x280;
pub const FIQ_EL1_SP1: u64 = 0x300;
pub const SERROR_EL1_SP1: u64 = 0x380;
pub const SYNC_EL0_64: u64 = 0x400; // Synchronous, from EL0 (AArch64)
pub const IRQ_EL0_64: u64 = 0x480;
pub const FIQ_EL0_64: u64 = 0x500;
pub const SERROR_EL0_64: u64 = 0x580;

// ESR_EL1 exception class (EC) values, shifted to [31:26]
pub const EC_SVC_A64: u32 = 0x15 << 26; // SVC from AArch64
pub const EC_HVC_A64: u32 = 0x16 << 26; // HVC from AArch64
pub const EC_SMC_A64: u32 = 0x17 << 26; // SMC from AArch64
pub const EC_SYSREG_TRAP: u32 = 0x18 << 26; // trapped MSR/MRS
pub const EC_DATA_ABORT_EL1: u32 = 0x25 << 26; // Data abort from EL1
pub const EC_DATA_ABORT_EL0: u32 = 0x24 << 26; // Data abort from EL0
pub const EC_INSN_ABORT_EL1: u32 = 0x21 << 26; // Instruction abort from EL1
pub const EC_INSN_ABORT_EL0: u32 = 0x20 << 26; // Instruction abort from EL0
pub const EC_UNKNOWN: u32 = 0x00 << 26;
pub const EC_FP_SIMD_TRAP: u32 = 0x07 << 26; // trapped FP/SIMD (CPTR_EL2.TFP)
pub const EC_BRK_A64: u32 = 0x3C << 26; // BRK instruction from AArch64

const HCR_TSC: u64 = 1 << 19;
const HCR_TVM: u64 = 1 << 26;
const HCR_TGE: u64 = 1 << 27;
const HCR_IMO: u64 = 1 << 4;
const HCR_E2H: u64 = 1 << 34;
const SCR_IRQ: u64 = 1 << 1;

fn source_mode(a: &Aarch64ArchState) -> u32 {
    match (a.current_el, a.spsel) {
        (0, _) => 0b0000,     // EL0t
        (1, false) => 0b0100, // EL1t
        (1, true) => 0b0101,  // EL1h
        (2, false) => 0b1000, // EL2t
        (2, true) => 0b1001,  // EL2h
        (3, false) => 0b1100, // EL3t
        (3, true) => 0b1101,  // EL3h
        _ => 0b0000,
    }
}

fn save_pstate(a: &Aarch64ArchState) -> u32 {
    a.nzcv
        | (u32::from(a.dit) << 24)
        | (u32::from(a.ssbs) << 12)
        | ((a.daif & 0xF) << 6)
        | source_mode(a)
}

/// SCTLR_ELx.DSSBS (bit 44): the PSTATE.SSBS value loaded on entry to ELx.
const SCTLR_DSSBS: u64 = 1 << 44;

/// On exception entry PSTATE.SSBS = SCTLR_ELx.DSSBS of the target regime (#361).
fn load_ssbs_on_entry(a: &mut Aarch64ArchState, target_el: u8) {
    let sctlr = match target_el {
        2 => a.sctlr_el2,
        3 => a.sctlr_el3,
        _ => a.sctlr_el1,
    };
    a.ssbs = sctlr & SCTLR_DSSBS != 0;
}

fn restore_pstate(a: &mut Aarch64ArchState, spsr: u32) {
    a.nzcv = spsr & 0xF000_0000;
    a.daif = (spsr >> 6) & 0xF;
    a.dit = (spsr >> 24) & 1 != 0;
    a.ssbs = (spsr >> 12) & 1 != 0;
    a.current_el = ((spsr >> 2) & 0x3) as u8;
    a.spsel = (spsr & 1) != 0;
}

fn vector_offset(a: &Aarch64ArchState, target_el: u8) -> u64 {
    if a.current_el == target_el {
        if a.spsel {
            SYNC_EL1_SP1
        } else {
            SYNC_EL1_SP0
        }
    } else {
        SYNC_EL0_64
    }
}

pub fn irq_vector_offset(a: &Aarch64ArchState, target_el: u8) -> u64 {
    if a.current_el == target_el {
        if a.spsel {
            IRQ_EL1_SP1
        } else {
            IRQ_EL1_SP0
        }
    } else {
        IRQ_EL0_64
    }
}

fn return_address(a: &Aarch64ArchState, syndrome: u32) -> u64 {
    // ARM ARM D1.10.1: ELR = PC of the instruction that caused the exception.
    // For SVC (EC=0x15) / HVC (0x16) / SMC (0x17), the ELR points to the
    // instruction *after* the trap (caller wants to resume past the call).
    // For BRK (EC=0x3C) and all other synchronous exceptions, ELR = faulting PC.
    // The exception handler (e.g. do_debug_exception for WARN_ON BRK) advances
    // ELR itself when it wants to skip the BRK.
    match syndrome >> 26 {
        0x15 | 0x16 | 0x17 => a.pc.wrapping_add(4),
        _ => a.pc,
    }
}

pub fn route_sync_exception(a: &Aarch64ArchState, syndrome: u32) -> u8 {
    match a.current_el {
        0 => {
            if a.hcr_el2 & HCR_TGE != 0 {
                2
            } else {
                1
            }
        }
        1 => match syndrome {
            EC_HVC_A64 => 2,
            EC_SMC_A64 => {
                if a.hcr_el2 & HCR_TSC != 0 {
                    2
                } else {
                    3
                }
            }
            // A trapped system-register access is taken to EL2 when
            // HCR_EL2.TVM is set; otherwise it falls through to the EL1
            // default in the wildcard arm below. See #706.
            EC_SYSREG_TRAP if a.hcr_el2 & HCR_TVM != 0 => 2,
            _ => 1,
        },
        2 => match syndrome {
            EC_SMC_A64 => 3,
            _ => 2,
        },
        3 => 3,
        _ => 1,
    }
}

pub fn route_physical_irq(a: &Aarch64ArchState) -> u8 {
    if a.current_el < 3 && (a.scr_el3 & SCR_IRQ) != 0 {
        return 3;
    }

    match a.current_el {
        0 => {
            if a.hcr_el2 & (HCR_TGE | HCR_IMO) != 0 {
                2
            } else {
                1
            }
        }
        1 => {
            if a.hcr_el2 & HCR_IMO != 0 {
                2
            } else {
                1
            }
        }
        2 => 2,
        _ => 3,
    }
}

/// Whether PSTATE.I holds back a physical IRQ.
///
/// PSTATE.I does not mask an IRQ that targets EL2 or EL3 from a lower EL, so a
/// guest cannot hold back its hypervisor's interrupts. The exception is EL2 with
/// `HCR_EL2.{E2H,TGE} = {1,1}`, where EL0 is masked too. An IRQ that targets EL1
/// stays maskable at EL0 and EL1 (ARM DDI0487, D1.3.6).
pub fn physical_irq_masked(a: &Aarch64ArchState) -> bool {
    if a.daif & 0x2 == 0 {
        return false;
    }
    match route_physical_irq(a) {
        3 if a.current_el < 3 => false,
        2 if a.current_el < 2 => a.hcr_el2 & (HCR_E2H | HCR_TGE) == (HCR_E2H | HCR_TGE),
        _ => true,
    }
}

/// Enter a synchronous exception at the chosen target EL.
pub fn exception_entry(a: &mut Aarch64ArchState, target_el: u8, syndrome: u32, far: u64) {
    exception_entry_with_offset(a, target_el, vector_offset(a, target_el), syndrome, far);
}

pub fn exception_entry_with_offset(
    a: &mut Aarch64ArchState,
    target_el: u8,
    offset: u64,
    syndrome: u32,
    far: u64,
) {
    exception_entry_with_offset_kind(a, target_el, offset, syndrome, far, ExceptionCause::Sync);
}

/// Enter a physical IRQ exception at the chosen target EL using the given
/// IRQ vector offset.
///
/// Functionally identical to [`exception_entry_with_offset`] but tags the
/// recorded [`ExceptionEvent`] as [`ExceptionCause::Irq`] so plugins can
/// distinguish IRQ delivery from synchronous traps.
pub fn irq_entry_with_offset(a: &mut Aarch64ArchState, target_el: u8, offset: u64) {
    exception_entry_with_offset_kind(a, target_el, offset, 0, 0, ExceptionCause::Irq);
}

fn exception_entry_with_offset_kind(
    a: &mut Aarch64ArchState,
    target_el: u8,
    offset: u64,
    syndrome: u32,
    far: u64,
    cause: ExceptionCause,
) {
    let from_el = a.current_el;
    let saved_pstate = save_pstate(a);
    let elr = return_address(a, syndrome);

    match target_el {
        2 => {
            a.spsr_el2 = saved_pstate;
            a.elr_el2 = elr;
            a.esr_el2 = syndrome;
            a.far_el2 = far;
            a.pc = a.vbar_el2.wrapping_add(offset);
        }
        3 => {
            a.spsr_el3 = saved_pstate;
            a.elr_el3 = elr;
            a.esr_el3 = syndrome;
            a.far_el3 = far;
            a.pc = a.vbar_el3.wrapping_add(offset);
        }
        _ => {
            a.spsr_el1 = saved_pstate;
            a.elr_el1 = elr;
            a.esr_el1 = syndrome;
            a.far_el1 = far;
            a.pc = a.vbar_el1.wrapping_add(offset);
        }
    }

    a.daif = 0xF;
    a.current_el = if matches!(target_el, 2 | 3) {
        target_el
    } else {
        1
    };
    a.spsel = true;
    load_ssbs_on_entry(a, target_el);

    a.pending_exception_event = Some(ExceptionEvent {
        cause,
        from_el,
        target_el: a.current_el,
        vector_pc: a.pc,
        elr,
        spsr: saved_pstate,
        esr: syndrome,
        far,
    });
}

/// Enter an EL1 exception using an explicit vector offset.
///
/// FS mode still computes IRQ vs sync vector offsets externally; keep that
/// surface available while the generalized EL2/EL3 routing uses
/// [`exception_entry`].
pub fn exception_entry_el1(a: &mut Aarch64ArchState, vector_offset: u64, syndrome: u32, far: u64) {
    let from_el = a.current_el;
    let saved_pstate = save_pstate(a);
    let elr = return_address(a, syndrome);
    a.spsr_el1 = saved_pstate;
    a.elr_el1 = elr;
    a.esr_el1 = syndrome;
    a.far_el1 = far;
    a.daif = 0xF;
    a.current_el = 1;
    a.spsel = true;
    load_ssbs_on_entry(a, 1);
    a.pc = a.vbar_el1.wrapping_add(vector_offset);

    a.pending_exception_event = Some(ExceptionEvent {
        cause: ExceptionCause::Sync,
        from_el,
        target_el: 1,
        vector_pc: a.pc,
        elr,
        spsr: saved_pstate,
        esr: syndrome,
        far,
    });
}

/// Inject an UNDEFINED exception at the current EL (minimum EL1).
///
/// Used when software at EL<N tries to access a register that requires EL≥N.
/// EC=0x00 (Unknown), ISS=0 per ARM DDI 0487.
pub fn inject_undefined(a: &mut Aarch64ArchState) {
    let target_el = a.current_el.max(1);
    exception_entry(a, target_el, EC_UNKNOWN, 0);
}

/// Return from exception (ERET instruction).
///
/// Restores PSTATE and PC from the current EL's ELR/SPSR, and clears the
/// exclusive reservation as the architecture requires: the code returned to
/// may be another thread that is between its own LDXR and STXR (#89).
pub fn exception_return(a: &mut Aarch64ArchState) {
    a.exclusive_addr = None;
    a.exclusive_size = 0;
    let (pc, spsr) = match a.current_el {
        2 => (a.elr_el2, a.spsr_el2),
        // ERET from EL3: restores PC from ELR_EL3 and PSTATE from SPSR_EL3.
        // SCR_EL3.NS controls whether the target runs in Secure or Non-Secure
        // state; firmware sets SCR_EL3.NS=1 via MSR before ERET-ing to normal
        // world. ERET itself does not modify SCR_EL3.
        3 => (a.elr_el3, a.spsr_el3),
        _ => (a.elr_el1, a.spsr_el1),
    };
    restore_pstate(a, spsr);
    a.pc = pc;
}

/// Instruction-specific syndrome (`ISS[24:14]`) of a stage-2 data abort.
///
/// Returns the ISV, SAS, SSE, SRT, SF and AR bits for a load or store of one
/// general-purpose register without writeback, and 0 (`ISV = 0`) for everything
/// else: pairs, exclusives, atomics, SIMD&FP and writeback forms
/// (ARM DDI0487, ISS encoding for an exception from a Data Abort).
/// A hypervisor needs these bits to emulate MMIO without decoding guest code.
pub fn stage2_data_abort_isv(raw: u32) -> u32 {
    const ISV: u32 = 1 << 24;
    const SSE: u32 = 1 << 21;
    const SF: u32 = 1 << 15;
    const AR: u32 = 1 << 14;

    let size = raw >> 30;
    let opc = (raw >> 22) & 0b11;
    // (access size, sign-extended, 64-bit register, acquire/release)
    let by_opc = |ar: bool| match (size, opc) {
        (3, 0b10 | 0b11) | (2, 0b11) => None, // PRFM and unallocated
        (_, 0b10) => Some((size, true, true, ar)),
        (_, 0b11) => Some((size, true, false, ar)),
        _ => Some((size, false, size == 3, ar)),
    };
    let access = if raw & 0x3F00_0000 == 0x3900_0000 // LDR/STR (unsigned offset)
        || raw & 0x3F20_0C00 == 0x3800_0000 // LDUR/STUR
        || raw & 0x3F20_0C00 == 0x3800_0800 // LDTR/STTR
        || raw & 0x3F20_0C00 == 0x3820_0800
    // LDR/STR (register offset)
    {
        by_opc(false)
    } else if raw & 0x3F20_0C00 == 0x1900_0000 {
        by_opc(true) // LDAPUR/STLUR
    } else if raw & 0x3FA0_0000 == 0x0880_0000 {
        Some((size, false, size == 3, raw & (1 << 15) != 0)) // LDAR/STLR, LDLAR/STLLR
    } else if raw & 0x3FFF_FC00 == 0x38BF_C000 {
        Some((size, false, size == 3, true)) // LDAPR
    } else if raw & 0x3F00_0000 == 0x1800_0000 {
        match size {
            0b00 => Some((2, false, false, false)), // LDR Wt, label
            0b01 => Some((3, false, true, false)),  // LDR Xt, label
            0b10 => Some((2, true, true, false)),   // LDRSW Xt, label
            _ => None,                              // PRFM
        }
    } else {
        None
    };

    access.map_or(0, |(sas, signed, sf, ar)| {
        ISV | (sas << 22)
            | if signed { SSE } else { 0 }
            | ((raw & 0x1F) << 16)
            | if sf { SF } else { 0 }
            | if ar { AR } else { 0 }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CPU at `el` with the given `HCR_EL2`, `SCR_EL3` and PSTATE.I.
    fn irq_state(el: u8, hcr: u64, scr: u64, i: bool) -> Aarch64ArchState {
        let mut a = Aarch64ArchState::new();
        a.current_el = el;
        a.hcr_el2 = hcr;
        a.scr_el3 = scr;
        a.daif = if i { 0x2 } else { 0 };
        a
    }

    // #68: the interpreter and the JIT tested only PSTATE.I, so a guest that
    // masked its interrupts also held back the hypervisor's.
    #[test]
    fn guest_el1_masking_irqs_does_not_hold_back_an_irq_for_el2() {
        let a = irq_state(1, HCR_IMO, 0, true);
        assert_eq!(route_physical_irq(&a), 2);
        assert!(!physical_irq_masked(&a));
    }

    // #68: route_physical_irq looked at TGE only, so an EL0 IRQ under IMO went
    // to the guest's EL1.
    #[test]
    fn el0_irq_under_imo_goes_to_el2_and_is_not_masked() {
        let a = irq_state(0, HCR_IMO, 0, true);
        assert_eq!(route_physical_irq(&a), 2);
        assert!(!physical_irq_masked(&a));
    }

    #[test]
    fn irq_for_el3_is_not_masked_from_a_lower_el() {
        for el in [1, 2] {
            let a = irq_state(el, 0, SCR_IRQ, true);
            assert_eq!(route_physical_irq(&a), 3);
            assert!(!physical_irq_masked(&a), "EL{el}");
        }
    }

    // Neighbouring cases: an IRQ that targets the current EL, or EL1 from EL0,
    // stays maskable.
    #[test]
    fn irq_that_targets_el1_stays_masked_at_el1_and_el0() {
        for el in [0, 1] {
            let a = irq_state(el, 0, 0, true);
            assert_eq!(route_physical_irq(&a), 1);
            assert!(physical_irq_masked(&a), "EL{el}");
            let a = irq_state(el, 0, 0, false);
            assert!(!physical_irq_masked(&a), "EL{el}");
        }
    }

    #[test]
    fn irq_at_el2_and_el3_is_masked_by_pstate_i() {
        assert!(physical_irq_masked(&irq_state(2, 0, 0, true)));
        assert!(!physical_irq_masked(&irq_state(2, 0, 0, false)));
        assert!(physical_irq_masked(&irq_state(3, 0, 0, true)));
    }

    #[test]
    fn el0_with_e2h_and_tge_still_masks_an_irq_for_el2() {
        let a = irq_state(0, HCR_E2H | HCR_TGE, 0, true);
        assert_eq!(route_physical_irq(&a), 2);
        assert!(physical_irq_masked(&a));
        let a = irq_state(0, HCR_E2H | HCR_TGE, 0, false);
        assert!(!physical_irq_masked(&a));
    }

    #[test]
    fn el0_with_tge_alone_does_not_mask_an_irq_for_el2() {
        let a = irq_state(0, HCR_TGE, 0, true);
        assert_eq!(route_physical_irq(&a), 2);
        assert!(!physical_irq_masked(&a));
    }

    #[test]
    fn route_physical_irq_from_el1_to_el2_with_imo() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.hcr_el2 = HCR_IMO;
        assert_eq!(route_physical_irq(&a), 2);
    }

    #[test]
    fn route_physical_irq_to_el3_with_scr_irq() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.scr_el3 = SCR_IRQ;
        assert_eq!(route_physical_irq(&a), 3);
    }

    #[test]
    fn irq_vector_offset_uses_current_el_slot() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 2;
        a.spsel = true;
        assert_eq!(irq_vector_offset(&a, 2), IRQ_EL1_SP1);
    }

    #[test]
    fn irq_vector_offset_uses_lower_el_slot() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 0;
        assert_eq!(irq_vector_offset(&a, 2), IRQ_EL0_64);
    }

    #[test]
    fn exception_entry_with_offset_targets_el2() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.spsel = true;
        a.nzcv = 0x6000_0000;
        a.daif = 0x2;
        a.pc = 0x4000;
        a.vbar_el2 = 0x80_000;

        exception_entry_with_offset(&mut a, 2, IRQ_EL0_64, 0, 0);

        assert_eq!(a.current_el, 2);
        assert_eq!(a.pc, 0x80_000 + IRQ_EL0_64);
        assert_eq!(a.elr_el2, 0x4000);
        assert_eq!((a.spsr_el2 >> 2) & 0x3, 1);
    }

    #[test]
    fn exception_entry_records_sync_event_with_imm16() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.spsel = true;
        a.pc = 0xfff0_0010;
        a.vbar_el2 = 0x4000_0000;

        // EC=0x16 (HVC) syndrome with IL=1 and imm16=0x42.
        let syndrome = (0x16u32 << 26) | (1 << 25) | 0x42;
        exception_entry(&mut a, 2, syndrome, 0);

        let event = a.pending_exception_event.expect("event recorded");
        assert_eq!(event.cause, ExceptionCause::Sync);
        assert_eq!(event.from_el, 1);
        assert_eq!(event.target_el, 2);
        // current_el (1) != target_el (2), so the vector is the lower-EL sync slot.
        assert_eq!(event.vector_pc, 0x4000_0000 + SYNC_EL0_64);
        // HVC is treated as a "skip-past-trap" syndrome so ELR == PC + 4.
        assert_eq!(event.elr, 0xfff0_0014);
        assert_eq!(event.esr, syndrome);
        // The recorded SPSR encodes the originating EL (EL1h = 0b0101).
        assert_eq!(event.spsr & 0xF, 0b0101);
    }

    #[test]
    fn irq_entry_records_irq_event_distinct_from_sync() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 0;
        a.spsel = false;
        a.pc = 0x100;
        a.vbar_el2 = 0x4000_0000;

        irq_entry_with_offset(&mut a, 2, IRQ_EL0_64);

        let event = a.pending_exception_event.expect("event recorded");
        assert_eq!(event.cause, ExceptionCause::Irq);
        assert_eq!(event.from_el, 0);
        assert_eq!(event.target_el, 2);
        assert_eq!(event.vector_pc, 0x4000_0000 + IRQ_EL0_64);
        // Faulting PC is preserved on IRQ entry (no +4 skip).
        assert_eq!(event.elr, 0x100);
        assert_eq!(event.esr, 0);
    }

    #[test]
    fn exception_event_is_one_shot() {
        let mut a = Aarch64ArchState::new();
        a.current_el = 1;
        a.spsel = true;
        exception_entry(&mut a, 2, EC_HVC_A64, 0);
        assert!(a.pending_exception_event.is_some());
        // Drainer takes the event; subsequent reads must see None.
        let _ = a.pending_exception_event.take();
        assert!(a.pending_exception_event.is_none());
    }
}
