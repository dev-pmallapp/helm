//! The `CpuProbes` events must fire from both ISAs' step functions.
//!
//! Probes are only live with `helm-probe/instrumentation`, so this file is
//! empty without `--features instrumentation`.
//!
//! #162: `step_riscv` fired no probes at all. 37b7556 added pre_step /
//! post_step / branch there and 5a8c01e removed them again while splitting
//! `lib.rs`; no test covered RISC-V probes (the spy tests that did observe them
//! only compile with `instrumentation`, which is itself broken, #156), so the
//! loss went unnoticed and every probe subscriber saw nothing on RISC-V. These
//! tests live in an integration-test target so they build independently of
//! the broken in-crate spy tests.
#![cfg(feature = "instrumentation")]

use helm_engine::{AccessType, ExecMode, HelmEngine, Isa, MemInterface};
use helm_probe::{BranchEvent, CpuStepEvent};
use helm_timing::VirtualTiming;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Seen {
    pre: Vec<u64>,
    post: Vec<(u64, u32)>,
    branches: Vec<(u64, u64, bool)>,
}

fn subscribe(engine: &mut HelmEngine<VirtualTiming>) -> Arc<Mutex<Seen>> {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = Arc::clone(&seen);
    engine
        .probes
        .pre_step
        .subscribe(move |e: &CpuStepEvent| s.lock().unwrap().pre.push(e.pc));
    let s = Arc::clone(&seen);
    engine
        .probes
        .post_step
        .subscribe(move |e: &CpuStepEvent| s.lock().unwrap().post.push((e.pc, e.raw)));
    let s = Arc::clone(&seen);
    engine.probes.branch.subscribe(move |e: &BranchEvent| {
        s.lock().unwrap().branches.push((e.pc, e.target, e.taken));
    });
    seen
}

fn load(engine: &mut HelmEngine<VirtualTiming>, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        engine
            .memory
            .write(i as u64 * 4, 4, *w as u64, AccessType::Store)
            .unwrap();
    }
}

#[test]
fn riscv_step_fires_pre_post_and_branch_probes_like_aarch64() {
    let mut engine = HelmEngine::new(
        Isa::RiscV,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0x0,
        64 * 1024,
    );
    let seen = subscribe(&mut engine);
    let prog = [
        0x0010_0093, // 0x00 ADDI x1, x0, 1
        0x0010_0463, // 0x04 BEQ  x0, x1, +8   (not taken)
        0x0000_0463, // 0x08 BEQ  x0, x0, +8   (taken -> 0x10)
        0x0000_0013, // 0x0c skipped
        0x0000_0013, // 0x10 NOP
    ];
    load(&mut engine, &prog);
    engine.set_pc(0);
    engine.run(4);

    let s = seen.lock().unwrap();
    let pcs = [0x0u64, 0x4, 0x8, 0x10];
    assert_eq!(
        s.pre, pcs,
        "pre_step must fire once per retired instruction"
    );
    let post: Vec<_> = pcs
        .iter()
        .map(|&pc| (pc, prog[(pc / 4) as usize]))
        .collect();
    assert_eq!(s.post, post, "post_step must carry the instruction word");
    assert_eq!(
        s.branches,
        [(0x4, 0x8, false), (0x8, 0x10, true)],
        "branch probe must report taken flag and target"
    );
}

/// The AArch64 side of the same contract, so neither ISA can drop probes
/// silently (#162).
#[test]
fn aarch64_step_fires_pre_post_and_branch_probes() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0x0,
        64 * 1024,
    );
    let seen = subscribe(&mut engine);
    let prog = [
        0xD503_201F, // 0x00 NOP
        0xD503_201F, // 0x04 NOP
        0x1400_0002, // 0x08 B +8 -> 0x10
        0xD503_201F, // 0x0c skipped
        0xD503_201F, // 0x10 NOP
    ];
    load(&mut engine, &prog);
    engine.set_pc(0);
    engine.run(4);

    let s = seen.lock().unwrap();
    assert_eq!(s.pre, [0x0, 0x4, 0x8, 0x10]);
    assert_eq!(s.post.len(), 4);
    assert_eq!(s.branches, [(0x8, 0x10, true)]);
}
