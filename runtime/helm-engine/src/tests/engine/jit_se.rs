use super::helpers::*;
use super::*;

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
const DEFAULT_INFLATE_TEST: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/aarch64/binaries/inflate_test"
);

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_se_fallback_uses_bounded_interpreter_batch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let code = [
        encode_add_imm(1, 0, 1, 0, 0), // supported by dynasm JIT
        encode_ldxr(1, 31),            // LDXR X1, [SP] -> unsupported by dynasm JIT
        encode_b(-2),                  // loop back to the LDXR
    ];
    let bytes: Vec<u8> = code.into_iter().flat_map(u32::to_le_bytes).collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns + 1);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert_eq!(
        engine.insns_retired,
        DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns + 1,
        "one JIT insn plus one bounded interpreter batch should retire"
    );

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 1);
    assert_eq!(
        stats.fallback_insns.get(),
        DEFAULT_RUNTIME_CONFIG.interp_fallback_batch_insns
    );
    assert_eq!(stats.unsupported_block_starts.get(), 1);
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.block_cache_misses.get() >= 1);
    assert_eq!(stats.unsupported_opcodes.total(), 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_adrp_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1234, &encode_adrp(0, 0, 0).to_le_bytes());
    engine.set_pc(0x1234);

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x1000);
    assert_eq!(a64.pc, 0x1238);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_orr_reg_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &encode_orr_reg(1, 0, 2, 4, 1, 0).to_le_bytes());
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x1);
        a64.write_x(2, 0x10);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x101);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldrb_reg_offset_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0x3862_6820u32.to_le_bytes()); // LDRB W0, [X1, X2]
    engine.load_bytes(0x2003, &[0xAB]);
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x2000);
        a64.write_x(2, 3);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0xAB);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldrb_reg_offset_sxtw_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0x3860_CA41u32.to_le_bytes()); // LDRB W1, [X18, W0, SXTW]
    engine.load_bytes(0x2005, &[0x7F]);
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 5);
        a64.write_x(18, 0x2000);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(1), 0x7F);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ldr_x_pre_index_preserves_pinned_x1() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0xF841_8C24u32.to_le_bytes()); // LDR X4, [X1, #24]!
    engine.load_bytes(0x2018, &0x1122_3344_5566_7788u64.to_le_bytes());
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(1, 0x2000);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(4), 0x1122_3344_5566_7788);
    assert_eq!(
        a64.read_x(1),
        0x2018,
        "pre-index writeback must preserve X1"
    );
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_ubfm_compiles_without_fallback() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    engine.load_bytes(0x1000, &0xD344_FC00u32.to_le_bytes()); // LSR X0, X0, #4 (UBFM)
    engine.set_pc(0x1000);
    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 0xFF00);
    }

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 0x0FF0);
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert_eq!(stats.fallback_count.get(), 0);
    assert!(stats.unsupported_opcodes.cardinality() == 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_se_elf_smoke_runs_without_native_fault() {
    // Downloaded asset, absent from a clean checkout.
    if !std::path::Path::new(DEFAULT_INFLATE_TEST).exists() {
        return;
    }

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        256 * 1024 * 1024,
    );
    engine
        .load_aarch64_elf(
            DEFAULT_INFLATE_TEST,
            &["inflate_test"],
            &[
                "HOME=/tmp/home/pmallapp",
                "TERM=dumb",
                "PATH=/usr/bin:/bin",
                "LANG=C",
                "USER=helm",
            ],
        )
        .expect("load AArch64 ELF");
    engine.set_jit(true).unwrap();

    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert!(engine.insns_retired >= 1);

    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_executed.get() >= 1 || stats.fallback_count.get() >= 1,
        "SE-mode JIT should retire work through either compiled blocks or bounded fallback"
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_perf_stats_report_cache_metadata() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 1, 0, 0),
        encode_b(-1), // self-loop on the branch instruction
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.compiled_guest_insns.get() >= stats.blocks_compiled.get());
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.cache_entries >= 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_aarch64_branchy_loop_reports_longer_compiled_blocks() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_cbnz(1, 2, 2),           // CBNZ X2, +8 -> skip ADD if x2 != 0
        encode_add_imm(1, 0, 1, 1, 1),  // ADD X1, X1, #1
        encode_add_imm(1, 0, 2, 2, 1),  // ADD X2, X2, #1
        encode_subs_imm(1, 0, 1, 0, 0), // SUBS X0, X0, #1
        encode_b_cond(1, -4),           // B.NE back to 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 3);
        a64.write_x(1, 10);
        a64.write_x(2, 0);
    }

    // The whole 5-instruction block: `run_jit(n)` no longer enters a block
    // that holds more than `n` instructions (#119).
    let stop = engine.run_jit(5);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(
        stats.compiled_guest_insns.get() >= 4,
        "expected at least one branch-heavy block to compile past the conditional branch"
    );
    assert!(
        stats.compiled_guest_insns.get() / stats.blocks_compiled.get() >= 4,
        "average compiled block length should reflect conditional fallthrough continuity"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_aarch64_multi_block_hot_loop_compiles_trace_candidate() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [
        encode_b(2),  // 0x1000 -> 0x1008
        0xD503_201F,  // nop padding at 0x1004
        encode_b(-2), // 0x1008 -> 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(140);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.traces_compiled.get() >= 1);
    assert!(stats.trace_guest_insns.get() >= 1);
    assert_eq!(stats.traces_executed.get(), 0);
    assert!(stats.trace_cache_entries >= 1);
}

#[cfg(feature = "jit-stencil")]
#[test]
fn jit_rv64_perf_stats_report_cache_activity() {
    let mut engine = HelmEngine::new(
        Isa::RiscV,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [encode_rv64_addi(1, 1, 1), encode_rv64_jal(0, -4)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);
    assert_eq!(engine.insns_retired, 8);

    let stats = engine.jit_perf_stats();
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.compiled_guest_insns.get() >= stats.blocks_compiled.get());
    assert!(stats.block_cache_hits.get() >= 1);
    assert!(stats.block_cache_misses.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.cache_entries >= 1);
}

#[cfg(any(feature = "jit-dynasm", feature = "jit-tiered"))]
#[test]
fn jit_trace_cache_invalidation_updates_retire_stats() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_guard_test_trace(0x1000, 0x1010));

    engine.invalidate_jit_traces(TraceInvalidationEvent::AddressSpaceChange);

    assert!(engine
        .jit_trace_cache
        .as_ref()
        .expect("trace cache")
        .is_empty());
    let stats = engine.jit_perf_stats();
    assert_eq!(stats.trace_retired.get(), 1);
    assert_eq!(stats.trace_cache_entries, 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_lookup_ordering_updates_hit_and_miss_stats_before_dispatch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let bytes: Vec<u8> = [encode_b(0)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_test_trace(0x1000));

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.trace_cache_hits.get() >= 1);
    assert_eq!(stats.traces_executed.get(), 0);
    assert!(stats.block_cache_hits.get() >= 1);

    engine.set_pc(0x1100);
    engine.load_bytes(0x1100, &encode_b(0).to_le_bytes());
    let stop = engine.run_jit(1);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(stats.trace_cache_misses.get() >= 1);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_executes_enabled_trace_before_block_cache() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_add_imm(1, 0, 1, 1, 1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_linear_test_trace(0x1000));

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(1), 2);
    assert_eq!(a64.pc, 0x1008);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert!(stats.trace_cache_hits.get() >= 1);
    assert_eq!(stats.blocks_executed.get(), 0);
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_guard_exit_resumes_in_block_jit_and_updates_stats() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Functional,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let bytes: Vec<u8> = [
        encode_add_imm(1, 0, 1, 1, 1), // x1 += 1
        encode_cbnz(1, 3, 0),          // if x0 != 0, jump to 0x1010
        encode_add_imm(1, 0, 1, 1, 1), // off-trace fallthrough
        0xD503_201F,                   // padding at 0x100c
        encode_b(0),                   // 0x1010 self-loop
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    engine.load_bytes(0x1000, &bytes);
    engine.set_pc(0x1000);
    engine
        .jit_trace_cache
        .as_mut()
        .expect("trace cache")
        .insert(make_test_trace(0x1000));

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 1);
        a64.write_x(1, 0);
    }

    let stop = engine.run_jit(3);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), 2);
    assert_eq!(a64.pc, 0x1010);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(stats.trace_guard_exits.get(), 1);
    assert!(stats.blocks_executed.get() >= 1);
}

#[cfg(feature = "jit-stencil")]
#[test]
fn jit_aarch64_system_mode_compiles_identity_mapped_block() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_b(-1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");
    engine.set_pc(0x1000);

    let stop = engine.run_jit(8);
    assert_eq!(stop, crate::StopReason::Quantum);

    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_compiled.get() >= 1,
        "system-mode JIT should compile from system memory rather than hand off immediately"
    );
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_aarch64_system_mode_tiered_uses_dynasm_blocks() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [encode_add_imm(1, 0, 1, 1, 1), encode_b(-1)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");
    engine.set_pc(0x1000);

    let stop = engine.run_jit(u64::from(PROMOTE_THRESHOLD) * 2);
    assert_eq!(stop, crate::StopReason::Quantum);

    // FS compiles with the hot-tier backend from the start: no stencil
    // baseline, no promotion.
    let stats = engine.jit_perf_stats();
    assert_eq!(stats.cache_promotions, 0);
    assert!(stats.blocks_executed.get() >= u64::from(PROMOTE_THRESHOLD));
    assert_eq!(
        jit_cached_block_tier(&mut engine, 0x1000, Some(1)),
        Some(helm_jit::cache::JitTier::Dynasm),
        "FS blocks are compiled by dynasm in a tiered build"
    );
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_syscall_mode_keeps_tiered_stencil_baseline() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::Syscall,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );

    engine.set_jit(true).unwrap();

    assert_eq!(
        engine.jit_backend.as_ref().map(|b| b.name()),
        Some("stencil"),
        "SE mode should keep the stencil baseline when tiered JIT is enabled"
    );
    assert!(
        engine.jit_hot_backend.is_some(),
        "SE mode should keep the dynasm hot-tier backend available"
    );
}
