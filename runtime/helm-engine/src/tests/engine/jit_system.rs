use super::helpers::*;
use super::*;

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_el2_resumes_after_unsupported_start_batch() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit(true).unwrap();
    engine.set_jit_runtime_config(JitRuntimeConfig {
        interp_fallback_batch_insns: 1,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    let bytes: Vec<u8> = [
        encode_ldxr(2, 31), // LDXR X2, [SP] -> unsupported by JIT, interpreter fallback
        encode_add_imm(1, 0, 1, 0, 0),
        encode_b(-1), // 0x1008 -> 0x1004
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x1800;
    a64.pc = 0x1000;

    let stop = engine.run_jit(5);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");
    assert_eq!(a64.read_x(0), 2);
    // LDXR X2, [SP] reads from address 0x1800 (zeroed memory) -> X2 = 0.
    assert_eq!(
        a64.read_x(2),
        0,
        "LDXR result should be preserved across fallback resume"
    );
    assert_eq!(a64.pc, 0x1004);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.fallback_count.get(), 1);
    assert_eq!(stats.fallback_insns.get(), 1);
    assert_eq!(stats.unsupported_block_starts.get(), 1);
    assert_eq!(stats.unsupported_opcodes.total(), 1);
    assert!(stats.blocks_compiled.get() >= 1);
    assert!(stats.blocks_executed.get() >= 1);
    assert!(stats.block_cache_hits.get() >= 1);
}

#[cfg(feature = "jit")]
#[test]
fn jit_vs_interp_mrs_msr_cpacr_block() {
    // Reproduce the L4Re entry block:
    //   ADRP x9, page       (sets x9 to a page address)
    //   ADD  x9, x9, #0x370
    //   MOV  sp, x9
    //   MRS  x8, CPACR_EL1  <- first system register access
    //   ORR  x8, x8, #0x300000
    //   MSR  CPACR_EL1, x8
    //   MOV  x19, x0
    //   RET                 (terminate block)
    //
    // We use a simpler block: MRS x0, CPACR_EL1; RET
    let code: Vec<u8> = [
        0xD538_1040u32, // MRS X0, CPACR_EL1
        0xD65F_03C0u32, // RET (X30)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();

    // -- Interpreter run --
    let mut engine_i = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    let mut sys_i = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    sys_i.ram.load_bytes(0x1000, &code);
    engine_i
        .install_test_aarch64_system_board(sys_i)
        .expect("install");
    {
        let a = engine_i
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("state");
        a.current_el = 2;
        a.spsel = true;
        a.sp_el2 = 0x1800;
        a.pc = 0x1000;
        a.x[30] = 0x1000; // RET target (loop back)
        a.cpacr_el1 = 0x0; // initial CPACR value
    }
    let stop_i = engine_i.run(2);
    assert_eq!(stop_i, crate::StopReason::Quantum);
    let a_i = engine_i
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    let x0_interp = a_i.read_x(0);

    // -- JIT run --
    let mut engine_j = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine_j.set_jit(true).unwrap();
    let mut sys_j = HelmAddressSpace::new(FlatMem::new(0, 0x2000));
    sys_j.ram.load_bytes(0x1000, &code);
    engine_j
        .install_test_aarch64_system_board(sys_j)
        .expect("install");
    {
        let a = engine_j
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("state");
        a.current_el = 2;
        a.spsel = true;
        a.sp_el2 = 0x1800;
        a.pc = 0x1000;
        a.x[30] = 0x1000;
        a.cpacr_el1 = 0x0;
    }
    let stop_j = engine_j.run_jit(2);
    assert_eq!(stop_j, crate::StopReason::Quantum);
    let a_j = engine_j
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("state");
    let x0_jit = a_j.read_x(0);

    assert_eq!(
        x0_interp, x0_jit,
        "MRS CPACR_EL1 should produce same result: interp={x0_interp:#x} jit={x0_jit:#x}"
    );
}

#[cfg(feature = "jit-tiered")]
#[test]
fn jit_system_mode_el2_complex_ldst_runs_as_dynasm_code() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x4000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x4000));
    let bytes: Vec<u8> = [
        0xF841_8C24u32, // LDR X4, [X1, #24]!
        encode_b(-1),   // 0x1004 -> 0x1000
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &bytes);
    sys_mem
        .ram
        .load_bytes(0x2018, &0x1122_3344_5566_7788u64.to_le_bytes());
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x1800;
    a64.pc = 0x1000;
    a64.write_x(1, 0x2000);

    let stop = engine.run_jit(2);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");
    assert_eq!(a64.read_x(4), 0x1122_3344_5566_7788);
    assert_eq!(
        a64.read_x(1),
        0x2018,
        "pre-index writeback must survive dynasm fallback"
    );
    assert_eq!(a64.pc, 0x1000);

    // The stencil backend rejects pre/post-indexed addressing, but FS now
    // compiles with dynasm where it is built, through the interpreter's own
    // memory path, so the block runs compiled and the pre-index writeback
    // above comes from compiled code.
    let stats = engine.jit_perf_stats();
    assert_eq!(
        stats.fallback_count.get(),
        0,
        "complex addressing in System mode must compile with dynasm"
    );
    assert!(stats.blocks_executed.get() >= 1);
}
#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_config_is_forced_off_in_system_mode() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x2000,
    );
    engine.set_jit_runtime_config(JitRuntimeConfig {
        trace_dispatch_enabled: true,
        ..DEFAULT_RUNTIME_CONFIG
    });

    let effective = engine.effective_jit_runtime_config();
    assert!(
        !effective.trace_dispatch_enabled,
        "system mode must keep live trace dispatch disabled"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_guard_exit_retires_after_repeated_se_hits() {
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
        encode_add_imm(1, 0, 1, 0, 0), // x0 += 1
        encode_cbnz(1, 3, 0),          // if x0 != 0, jump to 0x1010
        0xD503_201F,                   // padding at 0x1008
        0xD503_201F,                   // padding at 0x100c
        encode_b(-4),                  // 0x1010 -> 0x1000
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
        .insert(make_guard_test_trace(0x1000, 0x1010));

    {
        let a64 = engine
            .session
            .aarch64_mut()
            .and_then(Aarch64Core::state_mut)
            .expect("functional AArch64 state");
        a64.write_x(0, 1);
    }

    // 16 x (2-instruction trace + 1-instruction block), then the
    // 2-instruction block and the 1-instruction block once more. (This was
    // `* 3 + 2` while `run_jit` ran the last block past the budget, #119.)
    let stop = engine.run_jit(u64::from(GUARD_MISS_THRESHOLD) * 3 + 3);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("functional AArch64 state");
    assert_eq!(a64.read_x(0), u64::from(GUARD_MISS_THRESHOLD) + 2);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), u64::from(GUARD_MISS_THRESHOLD));
    assert_eq!(
        stats.trace_guard_exits.get(),
        u64::from(GUARD_MISS_THRESHOLD)
    );
    assert_eq!(stats.trace_retired.get(), 1);
    assert_eq!(stats.trace_cache_entries, 0);
    assert!(
        stats.blocks_executed.get() >= u64::from(GUARD_MISS_THRESHOLD) + 1,
        "block JIT should take over after trace retirement"
    );
}

#[cfg(all(feature = "jit-dynasm", not(feature = "jit-stencil")))]
#[test]
fn jit_trace_dispatch_executes_fused_subs_bne_fallthrough() {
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

    let bytes: Vec<u8> = [
        encode_subs_imm(1, 0, 1, 0, 0),
        encode_b_cond(1, 3),
        encode_add_imm(1, 0, 1, 1, 1),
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
        .insert(make_fused_subs_bne_trace(0x1000, 0x1010));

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
    assert_eq!(a64.read_x(0), 0);
    assert_eq!(a64.read_x(1), 1);
    assert_eq!(a64.pc, 0x100c);

    let stats = engine.jit_perf_stats();
    assert_eq!(stats.traces_executed.get(), 1);
    assert_eq!(stats.trace_guard_exits.get(), 0);
    assert_eq!(stats.blocks_executed.get(), 0);
}

/// Regression test for the L4Re-style function prologue that crashed
/// at guest PC 0x4100475c with pre-index STP, post-index LDR, and
/// indirect BR.  Exercises the full FS-mode dynasm path.
#[cfg(feature = "jit-tiered")]
#[test]
fn jit_system_mode_fs_prologue_pre_post_index_block() {
    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));

    // L4Re-style function prologue block:
    //   0x1000: STP X29, X30, [SP, #-32]!
    //   0x1004: MOV X29, SP  (ADD X29, SP, #0)
    //   0x1008: STR X19, [SP, #16]
    //   0x100c: MOV X19, X0  (ORR X19, XZR, X0)
    //   0x1010: LDR X1, [X19], #56  (post-index)
    //   0x1014: LDR X1, [X1, #0]
    //   0x1018: BR X1
    //   0x101c: NOP (padding)
    // BR target at 0x1020:
    //   0x1020: ADD X5, X5, #1
    //   0x1024: B 0x1020
    let code: Vec<u8> = [
        0xA9BE_7BFDu32,                // STP X29, X30, [SP, #-32]!
        0x9100_03FD,                   // MOV X29, SP
        0xF900_0BF3,                   // STR X19, [SP, #16]
        0xAA00_03F3,                   // MOV X19, X0
        0xF843_8661,                   // LDR X1, [X19], #56
        0xF940_0021,                   // LDR X1, [X1, #0]
        0xD61F_0020,                   // BR X1
        0xD503_201F,                   // NOP
        encode_add_imm(1, 0, 1, 5, 5), // ADD X5, X5, #1
        encode_b(-1),                  // B .-4
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    // mem[0x2000] = 0x3000 (pointer for first LDR)
    sys_mem
        .ram
        .load_bytes(0x2000, &0x0000_0000_0000_3000u64.to_le_bytes());
    // mem[0x3000] = 0x1020 (BR target, loaded by second LDR)
    sys_mem
        .ram
        .load_bytes(0x3000, &0x0000_0000_0000_1020u64.to_le_bytes());

    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install test system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 system cpu state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;
    a64.write_x(0, 0x2000);
    a64.write_x(5, 0);
    a64.write_x(19, 0xAAAA);
    a64.write_x(29, 0xBBBB);
    a64.write_x(30, 0xCCCC);

    let stop = engine.run_jit(12);
    assert_eq!(stop, crate::StopReason::Quantum);

    let a64 = engine
        .session
        .aarch64()
        .and_then(Aarch64Core::state)
        .expect("aarch64 system cpu state");

    // SP = 0x8000 - 32 = 0x7FE0
    assert_eq!(a64.current_sp(), 0x7FE0, "SP after pre-index STP");
    // X29 = SP = 0x7FE0
    assert_eq!(a64.read_x(29), 0x7FE0, "X29 = SP after MOV");
    // X19 = 0x2000 + 56 = 0x2038 (post-index writeback)
    assert_eq!(a64.read_x(19), 0x2038, "X19 after post-index writeback");
    // X5 incremented by target loop
    assert!(a64.read_x(5) >= 1, "target block executed at least once");

    // As in `jit_system_mode_el2_complex_ldst_runs_as_dynasm_code`, the
    // pre-indexed STP is compiled by dynasm, not interpreted.
    let stats = engine.jit_perf_stats();
    assert_eq!(
        stats.fallback_count.get(),
        0,
        "pre/post-index prologue in System mode must compile with dynasm"
    );
    assert!(stats.blocks_executed.get() >= 1);
}

// -- JIT FS-mode device write test -----------------------------------------------

use std::sync::atomic::{AtomicU64, Ordering};

/// Mock device that records write count and last written value via atomics
/// so we can inspect them after the JIT run.
struct WriteCounterDevice {
    write_count: Arc<AtomicU64>,
    last_val: Arc<AtomicU64>,
}

impl WriteCounterDevice {
    fn new(write_count: Arc<AtomicU64>, last_val: Arc<AtomicU64>) -> Self {
        Self {
            write_count,
            last_val,
        }
    }
}

impl helm_devices::Device for WriteCounterDevice {
    fn read(&mut self, _offset: u64, _size: usize) -> u64 {
        0
    }
    fn write(&mut self, _offset: u64, _size: usize, val: u64) {
        self.write_count.fetch_add(1, Ordering::Relaxed);
        self.last_val.store(val, Ordering::Relaxed);
    }
    fn region_size(&self) -> u64 {
        0x1000
    }
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_fs_store_reaches_device() {
    // Device at PA 0x0800_0000 (outside RAM 0..0x10000).
    const DEVICE_BASE: u64 = 0x0800_0000;

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));

    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    // Code at PA 0x1000:
    //   MOVZ X0, #0x42            ; X0 = 0x42
    //   MOVZ X1, #0x0800, LSL#16  ; X1 = 0x0800_0000
    //   STR  X0, [X1, #0]         ; store 0x42 to device
    //   B    .-4                   ; loop back to STR
    let code: Vec<u8> = [
        encode_movz(0, 0x42, 0),    // MOVZ X0, #0x42
        encode_movz(1, 0x0800, 1),  // MOVZ X1, #0x0800_0000
        encode_str_x_uimm(0, 1, 0), // STR X0, [X1, #0]
        encode_b(-1),               // B .-4 (back to STR)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board with device");

    // Start at EL1, MMU off, identity mapped.
    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;

    // Run enough instructions for the block to compile and execute several times.
    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    let lv = last_val.load(Ordering::Relaxed);
    assert!(wc > 0, "device should receive at least one write, got {wc}");
    assert_eq!(lv, 0x42, "device should receive value 0x42, got {lv:#x}");
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_fs_store_reaches_device_el2() {
    // Same as above but at EL2, mimicking L4Re boot scenario.
    const DEVICE_BASE: u64 = 0x0900_0000; // PL011 UART address

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));

    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    // Code at PA 0x1000:
    //   MOVZ X0, #0x48            ; X0 = 'H'
    //   MOVZ X1, #0x0900, LSL#16  ; X1 = 0x0900_0000 (UART base)
    //   STRB W0, [X1, #0]         ; write char to UART data register (byte write)
    //   ADD  X0, X0, #1           ; next char
    //   B    .-8                   ; loop back to STRB
    fn encode_strb_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
        (0b00111001_00u32 << 22) | (imm12 << 10) | (rn << 5) | rt
    }
    let code: Vec<u8> = [
        encode_movz(0, 0x48, 0),       // MOVZ X0, #'H'
        encode_movz(1, 0x0900, 1),     // MOVZ X1, #0x0900_0000
        encode_strb_uimm(0, 1, 0),     // STRB W0, [X1, #0]
        encode_add_imm(1, 0, 1, 0, 0), // ADD X0, X0, #1
        encode_b(-2),                  // B .-8 (back to STRB)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board with device");

    // Start at EL2, MMU off (L4Re boot scenario).
    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 2;
    a64.spsel = true;
    a64.sp_el2 = 0x8000;
    a64.pc = 0x1000;

    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    let lv = last_val.load(Ordering::Relaxed);
    assert!(
        wc > 0,
        "EL2: device should receive at least one write, got {wc}"
    );
    assert!(
        lv >= 0x48,
        "EL2: device should receive ASCII value >= 'H', got {lv:#x}"
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_system_mode_isb_terminates_block_for_mmu_refresh() {
    // Verify that ISB terminates a JIT block in FS mode so the MmuConfig
    // snapshot is refreshed after system register writes (e.g., MSR SCTLR).
    //
    // Sequence:
    //   MOVZ X0, #0x42
    //   ISB              ; should terminate the block
    //   MOVZ X1, #0x0800, LSL#16
    //   STR  X0, [X1]    ; store to device
    //   B    .-4          ; loop
    //
    // If ISB does NOT terminate the block, the MOVZ+ISB+MOVZ+STR would be
    // in one block and the MmuConfig wouldn't refresh. By checking that
    // the device receives writes, we confirm ISB caused a block break and
    // the dispatch context was rebuilt.
    const DEVICE_BASE: u64 = 0x0800_0000;

    let write_count = Arc::new(AtomicU64::new(0));
    let last_val = Arc::new(AtomicU64::new(0));
    let dev = WriteCounterDevice::new(Arc::clone(&write_count), Arc::clone(&last_val));

    let mut sys_mem = HelmAddressSpace::new(FlatMem::new(0, 0x1_0000));
    sys_mem.add_device(DEVICE_BASE, Box::new(dev));

    fn encode_isb() -> u32 {
        0xD5033FDF // ISB SY
    }

    let code: Vec<u8> = [
        encode_movz(0, 0x42, 0),    // MOVZ X0, #0x42
        encode_isb(),               // ISB
        encode_movz(1, 0x0800, 1),  // MOVZ X1, #0x0800_0000
        encode_str_x_uimm(0, 1, 0), // STR X0, [X1]
        encode_b(-2),               // B .-8 (back to STR)
    ]
    .into_iter()
    .flat_map(u32::to_le_bytes)
    .collect();
    sys_mem.ram.load_bytes(0x1000, &code);

    let mut engine = HelmEngine::new(
        Isa::AArch64,
        ExecMode::System,
        VirtualTiming::new(1.0),
        0,
        0x1_0000,
    );
    engine.set_jit(true).unwrap();
    engine
        .install_test_aarch64_system_board(sys_mem)
        .expect("install system board");

    let a64 = engine
        .session
        .aarch64_mut()
        .and_then(Aarch64Core::state_mut)
        .expect("aarch64 state");
    a64.current_el = 1;
    a64.spsel = true;
    a64.sp_el1 = 0x8000;
    a64.pc = 0x1000;

    let _stop = engine.run_jit(200);

    let wc = write_count.load(Ordering::Relaxed);
    assert!(
        wc > 0,
        "device should receive writes after ISB block break, got {wc}"
    );

    // The block really was split at the ISB, and the compiled block count is
    // the evidence: the JIT compiled the MOVZ-only prefix, which can only
    // exist as its own block if the ISB terminated it. The block *starting*
    // at the ISB is not compiled, because the stencil backend has no ISB
    // template and System mode deliberately has no dynasm fallback, so it
    // runs interpreted -- hence >= 1 rather than the >= 2 this asserted
    // before that fallback was removed.
    let stats = engine.jit_perf_stats();
    assert!(
        stats.blocks_compiled.get() >= 1,
        "ISB should split the block, leaving the MOVZ prefix compilable: got {}",
        stats.blocks_compiled.get()
    );
}

#[cfg(feature = "jit")]
#[test]
fn jit_l4re_lockstep_register_comparison() {
    let elf_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../..",
        "/assets/aarch64/boot/l4re/l4re_hello-2_arm_virt.elf"
    );
    if !std::path::Path::new(elf_path).exists() {
        return;
    }

    fn make_engine() -> HelmEngine<VirtualTiming> {
        let elf_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../..",
            "/assets/aarch64/boot/l4re/l4re_hello-2_arm_virt.elf"
        );
        let bp = crate::platform::arm_virt::arm_virt_boot_policy_from_override(Some(2)).unwrap();
        let built = crate::platform::arm_virt::build_loaded_arm_virt_system_auto_dtb(
            elf_path,
            None,
            None,
            128,
            1,
            crate::platform::arm_virt::ArmVirtGicVersion::V2,
            bp,
            Box::new(helm_devices::NullCharBackend),
        )
        .expect("load");
        let mut e = HelmEngine::new(
            Isa::AArch64,
            ExecMode::System,
            VirtualTiming::new(1.0),
            0,
            128 * 1024 * 1024,
        );
        e.install_built_system(built).unwrap();
        e
    }

    fn compare_at(n: u64) -> bool {
        let mut ej = make_engine();
        ej.set_jit(true).unwrap();
        ej.run_jit(n);
        let rj = ej.insns_retired;
        let mut ei = make_engine();
        ei.run(rj);
        let ai = ei.session.aarch64().and_then(Aarch64Core::state).unwrap();
        let aj = ej.session.aarch64().and_then(Aarch64Core::state).unwrap();
        ai.pc == aj.pc
            && ai.nzcv == aj.nzcv
            && ai.current_sp() == aj.current_sp()
            && (0..31).all(|i| ai.x[i] == aj.x[i])
    }

    let max = 20_000u64;
    if compare_at(max) {
        eprintln!("MATCH at {max}");
        return;
    }

    let (mut lo, mut hi) = (0u64, max);
    while hi - lo > 100 {
        let mid = (lo + hi) / 2;
        if compare_at(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
        eprintln!("bisect: [{lo}, {hi}]");
    }

    // Print details
    let mut ej = make_engine();
    ej.set_jit(true).unwrap();
    ej.run_jit(hi);
    let rj = ej.insns_retired;
    let mut ei = make_engine();
    ei.run(rj);
    let ai = ei.session.aarch64().and_then(Aarch64Core::state).unwrap();
    let aj = ej.session.aarch64().and_then(Aarch64Core::state).unwrap();
    eprintln!("First divergence at budget ~{hi} (retired={rj}):");
    eprintln!("  PC: i={:#x} j={:#x}", ai.pc, aj.pc);
    if ai.current_sp() != aj.current_sp() {
        eprintln!("  SP: i={:#x} j={:#x}", ai.current_sp(), aj.current_sp());
    }
    for r in 0..31 {
        if ai.x[r] != aj.x[r] {
            eprintln!("  X{r}: i={:#x} j={:#x}", ai.x[r], aj.x[r]);
        }
    }
    let stats = ej.jit_perf_stats();
    eprintln!(
        "  JIT: compiled={} fallbacks={}",
        stats.blocks_compiled.get(),
        stats.fallback_count.get()
    );
    for (op, cnt) in stats.unsupported_opcodes.snapshot() {
        eprintln!("    unsupported: {op} x{cnt}");
    }
}
