use super::*;

use crate::dynasm::emit::ldst::SE_LOAD_SLOW_HELPER_OVERRIDE;

/// Clears the emit-time helper override on drop, so a panicking test cannot
/// leak it into other tests that run on the same thread.
struct HelperOverride;

impl HelperOverride {
    fn set(helper: extern "C" fn(*mut u8, *mut u8, u64, u32, *mut u64) -> u64) -> Self {
        SE_LOAD_SLOW_HELPER_OVERRIDE.with(|c| c.set(Some(helper as *const () as i64)));
        HelperOverride
    }
}

impl Drop for HelperOverride {
    fn drop(&mut self) {
        SE_LOAD_SLOW_HELPER_OVERRIDE.with(|c| c.set(None));
    }
}

const SENTINEL_X1: u64 = 0x1111_2222_3333_4444;
const SENTINEL_X2: u64 = 0xDEAD_BEEF_0BAD_F00D;
const LOADED: u64 = 0x0123_4567_89AB_CDEF;

extern "C" fn faulting_helper(_: *mut u8, _: *mut u8, _: u64, _: u32, _: *mut u64) -> u64 {
    1
}

extern "C" fn completing_helper(_: *mut u8, _: *mut u8, _: u64, _: u32, out: *mut u64) -> u64 {
    unsafe { *out = LOADED };
    0
}

/// Compile `LDR X2, [X0]` in SE mode with `helper` as the slow path, and run
/// it against an empty TLB so the load misses.
fn run_se_load_that_misses(
    helper: extern "C" fn(*mut u8, *mut u8, u64, u32, *mut u64) -> u64,
) -> (u64, [u64; crate::regs::REG_COUNT]) {
    let insn = aarch64_decode(0xF940_0002, 0x1000).expect("decode LDR X2, [X0]");
    assert!(
        matches!(insn.opcode, Opcode::Ldr),
        "opcode: {:?}",
        insn.opcode
    );
    let block = {
        let _guard = HelperOverride::set(helper);
        DynasmBackend::new()
            .compile_block(0x1000, &[insn])
            .expect("compile")
    };
    let mut tlb = crate::helpers::JitSeTlb::new(); // every tag invalid: a miss
    let mut mem = helm_memory::FlatMem::new(0x4000, 0x1000);
    let mut regs = [0u64; crate::regs::REG_COUNT];
    regs[0] = 0x5000;
    regs[1] = SENTINEL_X1;
    regs[2] = SENTINEL_X2;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries.as_mut_ptr() as u64;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&raw mut mem).cast::<u8>()) };
    (exit, regs)
}

/// The SE load's inline check borrowed r9, which is guest X1, to hold the
/// VPN, and the miss path popped r9 (the VPN) back and then took the fault
/// exit before the reload at `tlb_done`. A faulting load therefore flushed
/// its page number into X1 on the way out, and the interpreter re-ran the
/// load with a corrupt X1. Latent because the real helper cannot report a
/// fault. Issue #172 (load twin of the store defect #96).
#[test]
fn faulting_se_load_leaves_x1_untouched() {
    let (exit, regs) = run_se_load_that_misses(faulting_helper);
    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    assert_eq!(regs[1], SENTINEL_X1, "X1 after a faulting load");
    assert_eq!(regs[2], SENTINEL_X2, "X2 after a faulting load");
}

/// Neighbouring case: a load the slow path completes leaves X1 alone too,
/// and delivers the value to the destination.
#[test]
fn completed_se_load_through_the_slow_path_leaves_x1_untouched() {
    let (exit, regs) = run_se_load_that_misses(completing_helper);
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs[1], SENTINEL_X1);
    assert_eq!(regs[2], LOADED);
}
