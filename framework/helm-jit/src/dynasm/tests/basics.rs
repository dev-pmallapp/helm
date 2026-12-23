use super::*;

/// Issue #105: each block was finalized into its own mmap (dynasmrt ExecutableBuffer), so every
/// block occupied at least one page and cost an mmap+mprotect, and every
/// chain patch an mprotect pair. Packed blocks in one arena share pages.
#[test]
fn small_blocks_compiled_back_to_back_share_a_page() {
    let mut backend = DynasmBackend::new();
    let a = backend
        .compile_block(0x1000, &[make_nop(0x1000)])
        .expect("first block");
    let b = backend
        .compile_block(0x2000, &[make_nop(0x2000)])
        .expect("second block");
    let (pa, pb) = (a.entry as usize, b.entry as usize);
    assert_eq!(
        pa & !0xfff,
        pb & !0xfff,
        "blocks do not share a page: {pa:#x} vs {pb:#x}"
    );
}

#[test]
fn compile_single_nop() {
    let insns = [make_nop(0x1000)];
    let block = compile_block(0x1000, &insns);
    assert!(block.is_some());
    let block = block.unwrap();
    assert_eq!(block.guest_pc, 0x1000);
    assert_eq!(block.insn_count, 1);
}

#[test]
fn compile_add_sequence() {
    let insns = [
        make_add_imm(0x2000, 0, 0, 1),
        make_add_imm(0x2004, 1, 1, 2),
        make_add_imm(0x2008, 2, 2, 3),
    ];
    let block = compile_block(0x2000, &insns);
    assert!(block.is_some());
    let block = block.unwrap();
    assert_eq!(block.insn_count, 3);
}

#[test]
fn unsupported_first_insn_returns_none() {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Ldxr; // Exclusive load → unsupported in JIT
    insn.pc = 0x3000;
    let insns = [insn];
    assert!(compile_block(0x3000, &insns).is_none());
}

#[test]
fn empty_insns_returns_none() {
    assert!(compile_block(0x4000, &[]).is_none());
}

#[test]
fn execute_movz_64() {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Movz;
    insn.pc = 0x1000;
    insn.rd = 0;
    insn.imm = (0x1234_u64 << 16) as i64;
    insn.imm2 = 1;
    insn.sf = true;

    let block = compile_block(0x1000, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0x1234_0000);
    assert_eq!(regs[crate::regs::REG_PC], 0x1004);
}

#[test]
fn execute_movn_32() {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Movn;
    insn.pc = 0x1000;
    insn.rd = 0;
    insn.imm = -1;
    insn.imm2 = 0;
    insn.sf = false;

    let block = compile_block(0x1000, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(
        regs[0], 0xFFFF_FFFF,
        "MOVN W0, #0 should give 0xFFFFFFFF, got {:#x}",
        regs[0]
    );
}

#[test]
fn execute_add_imm_modifies_reg() {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::AddImm;
    insn.pc = 0x1000;
    insn.rd = 1;
    insn.rn = 0;
    insn.imm = 42;
    insn.sf = true;

    let block = compile_block(0x1000, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 100;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[1], 142);
}

#[test]
fn execute_adr_writes_pc_relative_address() {
    let insn = make_adr(0x1234, 2, 0x28);
    let block = compile_block(0x1234, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[2], 0x125c);
    assert_eq!(regs[crate::regs::REG_PC], 0x1238);
}

#[test]
fn execute_adrp_writes_page_relative_address() {
    let insn = make_adrp(0x4abc, 3, 2);
    let block = compile_block(0x4abc, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[3], 0x6000);
    assert_eq!(regs[crate::regs::REG_PC], 0x4ac0);
}

#[test]
fn execute_sub_ext_sxtw_modifies_reg() {
    let insn = make_sub_ext(0x2000, 0, 1, 2, 0b110, 0);
    let block = compile_block(0x2000, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[1] = 100;
    regs[2] = 0xFFFF_FFFF;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 101);
    assert_eq!(regs[crate::regs::REG_PC], 0x2004);
}

#[test]
fn execute_subs_imm_sets_nzcv() {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::SubsImm;
    insn.pc = 0x1000;
    insn.rd = 0;
    insn.rn = 0;
    insn.imm = 100;
    insn.sf = true;

    let block = compile_block(0x1000, &[insn]).unwrap();
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 100;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0);
    let nzcv = regs[crate::regs::REG_NZCV] as u32;
    assert!(
        nzcv & (1 << 30) != 0,
        "Z flag should be set, nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 29) != 0,
        "C flag should be set (no borrow), nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 31) == 0,
        "N flag should be clear, nzcv={nzcv:#x}"
    );
    assert!(
        nzcv & (1 << 28) == 0,
        "V flag should be clear, nzcv={nzcv:#x}"
    );
}

#[test]
fn execute_ldrb_reg_offset_reads_guest_byte() {
    let insn = aarch64_decode(0x3862_6820, 0x1000).expect("decode LDRB W0, [X1, X2]");
    let block = compile_block(0x1000, &[insn]).expect("compile block");
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let mut mem = helm_memory::FlatMem::new(0x1000, 0x1000);
    let mut tlb = crate::helpers::JitSeTlb::new();
    regs[1] = 0x1000;
    regs[2] = 3;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries.as_mut_ptr() as u64;
    mem.load_bytes(0x1003, &[0xAB]);

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&mut mem as *mut _) as *mut u8) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0xAB);
    assert_eq!(regs[crate::regs::REG_PC], 0x1004);
}

#[test]
fn execute_ldrb_reg_offset_sxtw_reads_guest_byte() {
    let insn = aarch64_decode(0x3860_CA41, 0x1000).expect("decode LDRB W1, [X18, W0, SXTW]");
    let block = compile_block(0x1000, &[insn]).expect("compile block");
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let mut mem = helm_memory::FlatMem::new(0x2000, 0x1000);
    let mut tlb = crate::helpers::JitSeTlb::new();
    regs[0] = 5;
    regs[18] = 0x2000;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries.as_mut_ptr() as u64;
    mem.load_bytes(0x2005, &[0x7F]);

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&mut mem as *mut _) as *mut u8) };
    assert_eq!(exit, 0);
    assert_eq!(regs[1], 0x7F);
    assert_eq!(regs[crate::regs::REG_PC], 0x1004);
}

#[test]
fn execute_strb_reg_offset_writes_guest_byte() {
    let insn = aarch64_decode(0x3820_6981, 0x1000).expect("decode STRB W1, [X12, X0]");
    let block = compile_block(0x1000, &[insn]).expect("compile block");
    let mut regs = [0u64; crate::regs::REG_COUNT];
    let mut mem = helm_memory::FlatMem::new(0x3000, 0x1000);
    let mut tlb = crate::helpers::JitSeTlb::new();
    regs[0] = 2;
    regs[1] = 0xAB;
    regs[12] = 0x3000;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries.as_mut_ptr() as u64;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&mut mem as *mut _) as *mut u8) };
    assert_eq!(exit, 0);
    assert_eq!(
        mem.read(0x3002, 1, helm_core::AccessType::Load)
            .expect("guest byte"),
        0xAB
    );
    assert_eq!(regs[crate::regs::REG_PC], 0x1004);
}

#[test]
fn execute_ubfm_lsr_shifts_value() {
    let insn = aarch64_decode(0xD344_FC00, 0x1000).expect("decode LSR X0, X0, #4");
    let block = compile_block(0x1000, &[insn]).expect("compile block");
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 0xFF00;

    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
    assert_eq!(exit, 0);
    assert_eq!(regs[0], 0x0FF0);
    assert_eq!(regs[crate::regs::REG_PC], 0x1004);
}
