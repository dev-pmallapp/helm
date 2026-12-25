mod basics;
mod branches;
mod differential;
mod fs_memory;
mod se_load_fault;
mod se_store_fault;
mod simd;
mod system;

use super::*;

use helm_arch::aarch64::insn::{Instruction, Opcode};

fn make_nop(pc: u64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Nop;
    insn.pc = pc;
    insn
}

fn make_add_imm(pc: u64, rd: u32, rn: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::AddImm;
    insn.pc = pc;
    insn.rd = rd;
    insn.rn = rn;
    insn.imm = imm;
    insn.sf = true;
    insn
}

fn make_op(pc: u64, opcode: Opcode) -> Instruction {
    let mut insn = make_nop(pc);
    insn.opcode = opcode;
    insn
}

fn make_sys(pc: u64, op1: u32, crn: u32, crm: u32, op2: u32) -> Instruction {
    let mut insn = make_op(pc, Opcode::Sys);
    insn.raw = 0xD508_0000 | (op1 << 16) | (crn << 12) | (crm << 8) | (op2 << 5) | 1;
    insn
}

fn make_adr(pc: u64, rd: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Adr;
    insn.pc = pc;
    insn.rd = rd;
    insn.imm = imm;
    insn
}

fn make_adrp(pc: u64, rd: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Adrp;
    insn.pc = pc;
    insn.rd = rd;
    insn.imm = imm;
    insn
}

fn make_sub_ext(
    pc: u64,
    rd: u32,
    rn: u32,
    rm: u32,
    extend_type: u32,
    extend_amt: u32,
) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::SubExt;
    insn.pc = pc;
    insn.rd = rd;
    insn.rn = rn;
    insn.rm = rm;
    insn.extend_type = extend_type;
    insn.extend_amt = extend_amt;
    insn.sf = true;
    insn
}

fn make_subs_imm(pc: u64, rd: u32, rn: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::SubsImm;
    insn.pc = pc;
    insn.rd = rd;
    insn.rn = rn;
    insn.imm = imm;
    insn.sf = true;
    insn
}

fn make_bcond(pc: u64, cond: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::BCond;
    insn.pc = pc;
    insn.cond = cond;
    insn.imm = imm;
    insn
}

fn make_cbnz(pc: u64, rt: u32, imm: i64) -> Instruction {
    let mut insn = Instruction::zeroed();
    insn.opcode = Opcode::Cbnz;
    insn.pc = pc;
    insn.rd = rt;
    insn.imm = imm;
    insn.sf = true;
    insn
}

/// FS write helper whose result is the `u64` its memory pointer points at
/// (0 = success, 1 = fault); on success it records the value stored.
extern "C" fn scripted_write(mem: *mut u8, _addr: u64, val: u64, _size: u32) -> u64 {
    let slot = unsafe { &mut *mem.cast::<[u64; 2]>() };
    if slot[0] == 0 {
        slot[1] = val;
    }
    slot[0]
}

/// Run `STR X2, [X0]` as an FS block whose inline TLB misses, against a
/// write helper that returns `helper_result`. Returns the exit code, the
/// flat registers, and the value the helper saw.
fn run_fs_store_that_misses(helper_result: u64) -> (u64, [u64; crate::regs::REG_COUNT], u64) {
    let insn = aarch64_decode(0xF900_0002, 0x1000).expect("decode STR X2, [X0]");
    let mut backend = DynasmBackend::new();
    backend.set_system_mode(true);
    let block = backend.compile_block(0x1000, &[insn]).expect("compile");
    let tlb = crate::helpers::JitFsTlb::new(); // every tag invalid: a miss
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 0x5000;
    regs[1] = 0x1111_2222_3333_4444;
    regs[2] = 0xAABB_CCDD;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries_ptr();
    regs[crate::regs::REG_JIT_MEM_WRITE] = scripted_write as *const () as u64;
    let mut slot = [helper_result, 0u64];
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), slot.as_mut_ptr().cast()) };
    (exit, regs, slot[1])
}

// ═══════════════════════════════════════════════════════════════════════
// JIT vs Interpreter differential correctness tests
// ═══════════════════════════════════════════════════════════════════════

use crate::regs::{arch_to_flat, flat_to_arch};

use helm_arch::aarch64::arch_state::Aarch64ArchState;

use helm_arch::aarch64::decode::decode as aarch64_decode;

use helm_arch::aarch64::execute::execute as aarch64_execute;

use helm_core::{AccessType, MemFault, MemInterface};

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

fn assert_jit_matches_interpreter(raw: u32, pc: u64, init: &InitState, label: &str) {
    let insn = aarch64_decode(raw, pc)
        .unwrap_or_else(|e| panic!("[{label}] decode failed for {raw:#010x}: {e}"));

    let Some(block) = compile_block(pc, &[insn]) else {
        eprintln!(
            "[{label}] JIT unsupported opcode {:?}, skipping",
            insn.opcode
        );
        return;
    };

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

    let mut jit_state = Aarch64ArchState::default();
    for i in 0..31 {
        jit_state.x[i] = init.x[i];
    }
    jit_state.sp = init.sp;
    jit_state.pc = pc;
    jit_state.nzcv = init.nzcv;
    let mut flat = arch_to_flat(&jit_state);

    let exit = unsafe { (block.entry)(flat.as_mut_ptr(), std::ptr::null_mut()) };

    flat_to_arch(&mut flat, &mut jit_state);

    let mut mismatches = Vec::new();

    for i in 0..31 {
        if jit_state.x[i] != interp_state.x[i] {
            mismatches.push(format!(
                "  X{i}: JIT={:#018x}  interp={:#018x}",
                jit_state.x[i], interp_state.x[i]
            ));
        }
    }

    if jit_state.sp != interp_state.sp {
        mismatches.push(format!(
            "  SP: JIT={:#018x}  interp={:#018x}",
            jit_state.sp, interp_state.sp
        ));
    }

    if jit_state.pc != interp_state.pc {
        mismatches.push(format!(
            "  PC: JIT={:#018x}  interp={:#018x}",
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
            "  NZCV: JIT={:#010x} (N={jn} Z={jz} C={jc} V={jv})  \
                 interp={:#010x} (N={in_} Z={iz} C={ic} V={iv})",
            jit_state.nzcv, interp_state.nzcv
        ));
    }

    assert!(
        mismatches.is_empty(),
        "\n\n[{label}] JIT vs interpreter MISMATCH\n\
             Instruction: {raw:#010x} at pc={pc:#x}\n\
             Opcode: {:?}\n\
             JIT exit code: {exit}\n\
             Mismatched registers:\n{}\n",
        insn.opcode,
        mismatches.join("\n")
    );
}

/// Guest memory for the random sweep: 4 KiB, repeated over the whole
/// address space, so that no address faults.
#[derive(Clone, PartialEq)]
struct WrapMem(Vec<u8>);

impl MemInterface for WrapMem {
    fn read(&mut self, addr: u64, size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        let byte = |i| u64::from(self.0[(addr.wrapping_add(i) & 0xFFF) as usize]) << (8 * i);
        Ok((0..size as u64).map(byte).sum())
    }
    fn write(&mut self, addr: u64, size: usize, val: u64, _ty: AccessType) -> Result<(), MemFault> {
        for i in 0..size as u64 {
            self.0[(addr.wrapping_add(i) & 0xFFF) as usize] = (val >> (8 * i)) as u8;
        }
        Ok(())
    }
}

extern "C" fn wrap_read(mem: *mut u8, addr: u64, size: u32, out: *mut u64) -> u64 {
    let mem = unsafe { &mut *mem.cast::<WrapMem>() };
    unsafe { *out = mem.read(addr, size as usize, AccessType::Load).unwrap() };
    0
}

extern "C" fn wrap_write(mem: *mut u8, addr: u64, val: u64, size: u32) -> u64 {
    let mem = unsafe { &mut *mem.cast::<WrapMem>() };
    mem.write(addr, size as usize, val, AccessType::Store)
        .unwrap();
    0
}

/// What the FS miss helpers below get as their memory pointer: the guest
/// memory and the inline TLB they fill, as the engine's helpers do.
struct FsCtx {
    mem: WrapMem,
    tlb: crate::helpers::JitFsTlb,
}

/// Tag the page for `kind` accesses when the access stayed inside it. The
/// whole address space is one 4 KiB buffer, so page P is at `buf - P`.
fn fill_wrap_tlb(ctx: &mut FsCtx, addr: u64, size: u32, write: bool) {
    if !matches!(size, 1 | 2 | 4 | 8) || (addr & 0xFFF) + u64::from(size) > 0x1000 {
        return;
    }
    let host = ctx.mem.0.as_mut_ptr();
    if write {
        ctx.tlb.fill_write(addr, host);
    } else {
        ctx.tlb.fill_read(addr, host);
    }
}

extern "C" fn fs_wrap_read(ctx: *mut u8, addr: u64, size: u32, out: *mut u64) -> u64 {
    let ctx = unsafe { &mut *ctx.cast::<FsCtx>() };
    unsafe { *out = ctx.mem.read(addr, size as usize, AccessType::Load).unwrap() };
    fill_wrap_tlb(ctx, addr, size, false);
    0
}

extern "C" fn fs_wrap_write(ctx: *mut u8, addr: u64, val: u64, size: u32) -> u64 {
    let ctx = unsafe { &mut *ctx.cast::<FsCtx>() };
    ctx.mem
        .write(addr, size as usize, val, AccessType::Store)
        .unwrap();
    fill_wrap_tlb(ctx, addr, size, true);
    0
}

fn copy_of(a: &Aarch64ArchState) -> Aarch64ArchState {
    let mut copy = Aarch64ArchState::default();
    flat_to_arch(&mut arch_to_flat(a), &mut copy);
    copy
}

/// Run `insns` as one block and through the interpreter, from the same
/// state, and describe how the results differ.
///
/// `fs` compiles for full-system mode, with an inline TLB that the miss
/// helpers fill, and runs the block twice: cold, then again with the TLB
/// the first run left behind, so the hit path is compared as well as the
/// miss path. Issue #33.
fn difference(
    insns: &[Instruction],
    init: &Aarch64ArchState,
    mem: &WrapMem,
    fs: bool,
) -> Option<String> {
    let block = compile_block_for(init.pc, insns, fs)?;
    let mut se_mem = mem.clone();
    let mut fs_ctx = FsCtx {
        mem: mem.clone(),
        tlb: crate::helpers::JitFsTlb::new(),
    };
    let passes = if fs { 2 } else { 1 };
    for pass in 0..passes {
        let mut interp_mem = mem.clone();
        let mut flat = arch_to_flat(init);
        let mem_ptr: *mut u8 = if fs {
            // Same buffer every pass: the warm entries point into it.
            fs_ctx.mem.0.copy_from_slice(&mem.0);
            flat[crate::regs::REG_JIT_MEM_READ] = fs_wrap_read as *const () as u64;
            flat[crate::regs::REG_JIT_MEM_WRITE] = fs_wrap_write as *const () as u64;
            flat[crate::regs::REG_JIT_SE_TLB] = fs_ctx.tlb.entries_ptr();
            std::ptr::from_mut(&mut fs_ctx).cast()
        } else {
            flat[crate::regs::REG_JIT_MEM_READ] = wrap_read as *const () as u64;
            flat[crate::regs::REG_JIT_MEM_WRITE] = wrap_write as *const () as u64;
            std::ptr::from_mut(&mut se_mem).cast()
        };
        let exit = unsafe { (block.entry)(flat.as_mut_ptr(), mem_ptr) };
        assert_eq!(exit, EXIT_END_OF_BLOCK);
        let jit_mem = if fs { &fs_ctx.mem } else { &se_mem };
        let retired = flat[crate::regs::REG_JIT_RETIRED];
        let mut jit = copy_of(init);
        flat_to_arch(&mut flat, &mut jit);

        let mut interp = copy_of(init);
        for insn in insns.iter().take(retired as usize) {
            if interp.pc != insn.pc {
                break; // a retire count past a taken branch shows up in PC
            }
            match aarch64_execute(insn, &mut interp, &mut interp_mem, None) {
                Ok(true) => {}
                Ok(false) => interp.pc += 4,
                Err(e) => panic!("{insn:?}: {e}"),
            }
        }

        let same = jit.x == interp.x
            && jit.sp == interp.sp
            && jit.pc == interp.pc
            && jit.nzcv == interp.nzcv
            && jit.v == interp.v
            && *jit_mem == interp_mem;
        if same {
            continue;
        }
        let regs: Vec<String> = (0..31)
            .filter(|&i| jit.x[i] != interp.x[i])
            .map(|i| format!("x{i} jit={:#x} interp={:#x}", jit.x[i], interp.x[i]))
            .collect();
        let raws: Vec<String> = insns.iter().map(|i| format!("{:08x}", i.raw)).collect();
        return Some(format!(
                "{raws:?} {} retired={retired} {regs:?} sp {:#x}/{:#x} pc {:#x}/{:#x} nzcv {:#x}/{:#x} from {:#x} same memory: {}",
                if fs {
                    if pass == 0 { "(FS, cold)" } else { "(FS, warm)" }
                } else {
                    "(SE)"
                },
                jit.sp,
                interp.sp,
                jit.pc,
                interp.pc,
                jit.nzcv,
                interp.nzcv,
                init.nzcv,
                *jit_mem == interp_mem
            ));
    }
    None
}

fn assert_same_with_memory(raw: u32, label: &str) {
    let mut init = Aarch64ArchState {
        pc: 0x1000,
        ..Aarch64ArchState::default()
    };
    init.x[1] = 0x100;
    init.x[2] = 0xFFFF_FFFF_FFFF_FFF8;
    init.v[0] = 0x0123_4567_89AB_CDEF_1122_3344_5566_7788;
    let insn = aarch64_decode(raw, init.pc).unwrap();
    // Every byte has its top bit set, so each signed load is negative.
    let mem = WrapMem((0..4096u32).map(|i| i as u8 | 0x80).collect());
    for fs in [false, true] {
        assert_eq!(
            difference(&[insn], &init, &mem, fs),
            None,
            "{label}, fs {fs}"
        );
    }
}

/// The decoder accepts some encodings that real hardware rejects; their
/// result means nothing, so the sweep leaves them out.
fn is_allocated(raw: u32, op: Opcode) -> bool {
    use Opcode::*;
    let w_form = raw >> 31 == 0;
    let n = (raw >> 22) & 1;
    let (hi, lo) = ((raw >> 16) & 0x3F, (raw >> 10) & 0x3F); // immr, imms
    match op {
        Ubfm | Sbfm | Bfm => n == raw >> 31 && (!w_form || (hi < 32 && lo < 32)),
        Extr => n == raw >> 31 && (!w_form || lo < 32) && (raw >> 21) & 1 == 0,
        AndImm | OrrImm | EorImm | AndsImm => !w_form || n == 0,
        Movz | Movn | Movk => !w_form || n == 0,
        AndReg | OrrReg | EorReg | AndsReg | BicReg | BicsReg | OrnReg | EonReg => {
            !w_form || lo < 32
        }
        AddReg | SubReg | AddsReg | SubsReg => (raw >> 22) & 3 != 3 && (!w_form || lo < 32),
        AddExt | SubExt | AddsExt | SubsExt => (raw >> 10) & 7 <= 4,
        Ldp | Stp | StpSimd => {
            let (rt, rn, rt2) = (raw & 31, (raw >> 5) & 31, (raw >> 10) & 31);
            let writeback = (raw >> 23) & 1 == 1;
            let simd = op == StpSimd;
            raw >> 30 != 3
                && (op != Stp || raw >> 30 != 1)
                && (op != Ldp || rt != rt2)
                && (simd || !writeback || rn == 31 || (rt != rn && rt2 != rn))
        }
        _ if (raw >> 27) & 7 == 0b111 => {
            // Load/store of one register.
            let (size, opc) = (raw >> 30, (raw >> 22) & 3);
            let (rt, rn) = (raw & 31, (raw >> 5) & 31);
            let simd = (raw >> 26) & 1 == 1;
            let scaled = (raw >> 24) & 1 == 1;
            let register_offset = !scaled && (raw >> 21) & 1 == 1;
            let writeback = !scaled && !register_offset && (raw >> 10) & 1 == 1;
            let pointer_auth = !scaled && (raw >> 21) & 1 == 1 && (raw >> 10) & 1 == 1;
            !pointer_auth
                && (if simd {
                    opc < 2 || size == 0
                } else {
                    opc < 2 || size + (opc & 1) < 3
                })
                && (!register_offset || (raw >> 14) & 1 == 1)
                && (simd || !writeback || rn == 31 || rt != rn)
        }
        _ => true,
    }
}
