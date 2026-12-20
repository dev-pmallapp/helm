//! Guest instruction throughput (MIPS) of the interpreter and the JIT, in
//! AArch64 user mode (SE) and full-system mode (FS, MMU on).
//!
//! ```text
//! cargo bench -p helm-engine --bench jit_mips --features jit-tiered
//! ```
//!
//! Criterion reports `elem/s`; one element is one retired guest instruction.
//! The guest is `tests/guest/workload.c`. Every iteration checks that the
//! engine really retired the instructions it is credited with: an engine that
//! stops early otherwise looks impossibly fast.
#![allow(missing_docs)]

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use helm_devices::NullCharBackend;
use helm_engine::platform::arm_virt::ArmVirtGicVersion;
use helm_engine::{ExecMode, HelmEngine, Isa, StopReason};
use helm_timing::VirtualTiming;

const SE_ELF: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/guest/workload_se.elf"
);
const FS_IMAGE: &[u8] = include_bytes!("../tests/guest/workload_fs.bin");
const FS_ENTRY: u64 = 0x4020_0000;
const MEM_MIB: usize = 64;

/// Instructions per iteration. Long enough that compilation is a small part.
const INSNS: u64 = 5_000_000;

fn se_engine() -> HelmEngine<VirtualTiming> {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::default(),
        0x4000_0000,
        MEM_MIB << 20,
    );
    engine
        .load_aarch64_elf(SE_ELF, &["workload"], &[])
        .expect("load SE workload");
    engine
}

fn fs_engine() -> HelmEngine<VirtualTiming> {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::default(),
        0x4000_0000,
        MEM_MIB << 20,
    );
    engine
        .install_arm_virt_board(
            MEM_MIB,
            1,
            ArmVirtGicVersion::V2,
            Box::new(NullCharBackend),
        )
        .expect("install board");
    engine
        .with_system_memory_mut(|mem| mem.ram.load_bytes(FS_ENTRY, FS_IMAGE))
        .expect("system memory");
    engine
        .with_a64_state_mut(|cpu| {
            cpu.pc = FS_ENTRY;
            cpu.current_el = 1;
            cpu.spsel = true;
            cpu.daif = 0xF;
        })
        .expect("cpu state");
    engine
}

fn run(engine: &mut HelmEngine<VirtualTiming>, jit: bool) {
    while engine.insns_retired < INSNS {
        let left = INSNS - engine.insns_retired;
        let stop = if jit {
            engine.run_jit(left)
        } else {
            engine.run(left)
        };
        assert_eq!(stop, StopReason::Quantum, "guest stopped early");
    }
}

fn bench_mips(c: &mut Criterion) {
    let mut group = c.benchmark_group("aarch64-mips");
    group.throughput(Throughput::Elements(INSNS));
    group.sample_size(10);

    let modes: [(&str, fn() -> HelmEngine<VirtualTiming>); 2] =
        [("se", se_engine), ("fs", fs_engine)];
    for (mode, make_engine) in modes {
        for (name, jit) in [("interp", false), ("jit", true)] {
            group.bench_function(BenchmarkId::new(mode, name), |b| {
                b.iter_batched(
                    || {
                        let mut engine = make_engine();
                        engine.set_jit(jit);
                        engine
                    },
                    |mut engine| {
                        run(&mut engine, jit);
                        engine
                    },
                    BatchSize::PerIteration,
                );
            });
        }
    }

    group.finish();
}

criterion_group!(benches, bench_mips);
criterion_main!(benches);
