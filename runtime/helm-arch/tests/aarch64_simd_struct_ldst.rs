//! AdvSIMD load/store structure (LD1-LD4, ST1-ST4, LDnR, lane, post-index).
//!
//! Issue #47: every single-structure form decoded as a plain LD1/ST1 lane op
//! with no structure count, replicate flag or post-index, and read the base as
//! `a.x[rn]` (a panic for rn=31 = SP). Multiple-structure LD2-4/ST2-4 raised
//! IllegalInstruction. The expected values below match QEMU.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
use helm_arch::aarch64::insn::Opcode;
use helm_core::{AccessType, MemFault, MemInterface};

const DATA: u64 = 0x10_0000;

struct Mem {
    data: Vec<u8>,
}

impl MemInterface for Mem {
    fn read(&mut self, addr: u64, size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        let off = (addr & 0xF_FFFF) as usize;
        let mut buf = [0u8; 8];
        buf[..size].copy_from_slice(&self.data[off..off + size]);
        Ok(u64::from_le_bytes(buf))
    }
    fn write(&mut self, addr: u64, size: usize, val: u64, _ty: AccessType) -> Result<(), MemFault> {
        let off = (addr & 0xF_FFFF) as usize;
        self.data[off..off + size].copy_from_slice(&val.to_le_bytes()[..size]);
        Ok(())
    }
}

/// Memory at DATA holds bytes 1, 2, 3, ... (so byte i is i + 1).
fn setup() -> (Aarch64ArchState, Mem) {
    let mut m = Mem {
        data: vec![0u8; 0x10_0000],
    };
    for i in 0..256usize {
        m.data[(DATA as usize & 0xF_FFFF) + i] = (i + 1) as u8;
    }
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    (a, m)
}

fn run(a: &mut Aarch64ArchState, m: &mut Mem, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, m, None).expect("execute");
}

fn opcode(raw: u32) -> Opcode {
    decode(raw, 0x1000).expect("decode").opcode
}

/// Little-endian value of `n` bytes of the test pattern starting at byte `i`.
fn pat(i: usize, n: usize) -> u128 {
    (0..n).fold(0u128, |acc, k| {
        acc | (((i + k + 1) as u128 & 0xFF) << (8 * k))
    })
}

const FILL: u128 = 0xAAAA_BBBB_CCCC_DDDD_EEEE_FFFF_1111_2222;

// Issue #47: the lane arm indexed `a.x[31]` for rn=31 and panicked.
#[test]
fn lane_load_with_sp_base_does_not_panic_and_updates_sp() {
    let (mut a, mut m) = setup();
    a.sp = DATA;
    a.x[7] = 16;
    a.v[24] = FILL;
    run(&mut a, &mut m, 0x0dc703f8); // ld1 {v24.b}[0], [sp], x7
    assert_eq!(a.v[24], (FILL & !0xFF) | 1);
    assert_eq!(a.sp, DATA + 16);
}

// Issue #47: replicate loads were decoded as a one-byte lane load.
#[test]
fn ld1r_with_sp_base_replicates_and_updates_sp() {
    let (mut a, mut m) = setup();
    a.sp = DATA;
    a.v[1] = FILL;
    run(&mut a, &mut m, 0x0d40c3e1); // ld1r {v1.8b}, [sp]
    assert_eq!(a.v[1], 0x0101_0101_0101_0101);
    assert_eq!(a.sp, DATA);
}

// Issue #47: LD1R loaded one byte and kept the rest of the register.
#[test]
fn ld1r_1d_register_post_index_replicates_whole_element() {
    let (mut a, mut m) = setup();
    a.x[27] = DATA;
    a.x[16] = 5;
    a.v[3] = FILL;
    run(&mut a, &mut m, 0x0dd0cf63); // ld1r {v3.1d}, [x27], x16
    assert_eq!(a.v[3], pat(0, 8));
    assert_eq!(a.x[27], DATA + 5);
}

// Issue #47: LD1R .2d decoded as a lane load.
#[test]
fn ld1r_2d_replicates_into_both_halves_with_immediate_post_index() {
    let (mut a, mut m) = setup();
    a.x[10] = DATA;
    run(&mut a, &mut m, 0x4ddfcd5a); // ld1r {v26.2d}, [x10], #8
    assert_eq!(a.v[26], pat(0, 8) | (pat(0, 8) << 64));
    assert_eq!(a.x[10], DATA + 8);
}

// Issue #47: LDnR with Q=0 must zero the upper half; n>1 loads n elements.
#[test]
fn ld2r_with_q0_loads_two_registers_and_clears_upper_half() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    a.v[0] = FILL;
    a.v[1] = FILL;
    run(&mut a, &mut m, 0x0d60c000); // ld2r {v0.8b, v1.8b}, [x0]
    assert_eq!(a.v[0], 0x0101_0101_0101_0101);
    assert_eq!(a.v[1], 0x0202_0202_0202_0202);
}

// Issue #47: LD3R post-index by the transferred size, with register wrap.
#[test]
fn ld3r_wraps_v31_to_v0_and_post_increments_by_transfer_size() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    run(&mut a, &mut m, 0x4ddfe81e); // ld3r {v30.4s, v31.4s, v0.4s}, [x0], #12
    let e = |i: usize| {
        let w = pat(i, 4);
        w | (w << 32) | (w << 64) | (w << 96)
    };
    assert_eq!(a.v[30], e(0));
    assert_eq!(a.v[31], e(4));
    assert_eq!(a.v[0], e(8));
    assert_eq!(a.x[0], DATA + 12);
}

// Issue #47: the second register of an LD2 lane load was never loaded.
#[test]
fn ld2_lane_d_loads_both_registers() {
    let (mut a, mut m) = setup();
    a.x[18] = DATA;
    a.x[23] = 32;
    a.v[8] = FILL;
    a.v[9] = FILL;
    run(&mut a, &mut m, 0x0df78648); // ld2 {v8.d, v9.d}[0], [x18], x23
    assert_eq!(a.v[8], (FILL & !(u64::MAX as u128)) | pat(0, 8));
    assert_eq!(a.v[9], (FILL & !(u64::MAX as u128)) | pat(8, 8));
    assert_eq!(a.x[18], DATA + 32);
}

// Issue #47: LD4 lane was a stub.
#[test]
fn ld4_lane_s_loads_four_registers_and_post_increments() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    for r in 4..8 {
        a.v[r] = FILL;
    }
    run(&mut a, &mut m, 0x0dffa004); // ld4 {v4.s-v7.s}[0], [x0], #16
    for (k, r) in (4..8).enumerate() {
        assert_eq!(a.v[r], (FILL & !0xFFFF_FFFFu128) | pat(4 * k, 4));
    }
    assert_eq!(a.x[0], DATA + 16);
}

// Issue #47: LD3 lane with a non-zero lane index.
#[test]
fn ld3_lane_h3_loads_lane_three_of_each_register() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    for r in 0..3 {
        a.v[r] = FILL;
    }
    run(&mut a, &mut m, 0x0d407800); // ld3 {v0.h, v1.h, v2.h}[3], [x0]
    for r in 0..3usize {
        let sh = 3 * 16;
        let want = (FILL & !(0xFFFFu128 << sh)) | (pat(2 * r, 2) << sh);
        assert_eq!(a.v[r], want);
    }
}

// Issue #47: ST1 lane ignored post-index, leaving the base unchanged.
#[test]
fn st1_lane_with_immediate_post_index_updates_base() {
    let (mut a, mut m) = setup();
    a.x[7] = DATA + 0x80;
    a.v[6] = 0x1122_3344;
    run(&mut a, &mut m, 0x0d9f80e6); // st1 {v6.s}[0], [x7], #4
    assert_eq!(
        m.read(DATA + 0x80, 4, AccessType::Load).unwrap(),
        0x1122_3344
    );
    assert_eq!(a.x[7], DATA + 0x84);
}

// Issue #47: ST4 lane was a stub.
#[test]
fn st4_lane_b5_stores_one_byte_from_each_of_four_registers() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA + 0x80;
    for r in 0..4u128 {
        a.v[r as usize] = (0x10 + r) << 40;
    }
    run(&mut a, &mut m, 0x0d203400); // st4 {v0.b-v3.b}[5], [x0]
    for r in 0..4u64 {
        let b = m.read(DATA + 0x80 + r, 1, AccessType::Load).unwrap();
        assert_eq!(b, 0x10 + r);
    }
    assert_eq!(m.read(DATA + 0x84, 1, AccessType::Load).unwrap(), 0x85);
}

// Issue #47: ST2 lane D with Q=1 selects lane 1.
#[test]
fn st2_lane_d1_stores_upper_doubleword_of_both_registers() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA + 0x80;
    a.v[0] = 0xAAu128 << 64;
    a.v[1] = 0xBBu128 << 64;
    run(&mut a, &mut m, 0x4d208400); // st2 {v0.d, v1.d}[1], [x0]
    assert_eq!(m.read(DATA + 0x80, 8, AccessType::Load).unwrap(), 0xAA);
    assert_eq!(m.read(DATA + 0x88, 8, AccessType::Load).unwrap(), 0xBB);
}

// Issue #47: LD2 multiple-structure raised IllegalInstruction.
#[test]
fn ld2_multiple_4s_deinterleaves_into_two_registers() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    run(&mut a, &mut m, 0x4c408800); // ld2 {v0.4s, v1.4s}, [x0]
    let w = |i: usize| pat(4 * i, 4);
    assert_eq!(a.v[0], w(0) | (w(2) << 32) | (w(4) << 64) | (w(6) << 96));
    assert_eq!(a.v[1], w(1) | (w(3) << 32) | (w(5) << 64) | (w(7) << 96));
}

// Issue #47: LD4 multiple-structure raised IllegalInstruction.
#[test]
fn ld4_multiple_8b_deinterleaves_into_four_registers_and_clears_upper_half() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    a.v[0] = FILL;
    run(&mut a, &mut m, 0x0c400000); // ld4 {v0.8b-v3.8b}, [x0]
    let reg = |r: usize| (0..8).fold(0u128, |acc, e| acc | (((4 * e + r + 1) as u128) << (8 * e)));
    for r in 0..4 {
        assert_eq!(a.v[r], reg(r));
    }
}

// Issue #47: ST3 multiple-structure raised IllegalInstruction.
#[test]
fn st3_multiple_8b_interleaves_three_registers() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA + 0x80;
    a.v[0] = 0x0807_0605_0403_0201;
    a.v[1] = 0x1817_1615_1413_1211;
    a.v[2] = 0x2827_2625_2423_2221;
    run(&mut a, &mut m, 0x0c004000); // st3 {v0.8b, v1.8b, v2.8b}, [x0]
    for e in 0..8u64 {
        for r in 0..3u64 {
            let b = m
                .read(DATA + 0x80 + 3 * e + r, 1, AccessType::Load)
                .unwrap();
            assert_eq!(b, 0x10 * r + e + 1);
        }
    }
}

// Issue #47: ST2 multiple-structure with immediate post-index.
#[test]
fn st2_multiple_4h_post_index_interleaves_and_advances_base() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA + 0x80;
    a.v[0] = 0x0004_0003_0002_0001;
    a.v[1] = 0x0014_0013_0012_0011;
    run(&mut a, &mut m, 0x0c9f8400); // st2 {v0.4h, v1.4h}, [x0], #16
    let mut h = |i: u64| m.read(DATA + 0x80 + 2 * i, 2, AccessType::Load).unwrap();
    assert_eq!((h(0), h(1), h(2), h(3)), (1, 0x11, 2, 0x12));
    assert_eq!(a.x[0], DATA + 0x90);
}

// Neighbour: LD1 multiple with register wrap and register post-index.
#[test]
fn ld1_two_regs_wrap_v31_to_v0_with_register_post_index() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    a.x[2] = 0x40;
    run(&mut a, &mut m, 0x4cc2a01f); // ld1 {v31.16b, v0.16b}, [x0], x2
    assert_eq!(a.v[31], pat(0, 16));
    assert_eq!(a.v[0], pat(16, 16));
    assert_eq!(a.x[0], DATA + 0x40);
}

// Neighbours that already worked and must stay right.
#[test]
fn ld1_single_register_still_loads_all_sixteen_bytes() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    run(&mut a, &mut m, 0x4c407000); // ld1 {v0.16b}, [x0]
    assert_eq!(a.v[0], pat(0, 16));
}

#[test]
fn ld1_two_registers_immediate_post_index_still_advances_by_32() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    run(&mut a, &mut m, 0x4cdfa000); // ld1 {v0.16b, v1.16b}, [x0], #32
    assert_eq!(a.v[1], pat(16, 16));
    assert_eq!(a.x[0], DATA + 32);
}

#[test]
fn st1_2d_still_stores_the_whole_register() {
    let (mut a, mut m) = setup();
    a.x[1] = DATA + 0x80;
    a.v[0] = pat(0x40, 16);
    run(&mut a, &mut m, 0x4c007c20); // st1 {v0.2d}, [x1]
    assert_eq!(
        m.read(DATA + 0x80, 8, AccessType::Load).unwrap() as u128,
        pat(0x40, 8)
    );
}

#[test]
fn ld1_lane_with_x_base_keeps_the_other_lanes() {
    let (mut a, mut m) = setup();
    a.x[0] = DATA;
    a.v[0] = FILL;
    run(&mut a, &mut m, 0x0d409000); // ld1 {v0.s}[1], [x0]
    assert_eq!(
        a.v[0],
        (FILL & !(0xFFFF_FFFFu128 << 32)) | (pat(0, 4) << 32)
    );
}

// Issue #47: unallocated multiple-structure opcode must not decode as a load.
#[test]
fn unallocated_multiple_structure_opcode_is_not_a_load() {
    // 0x4c401000: opcode field bits 15:12 = 0001 (unallocated). It must fault,
    // not be skipped or run as some other transfer.
    assert_eq!(opcode(0x4c401000), Opcode::SimdOther);
    let (mut a, mut m) = setup();
    let insn = decode(0x4c401000, a.pc).expect("decode");
    assert!(execute(&insn, &mut a, &mut m, None).is_err());
}
