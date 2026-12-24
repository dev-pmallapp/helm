use super::*;

#[cfg(feature = "jit")]
pub(super) fn encode_add_imm(sf: u32, sh: u32, imm12: u32, rn: u32, rd: u32) -> u32 {
    (sf << 31) | (0b10001 << 24) | (sh << 22) | (imm12 << 10) | (rn << 5) | rd
}

#[cfg(feature = "jit")]
pub(super) fn encode_adrp(immhi: u32, immlo: u32, rd: u32) -> u32 {
    (1 << 31) | (immlo << 29) | (0b10000 << 24) | (immhi << 5) | rd
}

#[cfg(feature = "jit")]
pub(super) fn encode_mrs(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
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

/// Encode LDXR Xt, [Xn] (exclusive load - unsupported by JIT).
pub(super) fn encode_ldxr(rt: u32, rn: u32) -> u32 {
    0xC85F_FC00 | (rn << 5) | rt
}

/// Encode MSR sysreg, Xt.
pub(super) fn encode_msr(rt: u32, o0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    0xD500_0000
        | (1 << 20) // o0 high bit (op0=3 when o0=1)
        | (o0 << 19)
        | (op1 << 16)
        | (crn << 12)
        | (crm << 8)
        | (op2 << 5)
        | rt
}

/// Encode ORR Xd, Xn, #imm (logical immediate).
pub(super) fn encode_orr_imm(rd: u32, rn: u32, imm_enc: u32) -> u32 {
    // B2 prefix = ORR 64-bit immediate
    0xB200_0000 | ((imm_enc & 0x1FFF) << 10) | (rn << 5) | rd
}

#[cfg(feature = "jit")]
pub(super) fn encode_b(imm26: i32) -> u32 {
    (0b00101 << 26) | ((imm26 as u32) & 0x03FF_FFFF)
}

#[cfg(feature = "jit")]
pub(super) fn encode_b_cond(cond: u32, imm19: i32) -> u32 {
    (0b01010100 << 24) | (((imm19 as u32) & 0x7ffff) << 5) | (cond & 0xf)
}

#[cfg(feature = "jit")]
pub(super) fn encode_cbnz(sf: u32, imm19: i32, rt: u32) -> u32 {
    (sf << 31) | (0b011010_1 << 24) | (((imm19 as u32) & 0x7ffff) << 5) | rt
}

#[cfg(feature = "jit")]
pub(super) fn encode_subs_imm(sf: u32, sh: u32, imm12: u32, rn: u32, rd: u32) -> u32 {
    (sf << 31)
        | (1 << 30)
        | (1 << 29)
        | (0b10001 << 24)
        | (sh << 22)
        | (imm12 << 10)
        | (rn << 5)
        | rd
}

#[cfg(feature = "jit")]
pub(super) fn encode_orr_reg(
    sf: u32,
    shift_type: u32,
    rm: u32,
    shift_amt: u32,
    rn: u32,
    rd: u32,
) -> u32 {
    (sf << 31)
        | (0b01 << 29)
        | (0b01010 << 24)
        | (shift_type << 22)
        | (rm << 16)
        | (shift_amt << 10)
        | (rn << 5)
        | rd
}

#[cfg(feature = "jit-stencil")]
pub(super) fn encode_rv64_addi(rd: u32, rs1: u32, imm12: i32) -> u32 {
    (((imm12 as u32) & 0x0FFF) << 20) | (rs1 << 15) | (rd << 7) | 0b0010011
}

#[cfg(feature = "jit-stencil")]
pub(super) fn encode_rv64_jal(rd: u32, offset: i32) -> u32 {
    let imm = (offset as u32) & 0x001F_FFFF;
    let bit20 = ((imm >> 20) & 0x1) << 31;
    let bits10_1 = ((imm >> 1) & 0x03FF) << 21;
    let bit11 = ((imm >> 11) & 0x1) << 20;
    let bits19_12 = ((imm >> 12) & 0xFF) << 12;
    bit20 | bits10_1 | bit11 | bits19_12 | (rd << 7) | 0b1101111
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
pub(super) fn make_test_trace(start_pc: u64) -> CompiledTrace {
    make_guard_test_trace(start_pc, start_pc + 0x10)
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
pub(super) fn make_guard_test_trace(start_pc: u64, target_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut add = Instruction::zeroed();
    add.opcode = Opcode::AddImm;
    add.pc = start_pc;
    add.rd = 0;
    add.rn = 0;
    add.imm = 1;
    add.sf = true;

    let mut branch = Instruction::zeroed();
    branch.opcode = Opcode::Cbnz;
    branch.pc = start_pc + 4;
    branch.rd = 0;
    branch.imm = target_pc.wrapping_sub(branch.pc) as i64;
    branch.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[add, branch],
        start_pc,
    )
    .unwrap()
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
pub(super) fn make_linear_test_trace(start_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut add0 = Instruction::zeroed();
    add0.opcode = Opcode::AddImm;
    add0.pc = start_pc;
    add0.rd = 1;
    add0.rn = 1;
    add0.imm = 1;
    add0.sf = true;

    let mut add1 = Instruction::zeroed();
    add1.opcode = Opcode::AddImm;
    add1.pc = start_pc + 4;
    add1.rd = 1;
    add1.rn = 1;
    add1.imm = 1;
    add1.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[add0, add1],
        start_pc,
    )
    .unwrap()
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
pub(super) fn make_fused_subs_bne_trace(start_pc: u64, target_pc: u64) -> CompiledTrace {
    use helm_arch::aarch64::insn::{Instruction, Opcode};
    use helm_jit::trace::compiler::compile_trace;

    let mut subs = Instruction::zeroed();
    subs.opcode = Opcode::SubsImm;
    subs.pc = start_pc;
    subs.rd = 0;
    subs.rn = 0;
    subs.imm = 1;
    subs.sf = true;

    let mut bne = Instruction::zeroed();
    bne.opcode = Opcode::BCond;
    bne.pc = start_pc + 4;
    bne.imm = target_pc.wrapping_sub(bne.pc) as i64;
    bne.cond = 1;

    let mut add = Instruction::zeroed();
    add.opcode = Opcode::AddImm;
    add.pc = start_pc + 8;
    add.rd = 1;
    add.rn = 1;
    add.imm = 1;
    add.sf = true;

    compile_trace(
        &helm_jit::arena::CodeArena::new(1 << 20).unwrap(),
        &[subs, bne, add],
        start_pc,
    )
    .unwrap()
}

/// Tier that compiled the cached block starting at `pc` (see
/// [`jit_cached_block_insns`] for `page`). Counts as one execution of it.
#[cfg(feature = "jit")]
pub(super) fn jit_cached_block_tier(
    engine: &mut HelmEngine<VirtualTiming>,
    pc: u64,
    page: Option<u64>,
) -> Option<helm_jit::cache::JitTier> {
    use helm_jit::cache::BlockKey;
    let key = match page {
        Some(page) => BlockKey::tagged(pc, page),
        None => BlockKey::from(pc),
    };
    engine
        .jit_cache
        .as_mut()
        .and_then(|cache| cache.lookup_hot(key))
        .map(|hit| hit.tier)
}

/// Instruction count of the cached block starting at `pc`; `page` is the
/// physical page number it was read from in FS mode, `None` in SE mode.
#[cfg(feature = "jit")]
pub(super) fn jit_cached_block_insns(
    engine: &HelmEngine<VirtualTiming>,
    pc: u64,
    page: Option<u64>,
) -> Option<u32> {
    use helm_jit::cache::BlockKey;
    let key = match page {
        Some(page) => BlockKey::tagged(pc, page),
        None => BlockKey::from(pc),
    };
    engine
        .jit_cache
        .as_ref()
        .and_then(|cache| cache.lookup(key))
        .map(|block| block.insn_count)
}

/// Encode STR X(rt), [X(rn), #imm*8]  (64-bit unsigned offset).
pub(super) fn encode_str_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b11111001_00u32 << 22) | (imm12 << 10) | (rn << 5) | rt
}

/// Encode MOVZ X(rd), #imm16, LSL #(hw*16).
pub(super) fn encode_movz(rd: u32, imm16: u32, hw: u32) -> u32 {
    (0b110100101u32 << 23) | (hw << 21) | (imm16 << 5) | rd
}

pub(super) fn fs_load_words(m: &mut HelmAddressSpace, pa: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    m.ram.load_bytes(pa, &bytes);
}

#[cfg(feature = "jit")]
pub(super) fn fs_test_map(sys_mem: &mut HelmAddressSpace, va: u64, pa: u64) {
    sys_mem.ram.load_bytes(
        FS_TEST_L3 + ((va >> 12) & 0x1FF) * 8,
        &fs_test_leaf(pa).to_le_bytes(),
    );
}

/// Build the machine of [`build_fs_mmu_engine`] and run `code` either as
/// compiled code (`jit`) or through the interpreter.
#[cfg(feature = "jit")]
pub(super) fn run_fs_mmu_guest(
    jit: bool,
    code: &[u32],
    budget: u64,
    setup: impl FnOnce(&mut HelmAddressSpace, &mut Aarch64ArchState),
) -> FsMmuRun {
    let mut engine = build_fs_mmu_engine(jit, code, setup);
    let stop = if jit {
        engine.run_jit(budget)
    } else {
        engine.run(budget)
    };
    assert_eq!(stop, crate::StopReason::Quantum);
    FsMmuRun { engine }
}

/// Build a one-vCPU FS machine with the MMU on, the code identity-mapped at
/// 0x1000 and the test's own mappings installed by `setup`. The engine is
/// returned with PC at 0x1000 and not yet run, so a test can run it in steps.
#[cfg(feature = "jit")]
pub(super) fn build_fs_mmu_engine(
    jit: bool,
    code: &[u32],
    setup: impl FnOnce(&mut HelmAddressSpace, &mut Aarch64ArchState),
) -> HelmEngine<VirtualTiming> {
    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x10_0000));
    // L1 -> L2 -> L3 for VA 0..2 MiB.
    sys_mem
        .ram
        .load_bytes(0x10000, &(0x11000u64 | 0x3).to_le_bytes());
    sys_mem
        .ram
        .load_bytes(0x11000, &(FS_TEST_L3 | 0x3).to_le_bytes());
    fs_test_map(&mut sys_mem, 0x1000, 0x1000);
    // The L3 table itself, so a guest store can edit its own mapping.
    fs_test_map(&mut sys_mem, FS_TEST_L3, FS_TEST_L3);
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x10_0000,
    );
    if jit {
        engine.set_jit(true).unwrap();
        // Hand a single instruction to the interpreter at a time, so that the
        // instructions around an uncompilable one still run as compiled code.
        engine.set_jit_runtime_config(JitRuntimeConfig {
            interp_fallback_batch_insns: 1,
            ..DEFAULT_RUNTIME_CONFIG
        });
    }
    let mut a64_init = Aarch64ArchState::new();
    setup(&mut sys_mem, &mut a64_init);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board");
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("aarch64 system cpu state");
        for i in 0..31u32 {
            a64.write_x(i, a64_init.read_x(i));
        }
        a64.current_el = 1;
        a64.spsel = true;
        a64.sp_el1 = 0x8000;
        a64.sctlr_el1 = 1;
        a64.tcr_el1 = 25 | (25 << 16);
        a64.ttbr0_el1 = 0x10000;
        a64.pc = 0x1000;
    }
    engine
}

#[cfg(feature = "jit")]
pub(super) fn fs_a64(engine: &mut HelmEngine<VirtualTiming>) -> &mut Aarch64ArchState {
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 cpu state")
}

#[cfg(feature = "jit")]
pub(super) fn encode_ldr_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    0xF940_0000 | (imm12 << 10) | (rn << 5) | rt
}

// -- JIT FS dispatch: scheduling, interrupts and timed events between blocks ----

pub(super) fn fs_board(engine: &mut HelmEngine<VirtualTiming>) -> &mut HelmBoard {
    engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::machine_mut)
        .expect("system board")
}

// -- JIT FS memory path: compiled accesses must behave like interpreted ones ------

/// Everything a test needs to compare a JIT run with an interpreter run.
#[cfg(feature = "jit")]
pub(super) struct FsMmuRun {
    pub(super) engine: HelmEngine<VirtualTiming>,
}

#[cfg(feature = "jit")]
impl FsMmuRun {
    pub(super) fn x(&self, n: u32) -> u64 {
        self.engine
            .session
            .aarch64()
            .and_then(|c| c.state_for_vcpu(0))
            .expect("aarch64 system cpu state")
            .read_x(n)
    }

    pub(super) fn mem(&mut self, pa: u64) -> u64 {
        let board = self
            .engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::machine_mut)
            .expect("system board");
        board
            .sys_mem
            .read(pa, 8, AccessType::Load)
            .expect("read guest memory")
    }
}

/// Page-table layout shared by the FS memory tests: a 39-bit VA space whose
/// first 2 MiB hangs off one L3 table. Returns the PA of the L3 entry for `va`.
#[cfg(feature = "jit")]
pub(super) const FS_TEST_L3: u64 = 0x12000;

#[cfg(feature = "jit")]
pub(super) fn fs_test_leaf(pa: u64) -> u64 {
    // AF | valid | page; AP[2:1] = 0 is read/write at EL1.
    (pa & !0xFFF) | (1 << 10) | 0x3
}

/// The interpreter, and the JIT where it is built.
pub(super) fn smp_modes() -> Vec<bool> {
    if cfg!(feature = "jit") {
        vec![false, true]
    } else {
        vec![false]
    }
}

pub(super) const ADD_X0_X0_1: u32 = 0x9100_0400;

pub(super) const B_BACK_ONE: u32 = 0x17FF_FFFF; // B .-4
pub(super) const WFI: u32 = 0xD503_207F;

/// `ADD X0, X0, #1` `n` times, then `BR X5`. An indirect branch is never
/// chained, so every block returns to the dispatcher: one dispatch per block.
#[cfg(feature = "jit")]
pub(super) fn fs_dispatch_per_block_loop(adds: usize) -> Vec<u32> {
    let mut code: Vec<u32> = (0..adds).map(|_| encode_add_imm(1, 0, 1, 0, 0)).collect();
    code.push(0xD61F_00A0); // BR X5
    code
}

#[cfg(feature = "jit")]
pub(super) const MSR_DAIFCLR_2: u32 = 0xD503_42FF;

/// `MSR DAIFSet, #2` / `MSR DAIFClr, #2`.
#[cfg(feature = "jit")]
pub(super) const MSR_DAIFSET_2: u32 = 0xD503_42DF;

pub(super) fn peek_u64(engine: &mut HelmEngine<VirtualTiming>, pa: u64) -> u64 {
    engine
        .with_system_memory_mut(|sys| sys.read(pa, 8, AccessType::Load))
        .expect("system memory")
        .expect("RAM read")
}

/// A GICv3 board with one EL1 vCPU per entry of `code`, powered on, each
/// running its own words from `0x1000 * (i + 1)`, with every PPI enabled and
/// IRQs masked so that only the pending bits and the counters change.
pub(super) fn smp_engine(code: &[&[u32]]) -> HelmEngine<VirtualTiming> {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0x4000_0000,
        2 * 1024 * 1024,
    );
    engine
        .install_arm_virt_board(
            2,
            code.len(),
            crate::platform::arm_virt::ArmVirtGicVersion::V3,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("install board");
    engine
        .with_system_memory_mut(|sys| {
            for (i, words) in code.iter().enumerate() {
                fs_load_words(sys, 0x1000 * (i as u64 + 1), words);
            }
        })
        .expect("system memory");
    let board = fs_board(&mut engine);
    for (i, vcpu) in board.vcpus.iter_mut().enumerate() {
        vcpu.powered_on = true;
        vcpu.arch.current_el = 1;
        vcpu.arch.spsel = true;
        vcpu.arch.daif = 0xF;
        vcpu.arch.pc = 0x1000 * (i as u64 + 1);
    }
    let Some(HelmGic::V3(gic)) = &board.gic else {
        panic!("the board must have a GICv3");
    };
    for redist in &mut gic.lock().unwrap().redists {
        redist.sgi_ppi_enabled = !0;
    }
    engine
}

pub(super) fn smp_run(engine: &mut HelmEngine<VirtualTiming>, jit: bool, insns: u64) {
    #[cfg(feature = "jit")]
    if jit {
        engine.set_jit(true).unwrap();
        assert_eq!(engine.run_jit(insns), crate::StopReason::Quantum);
        return;
    }
    let _ = jit;
    assert_eq!(engine.run(insns), crate::StopReason::Quantum);
}

pub(super) fn vcpu_timer_ppis(engine: &mut HelmEngine<VirtualTiming>, i: usize) -> u32 {
    let Some(HelmGic::V3(gic)) = &fs_board(engine).gic else {
        panic!("the board must have a GICv3");
    };
    let pending = gic.lock().unwrap().redists[i].sgi_ppi_pending;
    pending & ((1 << 26) | (1 << 27) | (1 << 30))
}
