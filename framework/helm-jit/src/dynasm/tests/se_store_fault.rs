use super::*;

use crate::dynasm::emit::ldst::SE_STORE_SLOW_HELPER_OVERRIDE;

/// Clears the emit-time helper override on drop, so a panicking test cannot
/// leak it into other tests that run on the same thread.
struct HelperOverride;

impl HelperOverride {
    fn set(helper: extern "C" fn(*mut u8, *mut u8, u64, u64, u32) -> u64) -> Self {
        SE_STORE_SLOW_HELPER_OVERRIDE.with(|c| c.set(Some(helper as *const () as i64)));
        HelperOverride
    }
}

impl Drop for HelperOverride {
    fn drop(&mut self) {
        SE_STORE_SLOW_HELPER_OVERRIDE.with(|c| c.set(None));
    }
}

extern "C" fn faulting_helper(_: *mut u8, _: *mut u8, _: u64, _: u64, _: u32) -> u64 {
    1
}

thread_local! {
    static SEEN_VALUE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

extern "C" fn completing_helper(_: *mut u8, _: *mut u8, _: u64, val: u64, _: u32) -> u64 {
    SEEN_VALUE.with(|c| c.set(val));
    0
}

/// Compile `STR X2, [X0]` in SE mode with `helper` as the slow path, and run
/// it against an empty TLB so the store misses.
fn run_se_store_that_misses(
    helper: extern "C" fn(*mut u8, *mut u8, u64, u64, u32) -> u64,
) -> (u64, [u64; crate::regs::REG_COUNT]) {
    let insn = aarch64_decode(0xF900_0002, 0x1000).expect("decode STR X2, [X0]");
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
    regs[1] = 0x1111_2222_3333_4444;
    regs[2] = 0xAABB_CCDD;
    regs[crate::regs::REG_JIT_SE_TLB] = tlb.entries.as_mut_ptr() as u64;
    let exit = unsafe { (block.entry)(regs.as_mut_ptr(), (&mut mem as *mut _) as *mut u8) };
    (exit, regs)
}

/// The SE store's inline check borrowed r9, which is guest X1, to hold the
/// VPN, and the miss path restored r9 from the stack (the VPN) rather than
/// from the saved copy, then took the fault exit before the reload at the
/// end of the sequence. A faulting store therefore flushed its page number
/// into X1 on the way out, and the interpreter re-ran the store with a
/// corrupt X1. Latent because the real helper cannot report a fault. Issue
/// #96.
#[test]
fn faulting_se_store_leaves_x1_untouched() {
    let (exit, regs) = run_se_store_that_misses(faulting_helper);
    assert_eq!(exit, crate::block::EXIT_EXCEPTION);
    assert_eq!(regs[1], 0x1111_2222_3333_4444, "X1 after a faulting store");
}

/// Neighbouring case: a store the slow path completes leaves X1 alone too,
/// and the helper gets the value.
#[test]
fn completed_se_store_through_the_slow_path_leaves_x1_untouched() {
    let (exit, regs) = run_se_store_that_misses(completing_helper);
    assert_eq!(exit, EXIT_END_OF_BLOCK);
    assert_eq!(regs[1], 0x1111_2222_3333_4444);
    assert_eq!(SEEN_VALUE.with(|c| c.get()), 0xAABB_CCDD);
}
