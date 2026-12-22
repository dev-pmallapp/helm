//! Differential tests: stencil JIT vs interpreter.
//!
//! For each instruction, we run it through both the stencil compiler and the
//! AArch64 interpreter, then compare all register state including NZCV flags.

#![cfg(test)]
#![allow(unsafe_code)]

use crate::regs::{self, REG_JIT_MEM_READ, REG_JIT_MEM_WRITE};
use crate::stencil::{compiler, data, fields};
use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64_decode;
use helm_arch::aarch64_execute;
use helm_core::{AccessType, MemFault, MemInterface};

/// Null memory that returns zeros on read, ignores writes.
struct NullMem;

impl MemInterface for NullMem {
    fn read(&mut self, _addr: u64, _size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        Ok(0)
    }
    fn write(
        &mut self,
        _addr: u64,
        _size: usize,
        _val: u64,
        _ty: AccessType,
    ) -> Result<(), MemFault> {
        Ok(())
    }
}

/// Memory that returns the requested address as the loaded value.
struct AddrMem;

impl MemInterface for AddrMem {
    fn read(&mut self, addr: u64, _size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        Ok(addr)
    }

    fn write(
        &mut self,
        _addr: u64,
        _size: usize,
        _val: u64,
        _ty: AccessType,
    ) -> Result<(), MemFault> {
        Ok(())
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
extern "C" fn addr_mem_read(_mem: *mut u8, addr: u64, _size: u32, out: *mut u64) -> u64 {
    unsafe { *out = addr };
    0
}

extern "C" fn addr_mem_write(_mem: *mut u8, _addr: u64, _val: u64, _size: u32) -> u64 {
    0
}

#[derive(Clone)]
struct InitState {
    x: [u64; 31],
    sp: u64,
    nzcv: u32,
}

impl Default for InitState {
    fn default() -> Self {
        Self {
            x: [0u64; 31],
            sp: 0x0000_7FFF_FFF0_0000,
            nzcv: 0,
        }
    }
}

fn assert_stencil_matches_interpreter(raw: u32, pc: u64, init: &InitState, label: &str) {
    let insn = aarch64_decode(raw, pc)
        .unwrap_or_else(|e| panic!("[{label}] decode failed for {raw:#010x}: {e}"));

    // Stencil lookup
    let stencil = match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Found(s)) => s,
        _ => {
            eprintln!("[{label}] stencil unsupported {:?}, skipping", insn.opcode);
            return;
        }
    };

    let decoded = fields::extract_fields_a64(&insn, pc);
    let block = match compiler::compile_block(pc, &[(stencil, decoded)]) {
        Some(b) => b,
        None => {
            eprintln!("[{label}] compile_block returned None, skipping");
            return;
        }
    };

    // Interpreter path
    let mut interp_state = Aarch64ArchState::default();
    for i in 0..31 {
        interp_state.x[i] = init.x[i];
    }
    interp_state.sp = init.sp;
    interp_state.pc = pc;
    interp_state.nzcv = init.nzcv;

    let mut interp_mem = NullMem;
    let pc_written = aarch64_execute(&insn, &mut interp_state, &mut interp_mem, None)
        .unwrap_or_else(|e| panic!("[{label}] interpreter execute failed: {e}"));
    if !pc_written {
        interp_state.pc = pc + 4;
    }

    // JIT path
    let mut jit_state = Aarch64ArchState::default();
    for i in 0..31 {
        jit_state.x[i] = init.x[i];
    }
    jit_state.sp = init.sp;
    jit_state.pc = pc;
    jit_state.nzcv = init.nzcv;
    let mut flat = regs::arch_to_flat(&jit_state);
    // Populate mem helper fn ptrs (not used by NullMem tests but needed for stencils)
    flat[REG_JIT_MEM_READ] = crate::helpers::jit_mem_read as *const () as u64;
    flat[REG_JIT_MEM_WRITE] = crate::helpers::jit_mem_write as *const () as u64;

    let _exit = unsafe { (block.entry)(flat.as_mut_ptr(), std::ptr::null_mut()) };
    regs::flat_to_arch(&mut flat, &mut jit_state);

    // Compare
    let mut mismatches = Vec::new();
    for i in 0..31 {
        if jit_state.x[i] != interp_state.x[i] {
            mismatches.push(format!(
                "  X{i}: stencil={:#018x}  interp={:#018x}",
                jit_state.x[i], interp_state.x[i]
            ));
        }
    }
    if jit_state.sp != interp_state.sp {
        mismatches.push(format!(
            "  SP: stencil={:#018x}  interp={:#018x}",
            jit_state.sp, interp_state.sp
        ));
    }
    if jit_state.pc != interp_state.pc {
        mismatches.push(format!(
            "  PC: stencil={:#018x}  interp={:#018x}",
            jit_state.pc, interp_state.pc
        ));
    }
    if jit_state.nzcv != interp_state.nzcv {
        let jn = (jit_state.nzcv >> 31) & 1;
        let jz = (jit_state.nzcv >> 30) & 1;
        let jc = (jit_state.nzcv >> 29) & 1;
        let jv = (jit_state.nzcv >> 28) & 1;
        let in_ = (interp_state.nzcv >> 31) & 1;
        let iz = (interp_state.nzcv >> 30) & 1;
        let ic = (interp_state.nzcv >> 29) & 1;
        let iv = (interp_state.nzcv >> 28) & 1;
        mismatches.push(format!(
            "  NZCV: stencil={:#010x} (N={jn} Z={jz} C={jc} V={jv})  \
             interp={:#010x} (N={in_} Z={iz} C={ic} V={iv})",
            jit_state.nzcv, interp_state.nzcv
        ));
    }

    if !mismatches.is_empty() {
        panic!(
            "\n\n[{label}] STENCIL vs INTERPRETER MISMATCH\n\
             Instruction: {raw:#010x} at pc={pc:#x}\n\
             Opcode: {:?}\n\
             Mismatched registers:\n{}\n",
            insn.opcode,
            mismatches.join("\n")
        );
    }
}

fn assert_stencil_matches_interpreter_with_mem<M: MemInterface>(
    raw: u32,
    pc: u64,
    init: &InitState,
    mut make_mem: impl FnMut() -> M,
    label: &str,
) {
    let insn = aarch64_decode(raw, pc)
        .unwrap_or_else(|e| panic!("[{label}] decode failed for {raw:#010x}: {e}"));

    let stencil = match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Found(s)) => s,
        _ => {
            eprintln!("[{label}] stencil unsupported {:?}, skipping", insn.opcode);
            return;
        }
    };

    let decoded = fields::extract_fields_a64(&insn, pc);
    let block = match compiler::compile_block(pc, &[(stencil, decoded)]) {
        Some(b) => b,
        None => {
            eprintln!("[{label}] compile_block returned None, skipping");
            return;
        }
    };

    let mut interp_state = Aarch64ArchState::default();
    for i in 0..31 {
        interp_state.x[i] = init.x[i];
    }
    interp_state.sp = init.sp;
    interp_state.pc = pc;
    interp_state.nzcv = init.nzcv;

    let mut interp_mem = make_mem();
    let pc_written = aarch64_execute(&insn, &mut interp_state, &mut interp_mem, None)
        .unwrap_or_else(|e| panic!("[{label}] interpreter execute failed: {e}"));
    if !pc_written {
        interp_state.pc = pc + 4;
    }

    let mut jit_state = Aarch64ArchState::default();
    for i in 0..31 {
        jit_state.x[i] = init.x[i];
    }
    jit_state.sp = init.sp;
    jit_state.pc = pc;
    jit_state.nzcv = init.nzcv;
    let mut flat = regs::arch_to_flat(&jit_state);
    flat[REG_JIT_MEM_READ] = addr_mem_read as *const () as u64;
    flat[REG_JIT_MEM_WRITE] = addr_mem_write as *const () as u64;

    let _exit = unsafe { (block.entry)(flat.as_mut_ptr(), std::ptr::null_mut()) };
    regs::flat_to_arch(&mut flat, &mut jit_state);

    assert_eq!(jit_state.x, interp_state.x, "[{label}] X register mismatch");
    assert_eq!(jit_state.sp, interp_state.sp, "[{label}] SP mismatch");
    assert_eq!(jit_state.pc, interp_state.pc, "[{label}] PC mismatch");
    assert_eq!(jit_state.nzcv, interp_state.nzcv, "[{label}] NZCV mismatch");
}

// ── Data Processing — Immediate ────────────────────────────────────────────

#[test]
fn stencil_vs_interp_add_imm() {
    let mut init = InitState::default();
    init.x[1] = 100;
    assert_stencil_matches_interpreter(0x91010820, 0x1000, &init, "ADD X0, X1, #66");
}

#[test]
fn stencil_vs_interp_sub_imm() {
    let mut init = InitState::default();
    init.x[0] = 200;
    assert_stencil_matches_interpreter(0xd1010400, 0x1000, &init, "SUB X0, X0, #65");
}

#[test]
fn stencil_vs_interp_movz() {
    assert_stencil_matches_interpreter(
        0xd283600c,
        0x400100,
        &InitState::default(),
        "MOVZ X12, #0x1B00",
    );
}

#[test]
fn stencil_vs_interp_movn() {
    assert_stencil_matches_interpreter(0x92800020, 0x400100, &InitState::default(), "MOVN X0, #1");
}

#[test]
fn stencil_vs_interp_and_imm() {
    let mut init = InitState::default();
    init.x[0] = 0xFF;
    // AND X0, X0, #0xF  — bitmask encoding for 0xF
    assert_stencil_matches_interpreter(0x92400c00, 0x1000, &init, "AND X0, X0, #0xF");
}

#[test]
fn stencil_vs_interp_orr_imm() {
    let mut init = InitState::default();
    init.x[0] = 0xFF00;
    assert_stencil_matches_interpreter(0xb2401c00, 0x1000, &init, "ORR X0, X0, #0xFF");
}

// ── Data Processing — Register ─────────────────────────────────────────────

#[test]
fn stencil_vs_interp_add_reg() {
    let mut init = InitState::default();
    init.x[1] = 10;
    init.x[2] = 20;
    assert_stencil_matches_interpreter(0x8b020020, 0x1000, &init, "ADD X0, X1, X2");
}

#[test]
fn stencil_vs_interp_sub_reg() {
    let mut init = InitState::default();
    init.x[1] = 100;
    init.x[2] = 30;
    assert_stencil_matches_interpreter(0xcb020020, 0x1000, &init, "SUB X0, X1, X2");
}

#[test]
fn stencil_vs_interp_and_reg() {
    let mut init = InitState::default();
    init.x[0] = 0xFF;
    init.x[1] = 0x0F;
    assert_stencil_matches_interpreter(0x8a010000, 0x1000, &init, "AND X0, X0, X1");
}

#[test]
fn stencil_vs_interp_orr_reg() {
    let mut init = InitState::default();
    init.x[0] = 0xF0;
    init.x[1] = 0x0F;
    assert_stencil_matches_interpreter(0xaa010000, 0x1000, &init, "ORR X0, X0, X1");
}

// ── Flag-setting ops (ADDS/SUBS) — task 11 verification ─────────────────────

#[test]
fn stencil_vs_interp_adds_imm_zero() {
    let mut init = InitState::default();
    init.x[0] = 0;
    // ADDS X0, X0, #0 → result=0, Z=1
    assert_stencil_matches_interpreter(0xb1000000, 0x1000, &init, "ADDS X0, X0, #0 (zero)");
}

#[test]
fn stencil_vs_interp_adds_imm_negative() {
    let mut init = InitState::default();
    init.x[0] = 0x8000_0000_0000_0000;
    // ADDS X0, X0, #1 → N=1 (MSB set)
    assert_stencil_matches_interpreter(0xb1000400, 0x1000, &init, "ADDS X0, X0, #1 (neg result)");
}

#[test]
fn stencil_vs_interp_adds_signed_overflow() {
    let mut init = InitState::default();
    init.x[0] = 0x7FFF_FFFF_FFFF_FFFF;
    // ADDS X0, X0, #1 → V=1 (signed overflow)
    assert_stencil_matches_interpreter(0xb1000400, 0x1000, &init, "ADDS X0, X0, #1 (overflow)");
}

#[test]
fn stencil_vs_interp_subs_imm_borrow() {
    let mut init = InitState::default();
    init.x[0] = 0;
    // SUBS X0, X0, #1 → C=0 (borrow), N=1
    assert_stencil_matches_interpreter(0xf1000400, 0x1000, &init, "SUBS X0, X0, #1 (borrow)");
}

#[test]
fn stencil_vs_interp_subs_imm_equal() {
    let mut init = InitState::default();
    init.x[0] = 42;
    // SUBS X0, X0, #42 → Z=1, C=1 (no borrow)
    assert_stencil_matches_interpreter(0xf100a800, 0x1000, &init, "SUBS X0, X0, #42 (equal)");
}

#[test]
fn stencil_vs_interp_adds_reg_carry() {
    let mut init = InitState::default();
    init.x[0] = u64::MAX;
    init.x[1] = 1;
    // ADDS X0, X0, X1 → C=1 (unsigned overflow)
    assert_stencil_matches_interpreter(0xab010000, 0x1000, &init, "ADDS X0, X0, X1 (carry)");
}

#[test]
fn stencil_vs_interp_subs_reg_signed_overflow() {
    let mut init = InitState::default();
    init.x[0] = 0x8000_0000_0000_0000; // MIN_SIGNED
    init.x[1] = 1;
    // SUBS X0, X0, X1 → V=1 (signed underflow)
    assert_stencil_matches_interpreter(
        0xeb010000,
        0x1000,
        &init,
        "SUBS X0, X0, X1 (signed underflow)",
    );
}

// ── Branches ────────────────────────────────────────────────────────────────

#[test]
fn stencil_vs_interp_b() {
    // B #0x100
    assert_stencil_matches_interpreter(0x14000040, 0x2000, &InitState::default(), "B #0x100");
}

#[test]
fn stencil_vs_interp_bl() {
    // BL #0x100
    assert_stencil_matches_interpreter(0x94000040, 0x2000, &InitState::default(), "BL #0x100");
}

#[test]
fn stencil_vs_interp_cbz_taken() {
    let init = InitState::default(); // X0=0
                                     // CBZ X0, #0x10
    assert_stencil_matches_interpreter(0xb4000080, 0x3000, &init, "CBZ X0, #0x10 (taken)");
}

#[test]
fn stencil_vs_interp_cbz_not_taken() {
    let mut init = InitState::default();
    init.x[0] = 1;
    // CBZ X0, #0x10
    assert_stencil_matches_interpreter(0xb4000080, 0x3000, &init, "CBZ X0, #0x10 (not taken)");
}

#[test]
fn stencil_vs_interp_bcond_eq_taken() {
    let mut init = InitState::default();
    init.nzcv = 0x4000_0000; // Z=1
                             // B.EQ #0x20
    assert_stencil_matches_interpreter(0x54000100, 0x4000, &init, "B.EQ #0x20 (Z=1, taken)");
}

#[test]
fn stencil_vs_interp_bcond_eq_not_taken() {
    let init = InitState::default(); // Z=0
                                     // B.EQ #0x20
    assert_stencil_matches_interpreter(0x54000100, 0x4000, &init, "B.EQ #0x20 (Z=0, not taken)");
}

#[test]
fn stencil_vs_interp_cmp_does_not_clobber_sp() {
    let mut init = InitState::default();
    init.x[0] = 0x1234;
    init.x[1] = 0x1234;
    init.sp = 0x7fff_ffff_ff00;
    assert_stencil_matches_interpreter(0xeb01001f, 0x4100, &init, "CMP X0, X1");
}

#[test]
fn stencil_vs_interp_tst_does_not_clobber_sp() {
    let mut init = InitState::default();
    init.x[0] = 0x55aa;
    init.x[1] = 0xff00;
    init.sp = 0x7fff_ffff_fe00;
    assert_stencil_matches_interpreter(0xea01001f, 0x4200, &init, "TST X0, X1");
}

#[test]
fn stencil_vs_interp_csel_ls_taken() {
    let mut init = InitState::default();
    init.x[2] = 0x1111;
    init.x[27] = 0x2222;
    init.nzcv = 0x4000_0000; // Z=1 => LS taken
    assert_stencil_matches_interpreter(0x9a9b9042, 0x4300, &init, "CSEL X2, X2, X27, LS");
}

#[test]
fn stencil_vs_interp_csel_ls_not_taken() {
    let mut init = InitState::default();
    init.x[2] = 0x1111;
    init.x[27] = 0x2222;
    init.nzcv = 0x2000_0000; // C=1, Z=0 => LS false
    assert_stencil_matches_interpreter(0x9a9b9042, 0x4300, &init, "CSEL X2, X2, X27, LS");
}

#[test]
fn stencil_vs_interp_bcond_gt_taken() {
    let mut init = InitState::default();
    init.nzcv = 0; // Z=0, N=0, V=0 => GT taken
    assert_stencil_matches_interpreter(0x5400052c, 0x4400, &init, "B.GT");
}

#[test]
fn stencil_vs_interp_ldr_sp_base_uses_sp_slot() {
    let mut init = InitState::default();
    init.sp = 0x7fff_ffff_f000;
    assert_stencil_matches_interpreter_with_mem(
        0xf9404be0,
        0x4500,
        &init,
        || AddrMem,
        "LDR X0, [SP, #144]",
    );
}

// ── SBFM/UBFM ──────────────────────────────────────────────────────────────

#[test]
fn stencil_vs_interp_ubfm_lsr() {
    let mut init = InitState::default();
    init.x[0] = 0xFF00;
    // LSR X0, X0, #4 = UBFM X0, X0, #4, #63
    assert_stencil_matches_interpreter(0xd344fc00, 0x1000, &init, "LSR X0, X0, #4");
}

#[test]
fn stencil_vs_interp_ubfm_lsr_nonzero_low_bits() {
    // Regression: old stencil used ROR instead of SHR, wrapping low bits to top
    let mut init = InitState::default();
    init.x[0] = 0x4F4C; // low 6 bits = 0x0C, nonzero
                        // LSR X0, X0, #6 = UBFM X0, X0, #6, #63
    assert_stencil_matches_interpreter(
        0xd346fc00,
        0x1000,
        &init,
        "LSR X0, X0, #6 (nonzero low bits)",
    );
}

#[test]
fn stencil_vs_interp_ubfm_lsr_all_ones() {
    let mut init = InitState::default();
    init.x[0] = 0xFFFFFFFFFFFFFFFF;
    // LSR X0, X0, #4 = UBFM X0, X0, #4, #63
    assert_stencil_matches_interpreter(0xd344fc00, 0x1000, &init, "LSR X0, X0, #4 (all ones)");
}

#[test]
fn stencil_vs_interp_ubfm_ubfx() {
    // UBFX X0, X0, #4, #8 = UBFM X0, X0, #4, #11 (extract bits[11:4])
    let mut init = InitState::default();
    init.x[0] = 0xDEADBEEF;
    assert_stencil_matches_interpreter(0xd3442c00, 0x1000, &init, "UBFX X0, X0, #4, #8");
}

#[test]
fn stencil_vs_interp_ubfm_lsl() {
    // LSL X0, X1, #3 = UBFM X0, X1, #61, #60 (imms < immr)
    let mut init = InitState::default();
    init.x[1] = 0xCAFE;
    assert_stencil_matches_interpreter(0xd37df020, 0x1000, &init, "LSL X0, X1, #3");
}

#[test]
fn stencil_vs_interp_ubfm_uxtb() {
    // UXTB X0, X1 = UBFM X0, X1, #0, #7
    let mut init = InitState::default();
    init.x[1] = 0xDEADBEEF_CAFEBABE;
    assert_stencil_matches_interpreter(0xd3401c20, 0x1000, &init, "UXTB X0, X1");
}

#[test]
fn stencil_vs_interp_sbfm_asr() {
    // ASR X0, X0, #4 = SBFM X0, X0, #4, #63
    let mut init = InitState::default();
    init.x[0] = 0x8000000000000000; // MSB set
    assert_stencil_matches_interpreter(0x9344fc00, 0x1000, &init, "ASR X0, X0, #4");
}

#[test]
fn stencil_vs_interp_sbfm_sxtb() {
    // SXTB X0, X1 = SBFM X0, X1, #0, #7
    let mut init = InitState::default();
    init.x[1] = 0x80; // negative byte
    assert_stencil_matches_interpreter(0x93401c20, 0x1000, &init, "SXTB X0, X1");
}

#[test]
fn stencil_vs_interp_sbfm_sbfiz() {
    // SBFIZ X0, X1, #4, #8 = SBFM X0, X1, #60, #7 (imms < immr)
    let mut init = InitState::default();
    init.x[1] = 0xFF; // all-ones byte, sign bit set
    assert_stencil_matches_interpreter(0x937c1c20, 0x1000, &init, "SBFIZ X0, X1, #4, #8");
}

// ── Multiply ────────────────────────────────────────────────────────────────

#[test]
fn stencil_vs_interp_madd() {
    let mut init = InitState::default();
    init.x[1] = 6;
    init.x[2] = 7;
    init.x[3] = 0;
    // MADD X0, X1, X2, X3 = X0 = X3 + X1*X2 = 42
    assert_stencil_matches_interpreter(0x9b020c20, 0x1000, &init, "MADD X0, X1, X2, X3");
}

// ── Sweep test: ADDS with various initial values ────────────────────────────

#[test]
fn stencil_vs_interp_adds_sweep() {
    let values = [
        0u64,
        1,
        u64::MAX,
        0x7FFF_FFFF_FFFF_FFFF,
        0x8000_0000_0000_0000,
        42,
        0xFFFF_FFFF,
        0x1_0000_0000,
    ];
    for &v in &values {
        let mut init = InitState::default();
        init.x[0] = v;
        assert_stencil_matches_interpreter(
            0xb1000400, // ADDS X0, X0, #1
            0x4005c4,
            &init,
            &format!("ADDS X0, X0, #1 with X0={v:#x}"),
        );
    }
}

#[test]
fn stencil_vs_interp_subs_sweep() {
    let values = [
        0u64,
        1,
        2,
        u64::MAX,
        0x7FFF_FFFF_FFFF_FFFF,
        0x8000_0000_0000_0000,
        42,
    ];
    for &v in &values {
        let mut init = InitState::default();
        init.x[0] = v;
        assert_stencil_matches_interpreter(
            0xf1000400, // SUBS X0, X0, #1
            0x4005c4,
            &init,
            &format!("SUBS X0, X0, #1 with X0={v:#x}"),
        );
    }
}

// ── Load/Store Pair ───────────────────────────────────────────────────────

#[test]
fn stencil_vs_interp_ldp_x19_x20_sp_16() {
    // LDP X19, X20, [SP, #16]  raw=0xa94153f3
    let mut init = InitState::default();
    init.sp = 0x1000;
    assert_stencil_matches_interpreter_with_mem(
        0xa94153f3,
        0x2000,
        &init,
        || AddrMem,
        "LDP X19, X20, [SP, #16]",
    );
}

#[test]
fn stencil_vs_interp_stp_x29_x30_sp_neg16_pre() {
    // STP X29, X30, [SP, #-16]! — pre-index, should be rejected (complex addressing)
    let insn = helm_arch::aarch64_decode(0xa9bf7bfd, 0x2000).unwrap();
    match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Rejected(_)) | None => {} // expected
        Some(data::StencilLookup::Found(_)) => panic!("pre-index STP should be rejected"),
    }
}

#[test]
fn stencil_vs_interp_ldp_x0_x1_x2_0() {
    // LDP X0, X1, [X2, #0]  raw=0xa9400440
    let mut init = InitState::default();
    init.x[2] = 0x2000;
    assert_stencil_matches_interpreter_with_mem(
        0xa9400440,
        0x3000,
        &init,
        || AddrMem,
        "LDP X0, X1, [X2, #0]",
    );
}

// ── W-Register (sf=0) zero-extension ──────────────────────────────────────
//
// For sf=0 instructions the stencil runs the 64-bit template and the compiler
// emits a zero-extension epilogue to clear the upper 32 bits of Rd.
//
// The stencil test framework calls block.entry(flat.as_mut_ptr()) directly
// without loading pinned host registers from flat first. Pinned guest registers
// (X0-X4, X19, X20, X30, SP, NZCV — see regs::DEFAULT_BINDING) live in host
// registers during a real dispatch, not in flat memory, so the pinned-register
// W-rezero path (`mov r32d, r32d`) would operate on stale host register values
// in unit tests. To keep tests self-contained, all W-register tests below use
// destination registers that are NOT pinned (slots 5-18, 21-28): their live
// value is always in flat[slot], and the spilled-path W-rezero (memory clear)
// works correctly without any prologue setup.
//
// The pinned-register path is verified end-to-end by the jit-verify integration
// test (`l4re_jit_debug.py --kernel ... --gic-version v2 --smp 4`).

fn w_reg_encode(sf0_raw: u32, new_rd: u32, new_rn: u32) -> u32 {
    // Replace Rd[4:0] and Rn[9:5] in a pre-encoded sf=0 instruction.
    (sf0_raw & !0x3FF) | ((new_rn & 0x1F) << 5) | (new_rd & 0x1F)
}

#[test]
fn stencil_vs_interp_add_imm_w() {
    let mut init = InitState::default();
    // X6 (slot 6) is not pinned — W-rezero uses spilled path (flat memory).
    // Set upper 32 bits of X7 to verify the W-result is zero-extended.
    init.x[7] = 0xDEAD_BEEF_0000_0064; // Rn=W7
                                       // ADD W6, W7, #1  — re-encode 0x11000420 with Rn=7, Rd=6:
                                       // sf=0 AddImm: bits[4:0]=Rd, bits[9:5]=Rn; base 0x11000000 | imm12=1<<10=0x400
    let raw = 0x110004_00u32 | (7 << 5) | 6; // 0x110004e6
    assert_stencil_matches_interpreter(raw, 0x1000, &init, "ADD W6, W7, #1");
}

#[test]
fn stencil_vs_interp_sub_imm_w() {
    let mut init = InitState::default();
    init.x[7] = 100; // Rn=W7 (not pinned)
                     // SUB W6, W7, #10  (sf=0, imm12=10<<10=0x2800) re-encoded
    let raw = 0x510028_00u32 | (7 << 5) | 6; // Rn=7, Rd=6
    assert_stencil_matches_interpreter(raw, 0x1000, &init, "SUB W6, W7, #10");
}

#[test]
fn stencil_vs_interp_orr_reg_w() {
    let mut init = InitState::default();
    init.x[7] = 0xAA; // Rn=W7
    init.x[8] = 0x55; // Rm=W8 (W8 not pinned; slot 8)
                      // ORR W6, W7, W8  — base ORR-reg sf=0: 0x2a000000 | Rm<<16 | Rn<<5 | Rd
    let raw: u32 = 0x2a000000 | (8 << 16) | (7 << 5) | 6;
    assert_stencil_matches_interpreter(raw, 0x1000, &init, "ORR W6, W7, W8");
}

#[test]
fn stencil_vs_interp_movz_w() {
    // MOVZ W6, #0x1234  — base 0x52800000 | imm16<<5 | Rd
    let raw: u32 = 0x52800000 | (0x1234 << 5) | 6;
    assert_stencil_matches_interpreter(raw, 0x1000, &InitState::default(), "MOVZ W6, #0x1234");
}

#[test]
fn stencil_vs_interp_and_imm_w() {
    let mut init = InitState::default();
    init.x[7] = 0xFFFF_FFFF_FFFF_00FF; // Rn=W7 (not pinned)
                                       // AND W6, W7, #0xFF  — base AND-imm sf=0: 0x12000000 | N=0,immr=0,imms=7 | Rn<<5 | Rd
                                       // imms=7=0b000111, immr=0: encoding bits[22:10] = 0b0_000000_000111 = 0x1C
    let raw: u32 = 0x121f01e0 & !0x3FF | (7 << 5) | 6; // Rn=7, Rd=6
    assert_stencil_matches_interpreter(raw, 0x1000, &init, "AND W6, W7, #0xFF");
}

#[test]
fn stencil_vs_interp_w_upper_bits_cleared() {
    // Verify upper 32 bits are zeroed: set X6 to all-ones, ADD W6, W6, #1 → must give 0.
    // Uses Rd=Rn=6 (slot 6, not pinned).
    let mut init = InitState::default();
    init.x[6] = 0xFFFF_FFFF_FFFF_FFFF;
    // ADD W6, W6, #1  (sf=0, imm12=1, Rn=6, Rd=6)
    let raw: u32 = 0x11000400 | (6 << 5) | 6; // 0x110004c6
    assert_stencil_matches_interpreter(raw, 0x1000, &init, "ADD W6, W6, #1 (upper clear)");
}

// ── W-form opcodes that MUST stay rejected (regression guard) ─────────────
//
// These opcodes have width-dependent semantics where the 64-bit stencil
// template + post-pass W-rezero diverges from real W-form behavior. Letting
// them through silently corrupts results — see the L4Re EL2 boot-stuck-at-PC
// 0x200 incident: a stale UBFM W-form returned 0 from a shift that should
// have produced a small positive value, syscall ABI shim branched to a bad
// target, exception → vbar+0x200 spinloop.
//
// If you intentionally want to re-enable any of these, the corresponding
// stencil_<op> body in stencil_gen/aarch64.c must first be rewritten to
// branch on `sf` (or have a separate W-form variant), and you should add a
// `stencil_vs_interp_<op>_w` test alongside the X-form one.

fn assert_w_form_rejected(raw: u32, label: &str) {
    let insn = helm_arch::aarch64_decode(raw, 0x1000).unwrap();
    assert!(!insn.sf, "{label}: test instruction is not W-form (sf=1)");
    match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Rejected(_)) => {}
        Some(data::StencilLookup::Found(_)) => {
            panic!("{label}: width-dependent W-form must be rejected, but stencil was found");
        }
        None => panic!("{label}: opcode not recognized at all (decoder issue?)"),
    }
}

#[test]
fn stencil_w_form_sdiv_rejected() {
    // SDIV W0, W1, W2 — sf=0, base 0x1AC00C00 | Rm<<16 | Rn<<5 | Rd
    let raw: u32 = 0x1AC00C00 | (2 << 16) | (1 << 5) | 0;
    assert_w_form_rejected(raw, "SDIV W0, W1, W2");
}

#[test]
fn stencil_w_form_udiv_rejected() {
    // UDIV W0, W1, W2 — sf=0, base 0x1AC00800 | Rm<<16 | Rn<<5 | Rd
    let raw: u32 = 0x1AC00800 | (2 << 16) | (1 << 5) | 0;
    assert_w_form_rejected(raw, "UDIV W0, W1, W2");
}

#[test]
fn stencil_w_form_ubfm_rejected() {
    // LSL W0, W1, #20 → UBFM W0, W1, #12, #11  (immr=12, imms=11, sf=0, N=0)
    // Encoding: 0x53000000 | immr<<16 | imms<<10 | Rn<<5 | Rd
    let raw: u32 = 0x53000000 | (12 << 16) | (11 << 10) | (1 << 5) | 0;
    assert_w_form_rejected(raw, "LSL W0, W1, #20 (UBFM)");
}

#[test]
fn stencil_w_form_sbfm_rejected() {
    // ASR W0, W1, #4 → SBFM W0, W1, #4, #31  (immr=4, imms=31, sf=0, N=0)
    let raw: u32 = 0x13000000 | (4 << 16) | (31 << 10) | (1 << 5) | 0;
    assert_w_form_rejected(raw, "ASR W0, W1, #4 (SBFM)");
}

// ── Regressions from the L4Re FS boot divergence (issue #678) ──────────────
//
// These are the exact encodings `jit-verify` flagged during an L4Re boot,
// replayed as single-block differential tests. Each one is a real block the
// guest executed, not a synthesised encoding.

#[test]
fn stencil_vs_interp_csinc_wzr_wzr_eq_z_clear() {
    // 0xffff4000b6d8: CSINC W0, WZR, WZR, EQ  (i.e. CSET W0, NE)
    // With Z=0 the condition is not taken, so W0 = WZR + 1 = 1.
    let mut init = InitState::default();
    init.nzcv = 0; // Z=0
    init.x[0] = 0xDEAD_BEEF; // must be overwritten either way
    assert_stencil_matches_interpreter(0x1a9f07e0, 0x1000, &init, "CSET W0, NE (Z=0)");
}

#[test]
fn stencil_vs_interp_csinc_wzr_wzr_eq_z_set() {
    // Same instruction with Z=1: condition taken, so W0 = WZR = 0.
    let mut init = InitState::default();
    init.nzcv = 0x4000_0000; // Z=1
    init.x[0] = 0xDEAD_BEEF;
    assert_stencil_matches_interpreter(0x1a9f07e0, 0x1000, &init, "CSET W0, NE (Z=1)");
}

#[test]
fn stencil_vs_interp_csinv_w0_w0_wzr_eq() {
    // 0x4101009c: CSINV W0, W0, WZR, EQ -- taken => W0, else ~WZR = 0xFFFFFFFF.
    for (nzcv, label) in [(0u32, "Z=0"), (0x4000_0000, "Z=1")] {
        let mut init = InitState::default();
        init.nzcv = nzcv;
        init.x[0] = 0;
        assert_stencil_matches_interpreter(
            0x5a9f0000,
            0x1000,
            &init,
            &format!("CSINV W0, W0, WZR, EQ ({label})"),
        );
    }
}

#[test]
fn stencil_vs_interp_cmp_reg_sets_z_for_equal_operands() {
    // 0x41010098: CMP X0, X2 (SUBS XZR, X0, X2). Rd is XZR, so the only
    // architectural effect is NZCV -- which is exactly what the following
    // conditional select consumes.
    for (a, b, label) in [
        (1u64, 1u64, "equal"),
        (0x4102_6535, 0u64, "nonzero vs zero"),
        (0u64, 1u64, "borrow"),
        (u64::MAX, 1u64, "wrap"),
    ] {
        let mut init = InitState::default();
        init.x[0] = a;
        init.x[2] = b;
        init.nzcv = 0xF000_0000; // start with every flag set, so a stale
                                 // NZCV cannot masquerade as a correct one
        assert_stencil_matches_interpreter(
            0xeb02001f,
            0x1000,
            &init,
            &format!("CMP X0, X2 ({label})"),
        );
    }
}

#[test]
fn stencil_vs_interp_cmp_imm_zero_sets_z() {
    // 0x41001838: CMP X1, #0 (SUBS XZR, X1, #0).
    for (val, label) in [(0u64, "zero"), (0x4102_6535, "nonzero")] {
        let mut init = InitState::default();
        init.x[1] = val;
        init.nzcv = 0xF000_0000;
        assert_stencil_matches_interpreter(
            0xf100003f,
            0x1000,
            &init,
            &format!("CMP X1, #0 ({label})"),
        );
    }
}

#[test]
fn stencil_vs_interp_ldpsw_sign_extends() {
    // 0xffff40055cd8: LDPSW X0, X3, [X0, #8]. Each 32-bit word loaded must be
    // sign-extended to 64 bits; a 32-bit LDP zero-extends, which is the defect.
    let mut init = InitState::default();
    init.x[0] = 0xFFFF_FFFF_FFFD_1478;
    assert_stencil_matches_interpreter_with_mem(
        0x69410c00,
        0x1000,
        &init,
        || AddrMem,
        "LDPSW X0, X3, [X0, #8]",
    );
}

#[test]
fn stencil_vs_interp_cond_select_all_condition_codes() {
    // Every ARM condition code against every NZCV combination, for each of
    // the four conditional-select opcodes. `cond == 0` (EQ) was wrong for all
    // 16 NZCV values and every opcode (issue #678) with no test to catch it:
    // the suite only covered LS, whose non-zero encoding hid the defect.
    let forms: [(u32, &str); 4] = [
        (0x1a9f_07e0, "CSINC W0, WZR, WZR"), // cond in bits[15:12]
        (0x5a9f_0000, "CSINV W0, W0, WZR"),
        (0x9a81_0041, "CSEL X1, X2, X1"),
        (0xda81_0441, "CSNEG X1, X2, X1"),
    ];
    for (base, name) in forms {
        for cond in 0u32..16 {
            let raw = (base & !(0xF << 12)) | (cond << 12);
            for nzcv in 0u32..16 {
                let mut init = InitState::default();
                init.nzcv = nzcv << 28;
                init.x[0] = 0xDEAD_BEEF;
                init.x[1] = 0x4102_6535;
                init.x[2] = 0x4101_3805;
                assert_stencil_matches_interpreter(
                    raw,
                    0x1000,
                    &init,
                    &format!("{name}, cond={cond} nzcv={:#x}", nzcv << 28),
                );
            }
        }
    }
}

#[test]
fn stencil_vs_interp_and_imm_high_bits_set() {
    // 0xffff4001d4e4: AND X0, X0, #0xFFFFFFFFFFFFFFFD -- a logical immediate
    // whose upper 32 bits are all ones. Patched through a zero-extending
    // R_X86_64_32 relocation it becomes 0x00000000FFFFFFFD and silently
    // truncates the operand (issue #678).
    let mut init = InitState::default();
    init.x[0] = 0x0000_FFFF_4009_6138;
    assert_stencil_matches_interpreter(0x927ef800, 0x1000, &init, "AND X0, X0, #~2");
}

#[test]
fn stencil_vs_interp_logical_imm_wide_masks() {
    // Sweep the logical-immediate opcodes over masks that do and do not fit in
    // 32 bits, in both the zero- and sign-extended readings. Any encoding the
    // stencil cannot represent must be *rejected*, never miscompiled -- which
    // is what `assert_stencil_matches_interpreter` checks (it skips on reject).
    let cases: [(u32, &str); 4] = [
        (0x927ef800, "AND X0, X0, #0xFFFFFFFFFFFFFFFD"),
        (0x9240ffe0, "AND X0, XZR, #0xFFFFFFFF"),
        (0xb27ef800, "ORR X0, X0, #0xFFFFFFFFFFFFFFFD"),
        (0xf27ef800, "ANDS X0, X0, #0xFFFFFFFFFFFFFFFD"),
    ];
    for (raw, label) in cases {
        let mut init = InitState::default();
        init.x[0] = 0x0000_FFFF_4009_6138;
        init.nzcv = 0xF000_0000;
        assert_stencil_matches_interpreter(raw, 0x1000, &init, label);
    }
}

// ── Faulting accesses (issue #698) ─────────────────────────────────────────
//
// A load or store whose helper reports a fault must exit the block with
// `EXIT_EXCEPTION` and `PC` on the faulting instruction, having committed
// none of that instruction's register writes. Anything else and the guest
// runs on past a fault its handler never saw.

extern "C" fn faulting_mem_read(_mem: *mut u8, _addr: u64, _size: u32, out: *mut u64) -> u64 {
    // Write a poison value so a stencil that ignores the status and stores
    // `val` anyway is caught rather than passing on a zero that happens to
    // match the initial register contents.
    unsafe { *out = 0xDEAD_BEEF_DEAD_BEEF };
    1
}

extern "C" fn faulting_mem_write(_mem: *mut u8, _addr: u64, _val: u64, _size: u32) -> u64 {
    1
}

/// Compile `raws` as one block and run it with the given memory helpers.
///
/// Returns `(exit_code, flat_regs)`.
fn run_block_with_helpers(
    raws: &[u32],
    pc: u64,
    init: &InitState,
    read_fn: u64,
    write_fn: u64,
) -> (u64, [u64; regs::REG_COUNT]) {
    let mut entries = Vec::new();
    let mut decoded = Vec::new();
    for (i, raw) in raws.iter().enumerate() {
        let insn_pc = pc + (i as u64) * 4;
        decoded.push(aarch64_decode(*raw, insn_pc).expect("decode"));
    }
    for (i, insn) in decoded.iter().enumerate() {
        let stencil = match data::lookup_stencil_a64(insn) {
            Some(data::StencilLookup::Found(s)) => s,
            other => panic!("no stencil for {:?}: {other:?}", insn.opcode),
        };
        let mut f = fields::extract_fields_a64(insn, pc + (i as u64) * 4);
        f.mem_read_fn = read_fn;
        f.mem_write_fn = write_fn;
        entries.push((stencil, f));
    }
    let block = compiler::compile_block(pc, &entries).expect("compile_block");

    let mut state = Aarch64ArchState::default();
    state.x[..31].copy_from_slice(&init.x);
    state.sp = init.sp;
    state.pc = pc;
    state.nzcv = init.nzcv;
    let mut flat = regs::arch_to_flat(&state);
    flat[REG_JIT_MEM_READ] = read_fn;
    flat[REG_JIT_MEM_WRITE] = write_fn;
    flat[regs::REG_JIT_RETIRED] = 0;

    let exit = unsafe { (block.entry)(flat.as_mut_ptr(), std::ptr::null_mut()) };
    (exit, flat)
}

#[test]
fn faulting_store_exits_with_exception_at_the_faulting_pc() {
    let mut init = InitState::default();
    init.x[1] = 0x1000;
    init.x[2] = 0x4000;
    // ADD X1, X1, #1 ; STR X0, [X2]
    let (exit, flat) = run_block_with_helpers(
        &[0x91000421, 0xf9000040],
        0x4000_0000,
        &init,
        addr_mem_read as *const () as u64,
        faulting_mem_write as *const () as u64,
    );

    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    // PC is the STR itself, not the block entry and not the fallthrough.
    assert_eq!(flat[regs::REG_PC], 0x4000_0004);
    // The ADD ahead of it retired; the store did not.
    assert_eq!(flat[regs::REG_JIT_RETIRED], 1);
    assert_eq!(flat[1], 0x1001);
}

#[test]
fn faulting_load_leaves_the_destination_register_untouched() {
    let mut init = InitState::default();
    init.x[0] = 0xAAAA_BBBB_CCCC_DDDD;
    init.x[2] = 0x4000;
    // LDR X0, [X2]
    let (exit, flat) = run_block_with_helpers(
        &[0xf9400040],
        0x4000_0000,
        &init,
        faulting_mem_read as *const () as u64,
        faulting_mem_write as *const () as u64,
    );

    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    assert_eq!(flat[regs::REG_PC], 0x4000_0000);
    assert_eq!(flat[regs::REG_JIT_RETIRED], 0);
    assert_eq!(flat[0], 0xAAAA_BBBB_CCCC_DDDD, "Rd must not be committed");
}

#[test]
fn faulting_load_pair_commits_neither_register() {
    let mut init = InitState::default();
    init.x[0] = 0x1111_1111_1111_1111;
    init.x[1] = 0x2222_2222_2222_2222;
    init.x[2] = 0x4000;
    // LDP X0, X1, [X2]
    let (exit, flat) = run_block_with_helpers(
        &[0xa9400440],
        0x4000_0000,
        &init,
        faulting_mem_read as *const () as u64,
        faulting_mem_write as *const () as u64,
    );

    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    assert_eq!(flat[0], 0x1111_1111_1111_1111);
    assert_eq!(flat[1], 0x2222_2222_2222_2222);
}

#[test]
fn successful_access_still_ends_the_block_normally() {
    // The fault check must not misfire on a helper that reports success:
    // `MEM_OK` is zero and the trampoline falls through to the usual
    // end-of-block epilogue.
    let mut init = InitState::default();
    init.x[2] = 0x4000;
    let (exit, flat) = run_block_with_helpers(
        &[0xf9400040], // LDR X0, [X2]
        0x4000_0000,
        &init,
        addr_mem_read as *const () as u64,
        addr_mem_write as *const () as u64,
    );

    assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
    assert_eq!(flat[regs::REG_PC], 0x4000_0004);
    assert_eq!(flat[regs::REG_JIT_RETIRED], 1);
    assert_eq!(flat[0], 0x4000); // AddrMem returns the address
}

#[test]
fn every_memory_stencil_reports_faults() {
    // A load/store template that still swallows the helper's status would
    // compile into a block with no fault exit at all, which is exactly the
    // shape issue #698 describes. Check the flag at its source rather than
    // exercising all twenty at runtime.
    let raws: [(u32, &str); 20] = [
        (0xf9400040, "LDR X0, [X2]"),
        (0xb9400040, "LDR W0, [X2]"),
        (0x79400040, "LDRH W0, [X2]"),
        (0x39400040, "LDRB W0, [X2]"),
        (0xb9800040, "LDRSW X0, [X2]"),
        (0x79800040, "LDRSH X0, [X2]"),
        (0x39800040, "LDRSB X0, [X2]"),
        (0xf9000040, "STR X0, [X2]"),
        (0xb9000040, "STR W0, [X2]"),
        (0x79000040, "STRH W0, [X2]"),
        (0x39000040, "STRB W0, [X2]"),
        (0xf8400040, "LDUR X0, [X2]"),
        (0xb8400040, "LDUR W0, [X2]"),
        (0xf8000040, "STUR X0, [X2]"),
        (0xb8000040, "STUR W0, [X2]"),
        (0xa9400440, "LDP X0, X1, [X2]"),
        (0x29400440, "LDP W0, W1, [X2]"),
        (0x69400440, "LDPSW X0, X1, [X2]"),
        (0xa9000440, "STP X0, X1, [X2]"),
        (0x29000440, "STP W0, W1, [X2]"),
    ];
    for (raw, label) in raws {
        let insn = aarch64_decode(raw, 0x1000).unwrap_or_else(|e| panic!("[{label}] decode: {e}"));
        let stencil = match data::lookup_stencil_a64(&insn) {
            Some(data::StencilLookup::Found(s)) => s,
            other => panic!("[{label}] expected a stencil, got {other:?}"),
        };
        assert!(stencil.can_fault, "[{label}] stencil must report faults");
        assert!(
            !stencil.is_leaf,
            "[{label}] fault-reporting stencils must go through the trampoline"
        );
    }
}

#[test]
fn w_form_stores_do_not_truncate_their_source_register() {
    // The sf=0 upper-half re-zero exists so a W-form *result* zero-extends.
    // A store has no result: the AArch64 encoding puts the transferred
    // register in the Rd field, so re-zeroing it truncated a live register --
    // `STR W0, [X2]` used to leave X0 as its low 32 bits.
    let cases: [(u32, &str); 5] = [
        (0xb9000040, "STR W0, [X2]"),
        (0x79000040, "STRH W0, [X2]"),
        (0x39000040, "STRB W0, [X2]"),
        (0xb8000040, "STUR W0, [X2]"),
        (0x29000440, "STP W0, W1, [X2]"),
    ];
    for (raw, label) in cases {
        let mut init = InitState::default();
        init.x[0] = 0xAAAA_BBBB_CCCC_DDDD;
        init.x[1] = 0x1111_2222_3333_4444;
        init.x[2] = 0x4000;
        let (exit, flat) = run_block_with_helpers(
            &[raw],
            0x4000_0000,
            &init,
            addr_mem_read as *const () as u64,
            addr_mem_write as *const () as u64,
        );
        assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK, "[{label}]");
        assert_eq!(flat[0], 0xAAAA_BBBB_CCCC_DDDD, "[{label}] X0 clobbered");
        assert_eq!(flat[1], 0x1111_2222_3333_4444, "[{label}] X1 clobbered");
    }
}

#[test]
fn w_form_loads_still_zero_extend_the_destination() {
    // The guard added for stores must not disarm the re-zero where it is
    // load-bearing: a W-form load clears the upper half of Rd.
    let mut init = InitState::default();
    init.x[0] = 0xAAAA_BBBB_CCCC_DDDD;
    init.x[2] = 0x4000;
    let (exit, flat) = run_block_with_helpers(
        &[0xb9400040], // LDR W0, [X2]
        0x4000_0000,
        &init,
        addr_mem_read as *const () as u64,
        addr_mem_write as *const () as u64,
    );
    assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
    assert_eq!(flat[0], 0x4000);
}

// ── FS-mode SVC ────────────────────────────────────────────────────────────

/// Issue #105: each block was finalized into its own mmap (stencil MmapBuffer), so every
/// block occupied at least one page and cost an mmap+mprotect, and every
/// chain patch an mprotect pair. Packed blocks in one arena share pages.
#[test]
fn stencil_small_blocks_compiled_back_to_back_share_a_page() {
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    let mut backend = StencilBackend::new_aarch64();
    let add = aarch64_decode(0x91000421, 0x1000).expect("decode ADD");
    let a = backend.compile_block(0x1000, &[add]).expect("first block");
    let b = backend.compile_block(0x2000, &[add]).expect("second block");
    let (pa, pb) = (a.entry as usize, b.entry as usize);
    assert_eq!(
        pa & !0xfff,
        pb & !0xfff,
        "blocks do not share a page: {pa:#x} vs {pb:#x}"
    );
}

#[test]
fn fs_mode_svc_is_left_to_the_interpreter() {
    // `stencil_svc` implements the SE contract: return EXIT_SYSCALL and let
    // the engine dispatch the call. In FS mode that turns a guest syscall
    // into an engine-level stop instead of an entry into the guest's
    // exception vector, which is how L4Linux userspace used to end the run.
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    let svc = aarch64_decode(0xd4000001, 0x1000).expect("decode SVC #0");
    let mut backend = StencilBackend::new_aarch64();

    backend.set_system_mode(false);
    assert!(
        backend.compile_block(0x1000, &[svc]).is_some(),
        "SE mode still compiles SVC"
    );

    backend.set_system_mode(true);
    assert!(backend.compile_block(0x1000, &[svc]).is_none());
    assert_eq!(
        backend.last_reject_reason(),
        Some(data::reject::SVC_FS_MODE)
    );
}

#[test]
fn fs_mode_svc_truncates_a_block_rather_than_rejecting_it() {
    // An SVC part-way through a block is not a reason to give up on the
    // instructions ahead of it: compile those and let the next dispatch
    // start at the SVC.
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    let insns = [
        aarch64_decode(0x91000421, 0x1000).expect("decode ADD"),
        aarch64_decode(0xd4000001, 0x1004).expect("decode SVC"),
    ];
    let mut backend = StencilBackend::new_aarch64();
    backend.set_system_mode(true);

    let block = backend.compile_block(0x1000, &insns).expect("compiled");
    assert_eq!(block.insn_count, 1);
}

// ── Shifted-register ADD/SUB: reg 31 is XZR, not SP (issue #701) ───────────
//
// AArch64 spells register 31 as SP in some encodings and XZR in others, and
// ADD/SUB span both: the *immediate* and *extended-register* forms read SP,
// the *shifted-register* form reads XZR. Field extraction lumped `AddReg` and
// `SubReg` in with the SP-reading forms, so `NEG X0, X0` -- which is
// `SUB X0, XZR, X0`, and which compilers emit constantly -- became
// `SUB X0, SP, X0`. It only shows up once SP holds something interesting, and
// then it produces a plausible-looking pointer instead of a small negative
// number, which is why L4Linux got as far as a page fault rather than an
// immediate crash.

#[test]
fn stencil_vs_interp_neg_reads_xzr_not_sp() {
    // 0xcb0003e0: SUB X0, XZR, X0 (the NEG X0, X0 alias) — caught at
    // 0x813154b4 in an L4Linux boot, with SP = 0x81763cd0 and X0 = 16:
    // the interpreter produced -16, the JIT produced SP - 16 = 0x81763cc0.
    let mut init = InitState::default();
    init.x[0] = 16;
    assert_stencil_matches_interpreter(0xcb0003e0, 0x1000, &init, "NEG X0, X0");
}

#[test]
fn stencil_vs_interp_add_shifted_reg_reads_xzr_not_sp() {
    // 0x8b0103e2: ADD X2, XZR, X1 — the add side of the same encoding split.
    let mut init = InitState::default();
    init.x[1] = 0x1234;
    assert_stencil_matches_interpreter(0x8b0103e2, 0x1000, &init, "ADD X2, XZR, X1");
}

#[test]
fn stencil_vs_interp_sub_shifted_reg_discards_writes_to_xzr() {
    // 0xcb02003f: SUB XZR, X1, X2. Reg 31 in the destination is XZR here too,
    // so the result is discarded — treating it as SP corrupted the stack
    // pointer outright.
    let mut init = InitState::default();
    init.x[1] = 0x9999;
    init.x[2] = 0x1111;
    assert_stencil_matches_interpreter(0xcb02003f, 0x1000, &init, "SUB XZR, X1, X2");
}

#[test]
fn stencil_vs_interp_add_imm_and_ext_still_read_sp() {
    // The other direction: the forms that genuinely do read SP must keep
    // reading it, so the fix cannot over-correct into reading XZR everywhere.
    let mut init = InitState::default();
    init.sp = 0x0000_7FFF_FFF0_0000;
    init.x[1] = 0x20;
    // ADD X0, SP, #16 — immediate form, Rn = 31 is SP.
    assert_stencil_matches_interpreter(0x910043e0, 0x1000, &init, "ADD X0, SP, #16");
    // ADD X0, SP, X1 — extended-register form (UXTX), Rn = 31 is SP.
    assert_stencil_matches_interpreter(0x8b2163e0, 0x1000, &init, "ADD X0, SP, X1");
}

/// Like [`assert_stencil_matches_interpreter`], but a rejected or missing
/// stencil is a failure rather than a skip.
///
/// The skipping variant cannot express "this opcode must compile": when the
/// lookup rejects, it prints a note and returns, so the test passes whether or
/// not the stencil exists. Every W-form coverage claim is exactly a claim about
/// which opcodes compile, so asserting on that is the whole point (#712).
fn assert_stencil_compiles_and_matches(raw: u32, pc: u64, init: &InitState, label: &str) {
    let insn = aarch64_decode(raw, pc)
        .unwrap_or_else(|e| panic!("[{label}] decode failed for {raw:#010x}: {e}"));

    match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Found(_)) => {}
        Some(data::StencilLookup::Rejected(reason)) => panic!(
            "[{label}] expected a stencil for {:?}, but the lookup rejected it: {reason}",
            insn.opcode
        ),
        None => panic!(
            "[{label}] expected a stencil for {:?}, but there is no entry at all",
            insn.opcode
        ),
    }

    // The inner helper also returns early when `compile_block` yields None
    // (an unrepresentable hole, say), which would make this pass without ever
    // running a byte of JIT code. Compile it here first so that path fails.
    let decoded = fields::extract_fields_a64(&insn, pc);
    let stencil = match data::lookup_stencil_a64(&insn) {
        Some(data::StencilLookup::Found(s)) => s,
        _ => unreachable!("checked above"),
    };
    assert!(
        compiler::compile_block(pc, &[(stencil, decoded)]).is_some(),
        "[{label}] lookup found a stencil for {:?} but compile_block refused it, \
         so nothing would have executed",
        insn.opcode
    );

    assert_stencil_matches_interpreter(raw, pc, init, label);
}

#[test]
fn rev_w_form_reverses_only_the_low_four_bytes() {
    // `REV Wd, Wn` byte-swaps the low 32 bits and zero-extends; the 64-bit
    // template byte-swaps all eight, and the compiler's W-rezero epilogue then
    // keeps the *high* four reversed -- the wrong answer. Rather than
    // miscompile, the lookup rejected every sf=0 `Rev` as `w-register`, which
    // made it 650 of 2935 JIT fallbacks on an L4Re boot: the largest single
    // opcode reject in the run (#712).
    let mut init = InitState::default();
    init.x[1] = 0x1122_3344_5566_7788;
    assert_stencil_compiles_and_matches(0x5ac00820, 0x1000, &init, "REV W0, W1");
}

#[test]
fn rev_x_form_still_reverses_all_eight_bytes() {
    // The other direction: the 64-bit form was always correct and must stay
    // so, otherwise a W-form template that is wired up too eagerly would
    // silently truncate every `REV Xd, Xn` to 32 bits.
    let mut init = InitState::default();
    init.x[1] = 0x1122_3344_5566_7788;
    assert_stencil_compiles_and_matches(0xdac00c20, 0x1000, &init, "REV X0, X1");
}

#[test]
fn rev_w_form_works_in_place() {
    // `REV W0, W0` is the common idiom -- byte-swap in place. Rd and Rn resolve
    // to the same slot, so a template that read Rn after storing Rd, or that
    // patched the two offset holes in the wrong order, would swap the already
    // swapped value back (#712).
    let mut init = InitState::default();
    init.x[0] = 0xDEAD_BEEF_1234_5678;
    assert_stencil_compiles_and_matches(0x5ac00800, 0x1000, &init, "REV W0, W0");
}

// ── W-form flag-setting stencils (#714) ─────────────────────────────────────
//
// ADDS/SUBS/ANDS with sf=0 compute N, Z, C and V over 32 bits: N is bit 31,
// Z is "the low 32 bits are zero", and C/V come from a 32-bit add or subtract.
// The X-form templates in `stencil_gen/aarch64.c` capture the host flags of a
// 64-bit `addq`/`subq`, which answers a different question, so the lookup
// rejected every sf=0 form as `w-register` rather than miscompile. That reject
// is 625 of 2935 JIT fallbacks on an L4Re boot — the rest of #685 once #712
// took REV out.
//
// Each pair below is deliberate: the W case that was rejected, and the X case
// that was already right. A W template wired up too eagerly — dispatching both
// widths to the 32-bit capture — would turn the second half of each pair red.

#[test]
fn adds_imm_w_form_takes_z_and_c_from_the_low_32_bits() {
    // 0xFFFF_FFFF + 1 is 0 with a carry out in 32 bits, and 0x1_0000_0000
    // with no carry out in 64. The X template answers the 64-bit question:
    // Z=0, C=0, where the W form must report Z=1, C=1.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_FFFF_FFFF;
    assert_stencil_compiles_and_matches(0x31000420, 0x1000, &init, "ADDS W0, W1, #1");
}

#[test]
fn adds_imm_x_form_still_takes_z_and_c_from_all_64_bits() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_FFFF_FFFF;
    assert_stencil_compiles_and_matches(0xb1000420, 0x1000, &init, "ADDS X0, X1, #1");
}

#[test]
fn subs_imm_w_form_takes_n_and_c_from_the_low_32_bits() {
    // Low half is zero, so the W form borrows: N=1, C=0. In 64 bits
    // 0x1_0000_0000 - 1 borrows from nothing: N=0, C=1. Both flags invert.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0001_0000_0000;
    assert_stencil_compiles_and_matches(0x71000420, 0x1000, &init, "SUBS W0, W1, #1");
}

#[test]
fn subs_imm_x_form_still_takes_n_and_c_from_all_64_bits() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0001_0000_0000;
    assert_stencil_compiles_and_matches(0xf1000420, 0x1000, &init, "SUBS X0, X1, #1");
}

#[test]
fn adds_reg_w_form_takes_n_and_v_from_the_low_32_bits() {
    // 0x7FFF_FFFF + 1 overflows the 32-bit signed range: N=1, V=1. As a
    // 64-bit add it is an unremarkable 0x8000_0000: N=0, V=0.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_7FFF_FFFF;
    init.x[2] = 1;
    assert_stencil_compiles_and_matches(0x2b020020, 0x1000, &init, "ADDS W0, W1, W2");
}

#[test]
fn adds_reg_x_form_still_takes_n_and_v_from_all_64_bits() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_7FFF_FFFF;
    init.x[2] = 1;
    assert_stencil_compiles_and_matches(0xab020020, 0x1000, &init, "ADDS X0, X1, X2");
}

#[test]
fn subs_reg_w_form_takes_v_from_the_low_32_bits() {
    // 0x8000_0000 - 1 is INT32_MIN - 1: V=1 in 32 bits, V=0 in 64.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_8000_0000;
    init.x[2] = 1;
    assert_stencil_compiles_and_matches(0x6b020020, 0x1000, &init, "SUBS W0, W1, W2");
}

#[test]
fn subs_reg_x_form_still_takes_v_from_all_64_bits() {
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_8000_0000;
    init.x[2] = 1;
    assert_stencil_compiles_and_matches(0xeb020020, 0x1000, &init, "SUBS X0, X1, X2");
}

#[test]
fn cmp_w_form_sets_flags_without_writing_the_destination() {
    // `CMP Wn, #imm` is `SUBS WZR, Wn, #imm`. The template must keep skipping
    // the Rd store — XZR has to stay zero for a later `MOV Xd, Xm` in the same
    // block — while still publishing 32-bit flags.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0001_0000_0000;
    assert_stencil_compiles_and_matches(0x7100043f, 0x1000, &init, "CMP W1, #1");
}

#[test]
fn ands_imm_w_form_takes_n_from_bit_31() {
    // The mask and the result both sit in the low half, so only N separates
    // the two widths: bit 31 is set, bit 63 is not.
    let mut init = InitState::default();
    init.x[1] = 0x0000_0000_8000_0000;
    assert_stencil_compiles_and_matches(0x72103c20, 0x1000, &init, "ANDS W0, W1, #0xffff0000");
}

#[test]
fn ands_imm_x_form_still_takes_n_from_bit_63() {
    let mut init = InitState::default();
    init.x[1] = 0x8000_0000_0000_0000;
    assert_stencil_compiles_and_matches(
        0xf2607c20,
        0x1000,
        &init,
        "ANDS X0, X1, #0xffffffff00000000",
    );
}

#[test]
fn w_form_flag_setters_sweep_every_carry_and_overflow_boundary() {
    // The single-value tests above pin one flag each. This sweeps the values
    // where a 32-bit and a 64-bit interpretation part ways — the low-half
    // wrap points and the 32-bit sign boundary — across all four opcodes, so
    // a template that gets one flag right by accident still fails here.
    let boundaries: [u64; 8] = [
        0x0000_0000_0000_0000,
        0x0000_0000_0000_0001,
        0x0000_0000_7FFF_FFFF,
        0x0000_0000_8000_0000,
        0x0000_0000_FFFF_FFFF,
        0x0000_0001_0000_0000,
        0xFFFF_FFFF_FFFF_FFFF,
        0x1234_5678_9ABC_DEF0,
    ];
    for &v in &boundaries {
        for &rm in &boundaries {
            let mut init = InitState::default();
            init.x[1] = v;
            init.x[2] = rm;
            assert_stencil_compiles_and_matches(
                0x2b020020,
                0x1000,
                &init,
                &format!("ADDS W0, W1, W2 with W1={v:#x} W2={rm:#x}"),
            );
            assert_stencil_compiles_and_matches(
                0x6b020020,
                0x1000,
                &init,
                &format!("SUBS W0, W1, W2 with W1={v:#x} W2={rm:#x}"),
            );
        }
        let mut init = InitState::default();
        init.x[1] = v;
        assert_stencil_compiles_and_matches(
            0x31000420,
            0x1000,
            &init,
            &format!("ADDS W0, W1, #1 with W1={v:#x}"),
        );
        assert_stencil_compiles_and_matches(
            0x71000420,
            0x1000,
            &init,
            &format!("SUBS W0, W1, #1 with W1={v:#x}"),
        );
        assert_stencil_compiles_and_matches(
            0x72103c20,
            0x1000,
            &init,
            &format!("ANDS W0, W1, #0xffff0000 with W1={v:#x}"),
        );
    }
}

#[test]
fn a_w_form_flag_setter_no_longer_truncates_the_block_it_sits_in() {
    // The backend compiles the prefix and *breaks* when instruction i>0 is
    // rejected, so before #714 a `CMP W`/`SUBS W` anywhere in a block ended it
    // there and everything after it ran on the interpreter. The fallback
    // histogram counted one reject; the real cost was every instruction behind
    // it in the block. This asserts the whole block compiles now.
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    let insns = [
        aarch64_decode(0x91000421, 0x1000).expect("decode ADD X1, X1, #1"),
        aarch64_decode(0x7100043f, 0x1004).expect("decode CMP W1, #1"),
        aarch64_decode(0x2b020020, 0x1008).expect("decode ADDS W0, W1, W2"),
        aarch64_decode(0x72103c20, 0x100c).expect("decode ANDS W0, W1, #0xffff0000"),
        aarch64_decode(0xaa0203e3, 0x1010).expect("decode MOV X3, X2"),
    ];
    let mut backend = StencilBackend::new_aarch64();

    let block = backend.compile_block(0x1000, &insns).expect("compiled");
    assert_eq!(
        block.insn_count, 5,
        "block truncated at a W-form flag-setter — the tail fell back to the interpreter"
    );
    assert!(backend.last_reject_reason().is_none());
}

#[test]
fn a_w_form_flag_setter_is_not_rejected_as_the_first_instruction() {
    // The other half of the same contract: rejected at i==0 the backend
    // returns None outright and the whole block is interpreted. That is what
    // the `w-register` histogram entry was counting.
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    for (raw, label) in [
        (0x31000420u32, "ADDS W0, W1, #1"),
        (0x71000420, "SUBS W0, W1, #1"),
        (0x2b020020, "ADDS W0, W1, W2"),
        (0x6b020020, "SUBS W0, W1, W2"),
        (0x72103c20, "ANDS W0, W1, #0xffff0000"),
    ] {
        let insns = [aarch64_decode(raw, 0x1000).expect("decode")];
        let mut backend = StencilBackend::new_aarch64();
        assert!(
            backend.compile_block(0x1000, &insns).is_some(),
            "[{label}] backend refused the block: {:?}",
            backend.last_reject_reason()
        );
    }
}

#[test]
fn opcodes_still_rejected_for_sf0_keep_reporting_w_register() {
    // The other direction: dropping five opcodes from the blanket sf=0
    // rejection must not drop the other six with them. Each of these still
    // diverges from its 64-bit template — on operand extension or on a
    // width-relative immediate, not on flag width — so each must still reject
    // rather than quietly miscompile.
    use crate::backend::JitBackend;
    use crate::stencil::backend::StencilBackend;

    for (raw, label) in [
        (0x1ac20c20u32, "SDIV W0, W1, W2"),
        (0x1ac20820, "UDIV W0, W1, W2"),
        (0x13017c20, "ASR W0, W1, #1"),
        (0x53017c20, "LSR W0, W1, #1"),
        (0x5ac01020, "CLZ W0, W1"),
        (0x13820820, "EXTR W0, W1, W2, #2"),
    ] {
        let insns = [aarch64_decode(raw, 0x1000).expect("decode")];
        let mut backend = StencilBackend::new_aarch64();
        assert!(
            backend.compile_block(0x1000, &insns).is_none(),
            "[{label}] compiled, but its 64-bit template does not describe the W form"
        );
        assert_eq!(
            backend.last_reject_reason(),
            Some("w-register"),
            "[{label}] rejected for the wrong reason"
        );
    }
}

/// The most negative value divided by -1 overflows. ARM returns the value
/// unchanged; x86 `idiv` traps, so a guest could kill the simulator. Issue #29.
#[test]
fn stencil_signed_division_overflow_does_not_trap() {
    for divisor in [u64::MAX, 1, 0] {
        let mut init = InitState::default();
        init.x[1] = 0x8000_0000_0000_0000;
        init.x[2] = divisor;
        assert_stencil_matches_interpreter(0x9ac2_0c20, 0x1000, &init, "SDIV X0, X1, X2");
    }
}
