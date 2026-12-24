//! LDTR and STTR at EL1 must access memory with EL0 permissions (issue #38).
//!
//! The decoder folded the unprivileged forms (bits[11:10] = 0b10) into the same
//! `Instruction` as LDUR/STUR, and nothing between the executor and the MMU
//! could say "check this as EL0", so a kernel reading or writing a page only
//! EL1 may touch through LDTR/STTR succeeded where hardware faults. Linux
//! uses exactly these instructions for every user copy, so the missing check
//! let a bad user pointer reach kernel memory.

use super::*;

const KERNEL_VA: u64 = 0xFFFF_FF80_0000_1000;
const KERNEL_PA: u64 = 0x100_000;
const DATA_VA: u64 = 0x0000_0000_0000_4000;
const DATA_PA: u64 = 0x120_000;
const VBAR: u64 = 0x80_000;
const DATA_VALUE: u64 = 0x1122_3344_5566_7788;
const SENTINEL: u64 = 0xDEAD_BEEF_0BAD_F00D;

/// AP[2:1] = 0b00: read/write at EL1, no access at EL0.
const AP_EL1_ONLY: u64 = 0b00 << 6;
/// AP[2:1] = 0b01: read/write at EL1 and EL0.
const AP_EL0_RW: u64 = 0b01 << 6;

const LDUR_X1_X2: u32 = 0xF840_0041; // LDUR X1, [X2]
const LDTR_X3_X2: u32 = 0xF840_0843; // LDTR X3, [X2]
const STR_X4_X2: u32 = 0xF900_0044; // STR  X4, [X2]
const STTR_X5_X2: u32 = 0xF800_0845; // STTR X5, [X2]

/// Data abort taken from EL1, permission fault at level 3.
const DFSC_PERMISSION_L3: u32 = 0b00_1111;
const ISS_WNR: u32 = 1 << 6;

/// An EL1 machine with the MMU on: `program` at a kernel (TTBR1) address and
/// one data page at a user (TTBR0) address with `data_ap` permissions.
fn el1_with_data_page(
    data_ap: u64,
    program: &[u32],
) -> (
    Aarch64ArchState,
    HelmAddressSpace,
    FsState,
    CpuProbes,
    HelmPluginRegistry,
) {
    let (mut a64, mut sys_mem, fs, probes, plugins) = make_fs_env();
    a64.pc = KERNEL_VA;
    a64.vbar_el1 = VBAR;
    a64.sctlr_el1 = 1;
    a64.tcr_el1 = 25 | (25 << 16);
    a64.ttbr1_el1 = 0x10_000;
    a64.ttbr0_el1 = 0x40_000;
    map_l3_page(
        &mut sys_mem,
        a64.ttbr1_el1,
        0x11_000,
        0x12_000,
        KERNEL_VA,
        KERNEL_PA,
        1 << 10,
    );
    map_l3_page(
        &mut sys_mem,
        a64.ttbr0_el1,
        0x41_000,
        0x42_000,
        DATA_VA,
        DATA_PA,
        (1 << 10) | data_ap,
    );
    for (idx, insn) in program.iter().enumerate() {
        sys_mem
            .ram
            .load_bytes(KERNEL_PA + (idx as u64 * 4), &insn.to_le_bytes());
    }
    store_u64(&mut sys_mem, DATA_PA, DATA_VALUE);
    a64.x[2] = DATA_VA;
    a64.x[1] = SENTINEL;
    a64.x[3] = SENTINEL;
    (a64, sys_mem, fs, probes, plugins)
}

fn read_u64(sys_mem: &mut HelmAddressSpace, pa: u64) -> u64 {
    sys_mem.ram.read(pa, 8, AccessType::Load).unwrap()
}

#[test]
fn ldtr_at_el1_takes_a_permission_fault_on_a_page_el0_cannot_read() {
    let (mut a64, mut sys_mem, mut fs, probes, plugins) =
        el1_with_data_page(AP_EL1_ONLY, &[LDUR_X1_X2, LDTR_X3_X2]);

    // The privileged form of the same encoding still reads the page...
    assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    assert_eq!(a64.x[1], DATA_VALUE, "LDUR at EL1 reads an EL1-only page");
    assert_eq!(a64.pc, KERNEL_VA + 4);

    // ...but the unprivileged one checks as EL0 and faults, even though the
    // LDUR has just left the translation in the TLB.
    let _ = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
    assert_eq!(a64.current_el, 1);
    assert_eq!(
        a64.pc,
        VBAR + SYNC_EL1_SP1,
        "LDTR enters the EL1 sync vector"
    );
    assert_eq!(a64.elr_el1, KERNEL_VA + 4, "ELR_EL1 is the LDTR");
    assert_eq!(a64.far_el1, DATA_VA, "FAR_EL1 is the user address");
    assert_eq!(a64.esr_el1 & 0xFC00_0000, EC_DATA_ABORT_EL1);
    assert_eq!(a64.esr_el1 & 0x3F, DFSC_PERMISSION_L3);
    assert_eq!(a64.esr_el1 & ISS_WNR, 0, "a load is not a write");
    assert_eq!(a64.x[3], SENTINEL, "the faulting LDTR leaves X3 alone");
}

#[test]
fn sttr_at_el1_takes_a_permission_fault_on_a_page_el0_cannot_write() {
    let (mut a64, mut sys_mem, mut fs, probes, plugins) =
        el1_with_data_page(AP_EL1_ONLY, &[STR_X4_X2, STTR_X5_X2]);
    a64.x[4] = 0x4444_4444_4444_4444;
    a64.x[5] = 0x5555_5555_5555_5555;

    assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    assert_eq!(
        read_u64(&mut sys_mem, DATA_PA),
        0x4444_4444_4444_4444,
        "STR at EL1 writes an EL1-only page"
    );

    let _ = step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins);
    assert_eq!(
        a64.pc,
        VBAR + SYNC_EL1_SP1,
        "STTR enters the EL1 sync vector"
    );
    assert_eq!(a64.elr_el1, KERNEL_VA + 4, "ELR_EL1 is the STTR");
    assert_eq!(a64.far_el1, DATA_VA);
    assert_eq!(a64.esr_el1 & 0xFC00_0000, EC_DATA_ABORT_EL1);
    assert_eq!(a64.esr_el1 & 0x3F, DFSC_PERMISSION_L3);
    assert_ne!(a64.esr_el1 & ISS_WNR, 0, "a store sets WnR");
    assert_eq!(
        read_u64(&mut sys_mem, DATA_PA),
        0x4444_4444_4444_4444,
        "the faulting STTR does not write"
    );
}

#[test]
fn ldtr_and_sttr_at_el1_succeed_on_a_page_el0_may_use() {
    let (mut a64, mut sys_mem, mut fs, probes, plugins) =
        el1_with_data_page(AP_EL0_RW, &[LDUR_X1_X2, LDTR_X3_X2, STTR_X5_X2]);
    a64.x[5] = 0x5555_5555_5555_5555;

    for _ in 0..3 {
        assert!(step_fs(&mut a64, &mut sys_mem, &mut fs, &probes, &plugins).is_ok());
    }
    assert_eq!(a64.pc, KERNEL_VA + 12, "no exception was taken");
    assert_eq!(a64.x[1], DATA_VALUE);
    assert_eq!(a64.x[3], DATA_VALUE, "LDTR reads an EL0-readable page");
    assert_eq!(
        read_u64(&mut sys_mem, DATA_PA),
        0x5555_5555_5555_5555,
        "STTR writes an EL0-writable page"
    );
}
