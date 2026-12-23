use super::*;

#[test]
fn conditional_branch_fallthrough_keeps_following_insns_in_block() {
    let insns = [make_cbnz(0x1000, 0, 0x10), make_add_imm(0x1004, 1, 1, 1)];
    let block = compile_block(0x1000, &insns).unwrap();
    assert_eq!(block.insn_count, 2);

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[1] = 5;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs[1], 6);
    assert_eq!(regs[crate::regs::REG_PC], 0x1008);

    let mut regs_taken = [0u64; crate::regs::REG_COUNT];
    regs_taken[0] = 1;
    regs_taken[1] = 5;
    let exit = unsafe { (block.entry)(regs_taken.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs_taken[1], 5);
    assert_eq!(regs_taken[crate::regs::REG_PC], 0x1010);
}

#[test]
fn fused_subs_bne_fallthrough_keeps_following_insns_in_block() {
    let insns = [
        make_subs_imm(0x2000, 0, 0, 1),
        make_bcond(0x2004, 1, 0x10),
        make_add_imm(0x2008, 1, 1, 1),
    ];
    let block = compile_block(0x2000, &insns).unwrap();
    assert_eq!(block.insn_count, 3);

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 1;
    regs[1] = 7;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs[0], 0);
    assert_eq!(regs[1], 8);
    assert_eq!(regs[crate::regs::REG_PC], 0x200c);

    let mut regs_taken = [0u64; crate::regs::REG_COUNT];
    regs_taken[0] = 2;
    regs_taken[1] = 7;
    let exit = unsafe { (block.entry)(regs_taken.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs_taken[0], 1);
    assert_eq!(regs_taken[1], 7);
    assert_eq!(regs_taken[crate::regs::REG_PC], 0x2014);
}

// ═══════════════════════════════════════════════════════════════════════
// Fused pair NZCV correctness (regression test for block-chaining bug)
// ═══════════════════════════════════════════════════════════════════════

/// Verify that a fused CMP+B.cond pair correctly defers NZCV so that
/// the flat array holds the right flags after block exit.  Before the
/// fix, the fused pair left REG_FLAG_OP stale, causing the epilogue to
/// replay a prior flag-setting operation and write corrupt NZCV.
#[test]
fn fused_cmp_bcond_writes_correct_nzcv() {
    // Block: SUBS X5, X5, #100  (sets deferred NZCV to some value)
    //        CMP  X0, #37       (fused F1 pair with B.LE below)
    //        B.LE target
    //
    // With X0 = 50 (50 > 37), B.LE is not taken.  After the block,
    // NZCV should reflect CMP X0, #37 (50 - 37 = 13 > 0 → N=0,Z=0,C=1,V=0)
    // and NOT the earlier SUBS X5, X5, #100.
    let insns = [
        make_subs_imm(0x1000, 5, 5, 100), // SUBS X5, X5, #100
        // CMP X0, #37 = SUBS XZR, X0, #37
        make_subs_imm(0x1004, 31, 0, 37), // CMP (rd=31 → XZR)
        make_bcond(0x1008, 13, -0x20),    // B.LE (cond=13) backwards
    ];
    let block = compile_block(0x1000, &insns).unwrap();
    assert_eq!(block.insn_count, 3);

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 50; // X0 = 50, so 50 > 37 → B.LE not taken
    regs[5] = 200; // X5 = 200

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);

    // Block fell through (B.LE not taken), PC = 0x100c
    assert_eq!(regs[crate::regs::REG_PC], 0x100c);

    // NZCV should reflect CMP X0, #37 (50 - 37):
    //   N=0 (result positive), Z=0 (non-zero), C=1 (no borrow), V=0
    let nzcv = regs[crate::regs::REG_NZCV] as u32;
    assert!(
        nzcv & (1 << 31) == 0,
        "N should be 0 for CMP 50,37; got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 30) == 0,
        "Z should be 0 for CMP 50,37; got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 29) != 0,
        "C should be 1 for CMP 50,37 (no borrow); got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 28) == 0,
        "V should be 0 for CMP 50,37; got nzcv={nzcv:#x}"
    );
}

/// Same test but B.LE is taken — verify NZCV is correct on the taken
/// exit path (which goes through emit_chainable_exit → epilogue).
#[test]
fn fused_cmp_bcond_taken_writes_correct_nzcv() {
    let insns = [
        make_subs_imm(0x1000, 5, 5, 100),
        make_subs_imm(0x1004, 31, 0, 37), // CMP X0, #37
        make_bcond(0x1008, 13, -0x20),    // B.LE backwards
    ];
    let block = compile_block(0x1000, &insns).unwrap();

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 10; // X0 = 10 ≤ 37 → B.LE taken
    regs[5] = 200;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);

    // Taken path: PC = 0x1008 + (-0x20) = 0xfe8
    assert_eq!(regs[crate::regs::REG_PC], 0xfe8);

    // NZCV from CMP X0, #37 (10 - 37 = -27):
    //   N=1 (negative), Z=0, C=0 (borrow), V=0
    let nzcv = regs[crate::regs::REG_NZCV] as u32;
    assert!(
        nzcv & (1 << 31) != 0,
        "N should be 1 for CMP 10,37; got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 30) == 0,
        "Z should be 0 for CMP 10,37; got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 29) == 0,
        "C should be 0 for CMP 10,37 (borrow); got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 28) == 0,
        "V should be 0 for CMP 10,37; got nzcv={nzcv:#x}"
    );
}

/// Verify F2 fusion (SUBS+BNE) also writes correct deferred NZCV.
#[test]
fn fused_subs_bne_writes_correct_nzcv() {
    // SUBS X5, X5, #100 (poison prior flags)
    // SUBS X0, X0, #1   (fused with B.NE below)
    // B.NE target
    //
    // X0 = 1 → after SUBS X0,X0,#1 → X0 = 0, Z=1 → B.NE not taken.
    // NZCV should reflect the SUBS X0,X0,#1 result (1 - 1 = 0).
    let insns = [
        make_subs_imm(0x2000, 5, 5, 100),
        make_subs_imm(0x2004, 0, 0, 1),
        make_bcond(0x2008, 1, -0x20), // B.NE (cond=1)
    ];
    let block = compile_block(0x2000, &insns).unwrap();

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 1;
    regs[5] = 200;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);

    assert_eq!(regs[0], 0);
    assert_eq!(regs[crate::regs::REG_PC], 0x200c);

    // NZCV from SUBS X0,X0,#1 (1 - 1 = 0):
    //   N=0, Z=1, C=1 (no borrow), V=0
    let nzcv = regs[crate::regs::REG_NZCV] as u32;
    assert!(
        nzcv & (1 << 30) != 0,
        "Z should be 1 for 1-1=0; got nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 29) != 0,
        "C should be 1 for 1-1 (no borrow); got nzcv={nzcv:#x}"
    );
    assert!(nzcv & (1 << 31) == 0, "N should be 0; got nzcv={nzcv:#x}");
}

/// Verify that CMP (SUBS XZR, X1, X2) does NOT corrupt the XZR slot.
/// This is a regression test for the BSS clearing loop bug where
/// STP XZR, XZR would read a non-zero value from the XZR slot.
#[test]
fn cmp_reg_does_not_corrupt_xzr() {
    // CMP X1, X2 = SUBS XZR, X1, X2 = 0xeb02003f
    let insn = aarch64_decode(0xeb02003f, 0x1000).expect("decode CMP X1,X2");
    assert_eq!(insn.opcode, Opcode::SubsReg);
    assert_eq!(insn.rd, 31); // XZR

    let block = compile_block(0x1000, &[insn]).unwrap();

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[1] = 100;
    regs[2] = 50;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(
        regs[crate::regs::REG_XZR],
        0,
        "XZR must remain 0 after CMP; got {:#x}",
        regs[crate::regs::REG_XZR]
    );
}
