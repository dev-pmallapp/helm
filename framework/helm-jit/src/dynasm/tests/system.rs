use super::*;

/// The system-register emitters miss GICv3 registers, `AT` walks and WFI
/// idling, which only FS mode needs; compiling them there diverges from the
/// interpreter. SE mode must keep compiling them. Issue #30.
#[test]
fn system_opcodes_are_left_to_the_interpreter_in_fs_mode_only() {
    for opcode in [Opcode::Mrs, Opcode::Wfi, Opcode::StpSimd] {
        let mut backend = DynasmBackend::new();
        let mut op = make_op(0x1004, opcode);
        // A zeroed ftype means a 4-byte store, which the inline emitter
        // refuses; ask for the Q-register form it supports.
        op.ftype = 2;
        let insns = [make_nop(0x1000), op];

        let block = backend.compile_block(0x1000, &insns).unwrap();
        assert_eq!(block.insn_count, 2, "{opcode:?} compiles in SE mode");

        backend.set_system_mode(true);
        let block = backend.compile_block(0x1000, &insns).unwrap();
        assert_eq!(block.insn_count, 1, "block must end before {opcode:?}");
        assert!(backend.compile_block(0x1004, &insns[1..]).is_none());
        assert_eq!(
            backend.last_reject_reason(),
            Some(REJECT_FS_INTERPRETER_ONLY)
        );
    }
}

/// Almost every kernel function starts with BTI or PACIASP, which the
/// interpreter runs as no-ops. Refusing them made each call leave compiled
/// code: 57% of all fallbacks in a Linux boot. Issue #31.
#[test]
fn function_entry_hints_do_not_end_a_block() {
    let mut backend = DynasmBackend::new();
    backend.set_system_mode(true);
    for raw in [0xD503_245F, 0xD503_233F, 0xD503_23BF] {
        let hint = aarch64_decode(raw, 0x1000).unwrap();
        assert!(matches!(hint.opcode, Opcode::Bti | Opcode::PacHint));
        let block = backend
            .compile_block(0x1000, &[hint, make_nop(0x1004)])
            .unwrap_or_else(|| panic!("{raw:#x} {:?} is refused", hint.opcode));
        assert_eq!(block.insn_count, 2);
    }
}

/// An `IC` invalidates code the block may be about to run, or chain into.
/// SE mode skips the other system opcodes' guards, so the IC check must
/// not depend on the mode; cache-clean `DC` forms must keep compiling.
/// Issue #26.
#[test]
fn instruction_cache_maintenance_ends_the_block_in_se_and_fs_mode() {
    for (name, op1, crm, op2) in [
        ("IC IVAU", 3, 5, 1),
        ("IC IALLU", 0, 5, 0),
        ("IC IALLUIS", 0, 1, 0),
    ] {
        for fs in [false, true] {
            let mut backend = DynasmBackend::new();
            backend.set_system_mode(fs);
            let insns = [make_nop(0x1000), make_sys(0x1004, op1, 7, crm, op2)];
            let block = backend.compile_block(0x1000, &insns).unwrap();
            assert_eq!(block.insn_count, 1, "{name} (fs={fs}) must end the block");
            assert!(backend.compile_block(0x1004, &insns[1..]).is_none());
            assert_eq!(backend.last_reject_reason(), Some(REJECT_IC), "{name}");
        }
    }
}

/// Issue #26.
#[test]
fn data_cache_clean_still_compiles_in_se_mode() {
    let mut backend = DynasmBackend::new();
    let insns = [make_nop(0x1000), make_sys(0x1004, 3, 7, 11, 1)];
    let block = backend.compile_block(0x1000, &insns).unwrap();
    assert_eq!(block.insn_count, 2, "DC CVAU must compile in SE mode");
}

/// The FS store's inline check borrowed r9, which is guest X1, to hold the
/// masked address, and only restored it on the paths that finish inline.
/// A miss went to the helper with the masked address still in r9, so a
/// store that faulted (every COW or demand-paging fault) flushed that
/// address into X1 on the way out, and the interpreter re-ran the store
/// with a corrupt X1. Issue #33.
#[test]
fn faulting_fs_store_leaves_x1_untouched() {
    let (exit, regs, _) = run_fs_store_that_misses(1);
    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    assert_eq!(regs[1], 0x1111_2222_3333_4444, "X1 after a faulting store");
}

/// Neighbouring case: a store the helper completes leaves X1 alone too,
/// and the helper gets the value.
#[test]
fn completed_fs_store_through_the_helper_leaves_x1_untouched() {
    let (exit, regs, stored) = run_fs_store_that_misses(0);
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs[1], 0x1111_2222_3333_4444);
    assert_eq!(stored, 0xAABB_CCDD);
}

// ═══════════════════════════════════════════════════════════════════════
// Phase 2: MRS DCZID_EL0 + DC ZVA inline JIT tests
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_mrs_dczid_el0_loads_constant() {
    // MRS X5, DCZID_EL0 = 0xD53B00E5
    let raw = 0xD53B00E5u32;
    let pc = 0x1000u64;
    let insn =
        aarch64_decode(raw, pc).unwrap_or_else(|e| panic!("decode MRS DCZID_EL0 failed: {e}"));
    assert_eq!(insn.opcode, Opcode::Mrs);

    let block = compile_block(pc, &[insn]);
    assert!(block.is_some(), "MRS DCZID_EL0 should compile in JIT");

    let block = block.unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[5] = 0xDEAD; // X5 should be overwritten
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0, "block should exit normally");
    assert_eq!(regs[5], 0x4, "DCZID_EL0 = 0x4 (64-byte block)");
    assert_eq!(regs[crate::regs::REG_PC], pc + 4);
}

#[test]
fn jit_mrs_dczid_el0_to_xzr_is_nop() {
    // MRS XZR, DCZID_EL0 = 0xD53B00FF
    let raw = 0xD53B00FFu32;
    let pc = 0x2000u64;
    let insn = aarch64_decode(raw, pc)
        .unwrap_or_else(|e| panic!("decode MRS DCZID_EL0 to XZR failed: {e}"));

    let block = compile_block(pc, &[insn]);
    assert!(block.is_some(), "MRS DCZID_EL0 (XZR dest) should compile");

    let block = block.unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[crate::regs::REG_PC], pc + 4);
}

#[test]
fn jit_dc_zva_zeros_64_bytes() {
    // DC ZVA, X0 = 0xD50B7420
    let raw = 0xD50B7420u32;
    let pc = 0x3000u64;
    let insn = aarch64_decode(raw, pc).unwrap_or_else(|e| panic!("decode DC ZVA failed: {e}"));
    assert_eq!(insn.opcode, Opcode::DcZva);

    let block = compile_block(pc, &[insn]).expect("DC ZVA should compile in JIT");

    let mut mem = helm_memory::FlatMem::new(0, 0x2000);
    // Fill target region with non-zero pattern.
    for i in 0..64u64 {
        mem.write(0x1000 + i, 1, 0xAA, AccessType::Store).unwrap();
    }
    // Sentinel bytes before and after the 64-byte block.
    mem.write(0x0FFF, 1, 0xBB, AccessType::Store).unwrap();
    mem.write(0x1040, 1, 0xCC, AccessType::Store).unwrap();

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 0x1010; // unaligned; DC ZVA should align down to 0x1000
    regs[crate::regs::REG_JIT_MEM_WRITE] = crate::helpers::jit_mem_write as *const () as u64;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&raw mut mem).cast::<u8>()) };
    assert_eq!(exit, 0, "DC ZVA should succeed");
    assert_eq!(regs[crate::regs::REG_PC], pc + 4);

    // All 64 bytes at 0x1000 should be zero.
    for off in (0..64).step_by(8) {
        let val = mem.read(0x1000 + off, 8, AccessType::Load).unwrap();
        assert_eq!(val, 0, "byte offset {off} not zeroed");
    }
    // Sentinel before the block should be untouched.
    assert_eq!(
        mem.read(0x0FFF, 1, AccessType::Load).unwrap(),
        0xBB,
        "byte before DC ZVA block modified"
    );
    // Sentinel after the block should be untouched.
    assert_eq!(
        mem.read(0x1040, 1, AccessType::Load).unwrap(),
        0xCC,
        "byte after DC ZVA block modified"
    );
}

#[test]
fn jit_dc_zva_aligned_address() {
    // DC ZVA with already-aligned address.
    let raw = 0xD50B7420u32; // DC ZVA, X0
    let pc = 0x4000u64;
    let insn = aarch64_decode(raw, pc).unwrap();

    let block = compile_block(pc, &[insn]).unwrap();
    let mut mem = helm_memory::FlatMem::new(0, 0x2000);
    for i in 0..64u64 {
        mem.write(0x1000 + i, 1, 0xFF, AccessType::Store).unwrap();
    }

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 0x1000; // already aligned
    regs[crate::regs::REG_JIT_MEM_WRITE] = crate::helpers::jit_mem_write as *const () as u64;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&raw mut mem).cast::<u8>()) };
    assert_eq!(exit, 0);
    for off in (0..64).step_by(8) {
        assert_eq!(mem.read(0x1000 + off, 8, AccessType::Load).unwrap(), 0);
    }
}

// ═══════════════════════════════════════════════════════════════════════
// System instructions: MRS, MSR, MsrImm, WFI/WFE, barriers
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn jit_mrs_tpidr_el0_reads_from_arch_state() {
    // MRS X0, TPIDR_EL0 = 0xD53BD040
    let raw = 0xD53BD040u32;
    let pc = 0x1000u64;
    let insn = aarch64_decode(raw, pc).expect("decode MRS TPIDR_EL0");
    assert_eq!(insn.opcode, Opcode::Mrs);

    let block = compile_block(pc, &[insn]).expect("MRS TPIDR_EL0 should compile");

    let mut arch = helm_arch::aarch64::Aarch64ArchState::new();
    arch.tpidr_el0 = 0xCAFE_BABE_1234_5678;

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[crate::regs::REG_JIT_ARCH_STATE] = &raw mut arch as u64;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0xCAFE_BABE_1234_5678, "X0 should hold TPIDR_EL0");
}

#[test]
fn jit_msr_tpidr_el0_writes_to_arch_state() {
    // MSR TPIDR_EL0, X1 = 0xD51BD041
    let raw = 0xD51BD041u32;
    let pc = 0x2000u64;
    let insn = aarch64_decode(raw, pc).expect("decode MSR TPIDR_EL0");
    assert_eq!(insn.opcode, Opcode::Msr);

    let block = compile_block(pc, &[insn]).expect("MSR TPIDR_EL0 should compile");

    let mut arch = helm_arch::aarch64::Aarch64ArchState::new();
    arch.tpidr_el0 = 0;

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[crate::regs::REG_JIT_ARCH_STATE] = &raw mut arch as u64;
    regs[1] = 0xDEAD_BEEF_CAFE_F00D; // X1

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(arch.tpidr_el0, 0xDEAD_BEEF_CAFE_F00D);
}

#[test]
fn jit_mrs_msr_nzcv_uses_pinned_register() {
    // MRS X5, NZCV = 0xD53B4200  (encoding 3,3,4,2,0)
    // rd=5, imm = NZCV encoding
    let raw_mrs = 0xD53B4205u32;
    let pc = 0x3000u64;
    let insn = aarch64_decode(raw_mrs, pc).expect("decode MRS NZCV");
    let block = compile_block(pc, &[insn]).expect("MRS NZCV should compile");

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[crate::regs::REG_NZCV] = 0x6000_0000; // Z=1, C=1

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[5], 0x6000_0000, "X5 should hold NZCV value");
}

#[test]
fn jit_wfi_compiles_as_nop() {
    // WFI = 0xD503207F
    let raw = 0xD503207Fu32;
    let pc = 0x4000u64;
    let insn = aarch64_decode(raw, pc).expect("decode WFI");
    assert_eq!(insn.opcode, Opcode::Wfi);

    let block = compile_block(pc, &[insn]);
    assert!(block.is_some(), "WFI should compile in JIT");
}

#[test]
fn jit_barriers_decode_as_sys_and_compile() {
    // DSB/DMB/ISB decode as Sys in this codebase (barrier check path
    // doesn't match standard encodings). They appear in blocks as Sys
    // instructions and are handled by the generic SYS fallback.
    // The JIT handles Sys for TLBI/AT/IC/DC ops by falling back to the
    // interpreter, but NOP/SEV/SEVL/YIELD/ESB/SB/BTI are
    // compiled as no-ops.
    //
    // Verify NOP, WFI, WFE compile:
    let nop = aarch64_decode(0xD503201F, 0x5000).expect("NOP");
    assert_eq!(nop.opcode, Opcode::Nop);
    assert!(compile_block(0x5000, &[nop]).is_some());

    let wfi = aarch64_decode(0xD503207F, 0x5004).expect("WFI");
    assert_eq!(wfi.opcode, Opcode::Wfi);
    assert!(compile_block(0x5004, &[wfi]).is_some());

    // WFE can trap (nTWE, HCR_EL2.TWE, SCR_EL3.TWE, #317), so the JIT leaves it
    // to the interpreter; SEV/SEVL/YIELD cannot trap and compile as no-ops.
    let wfe = aarch64_decode(0xD503205F, 0x5008).expect("WFE");
    assert_eq!(wfe.opcode, Opcode::Wfe);
    assert!(compile_block(0x5008, &[wfe]).is_none());
    for (raw, op) in [
        (0xD503209Fu32, Opcode::Sev),
        (0xD50320BF, Opcode::Sevl),
        (0xD503203F, Opcode::Yield),
    ] {
        let i = aarch64_decode(raw, 0x500C).expect("hint");
        assert_eq!(i.opcode, op);
        assert!(compile_block(0x500C, &[i]).is_some());
    }
}

#[test]
fn jit_mrs_hcr_el2_reads_from_arch_state() {
    // MRS X0, HCR_EL2 (op0=3,op1=4,CRn=1,CRm=1,op2=0)
    let raw = 0xD53C1100u32;
    let pc = 0x6000u64;
    let insn = aarch64_decode(raw, pc).expect("decode MRS HCR_EL2");
    assert_eq!(insn.opcode, Opcode::Mrs);

    let block = compile_block(pc, &[insn]).expect("MRS HCR_EL2 should compile");

    let mut arch = helm_arch::aarch64::Aarch64ArchState::new();
    arch.current_el = 2; // HCR_EL2 requires EL≥2 per ARM DDI 0487
    arch.hcr_el2 = 0x8000_0000_0000_003E;

    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[crate::regs::REG_JIT_ARCH_STATE] = &raw mut arch as u64;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0x8000_0000_0000_003E);
}
