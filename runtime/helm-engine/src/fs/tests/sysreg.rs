//! AT and DC ZVA instruction tests.

use super::*;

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
