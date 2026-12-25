//! AArch64 Load/Store instruction tests.
//!
//! Ported from the reference helm.git `exec_ldst.rs` test suite.
//! Covers: LDR/STR (B/H/W/X, unsigned offset, pre/post, register),
//! LDRS* sign-extending loads, LDP/STP (pre/post/offset),
//! LDXR/STXR exclusive, SWP atomics, load/store via SP.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::insn::Opcode;
use helm_core::{AccessType, MemFault, MemInterface};

// ── Test memory ────────────────────────────────────────────────────────────────

struct TestMem {
    data: Vec<u8>,
}

impl TestMem {
    fn new() -> Self {
        Self {
            data: vec![0u8; 16 * 1024 * 1024],
        }
    }
}

impl MemInterface for TestMem {
    fn read(&mut self, addr: u64, size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        let off = (addr & 0xFF_FFFF) as usize;
        if off + size > self.data.len() {
            return Err(MemFault::AccessFault { addr });
        }
        let mut buf = [0u8; 8];
        buf[..size].copy_from_slice(&self.data[off..off + size]);
        Ok(u64::from_le_bytes(buf))
    }
    fn write(&mut self, addr: u64, size: usize, val: u64, _ty: AccessType) -> Result<(), MemFault> {
        let off = (addr & 0xFF_FFFF) as usize;
        if off + size > self.data.len() {
            return Err(MemFault::AccessFault { addr });
        }
        self.data[off..off + size].copy_from_slice(&val.to_le_bytes()[..size]);
        Ok(())
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────────

const BASE: u64 = 0x40_0000;
const DATA: u64 = 0x10_0000;

fn setup() -> (Aarch64ArchState, TestMem) {
    let mut a = Aarch64ArchState::new();
    let m = TestMem::new();
    a.pc = BASE;
    a.sp = 0x7F_8000;
    (a, m)
}

fn step(a: &mut Aarch64ArchState, mem: &mut TestMem, raw: u32) {
    let insn = helm_arch::aarch64::decode::decode(raw, a.pc).expect("decode");
    let pc_written = helm_arch::aarch64::execute::execute(&insn, a, mem, None).expect("execute");
    if !pc_written {
        a.pc += 4;
    }
}

fn write_u64(mem: &mut TestMem, addr: u64, val: u64) {
    mem.write(addr, 8, val, AccessType::Store).unwrap();
}

fn write_u32(mem: &mut TestMem, addr: u64, val: u32) {
    mem.write(addr, 4, val as u64, AccessType::Store).unwrap();
}

fn write_u16(mem: &mut TestMem, addr: u64, val: u16) {
    mem.write(addr, 2, val as u64, AccessType::Store).unwrap();
}

fn write_u8(mem: &mut TestMem, addr: u64, val: u8) {
    mem.write(addr, 1, val as u64, AccessType::Store).unwrap();
}

fn read_u64(mem: &mut TestMem, addr: u64) -> u64 {
    mem.read(addr, 8, AccessType::Load).unwrap()
}

fn read_u32(mem: &mut TestMem, addr: u64) -> u32 {
    mem.read(addr, 4, AccessType::Load).unwrap() as u32
}

fn read_u16(mem: &mut TestMem, addr: u64) -> u16 {
    mem.read(addr, 2, AccessType::Load).unwrap() as u16
}

#[allow(dead_code)]
fn read_u8(mem: &mut TestMem, addr: u64) -> u8 {
    mem.read(addr, 1, AccessType::Load).unwrap() as u8
}

// ── Encoding helpers ───────────────────────────────────────────────────────────

fn encode_str_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b11111001_00 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldr_x_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b11111001_01 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_str_w_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b10111001_00 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldr_w_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b10111001_01 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_strb_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b00111001_00 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldrb_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b00111001_01 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_strh_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b01111001_00 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldrh_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b01111001_01 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldrsw_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b10111001_10 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldrsb_w_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b00111001_11 << 22) | (imm12 << 10) | (rn << 5) | rt
}
fn encode_ldrsh_w_uimm(imm12: u32, rn: u32, rt: u32) -> u32 {
    (0b01111001_11 << 22) | (imm12 << 10) | (rn << 5) | rt
}

// STP/LDP signed offset
fn encode_stp_x(imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
    let i = (imm7 as u32) & 0x7F;
    (0b10_101_0_0_10_0 << 22) | (i << 15) | (rt2 << 10) | (rn << 5) | rt
}
fn encode_ldp_x(imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
    let i = (imm7 as u32) & 0x7F;
    (0b10_101_0_0_10_1 << 22) | (i << 15) | (rt2 << 10) | (rn << 5) | rt
}
fn encode_stp_x_pre(imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
    let i = (imm7 as u32) & 0x7F;
    (0b10_101_0_0_11_0 << 22) | (i << 15) | (rt2 << 10) | (rn << 5) | rt
}
fn encode_ldp_x_post(imm7: i32, rt2: u32, rn: u32, rt: u32) -> u32 {
    let i = (imm7 as u32) & 0x7F;
    (0b10_101_0_0_01_1 << 22) | (i << 15) | (rt2 << 10) | (rn << 5) | rt
}

// ===================================================================
//  STR / LDR -- unsigned offset, all sizes
// ===================================================================

#[test]
fn str_ldr_x64_roundtrip() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xDEAD_BEEF_CAFE_1234;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_str_x_uimm(0, 2, 0));
    step(&mut a, &mut m, encode_ldr_x_uimm(0, 2, 1));
    assert_eq!(a.x[1], 0xDEAD_BEEF_CAFE_1234);
}

#[test]
fn str_ldr_x64_offset() {
    let (mut a, mut m) = setup();
    a.x[0] = 0x42;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_str_x_uimm(1, 2, 0));
    step(&mut a, &mut m, encode_ldr_x_uimm(1, 2, 1));
    assert_eq!(a.x[1], 0x42, "offset 1 = 8 bytes");
    assert_eq!(read_u64(&mut m, DATA + 8), 0x42);
}

#[test]
fn str_ldr_w32_roundtrip() {
    let (mut a, mut m) = setup();
    a.x[0] = 0x1_FFFF_FFFF;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_str_w_uimm(0, 2, 0));
    step(&mut a, &mut m, encode_ldr_w_uimm(0, 2, 1));
    assert_eq!(a.x[1], 0xFFFF_FFFF, "LDR W zero-extends to 64");
}

#[test]
fn strb_ldrb_roundtrip() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xFF;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_strb_uimm(0, 2, 0));
    step(&mut a, &mut m, encode_ldrb_uimm(0, 2, 1));
    assert_eq!(a.x[1], 0xFF);
}

#[test]
fn strb_ldrb_zero_extends() {
    let (mut a, mut m) = setup();
    a.x[0] = 0x1FF;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_strb_uimm(0, 2, 0));
    step(&mut a, &mut m, encode_ldrb_uimm(0, 2, 1));
    assert_eq!(a.x[1], 0xFF, "STRB truncates, LDRB zero-extends");
}

#[test]
fn strh_ldrh_roundtrip() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xABCD;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_strh_uimm(0, 2, 0));
    step(&mut a, &mut m, encode_ldrh_uimm(0, 2, 1));
    assert_eq!(a.x[1], 0xABCD);
}

#[test]
fn strh_truncates() {
    let (mut a, mut m) = setup();
    a.x[0] = 0x1_ABCD;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_strh_uimm(0, 2, 0));
    assert_eq!(read_u16(&mut m, DATA), 0xABCD);
}

// ===================================================================
//  Sign-extending loads -- LDRSW, LDRSB, LDRSH
// ===================================================================

#[test]
fn ldrsw_positive() {
    let (mut a, mut m) = setup();
    write_u32(&mut m, DATA, 0x7FFF_FFFF);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsw_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0x7FFF_FFFF, "positive sign-extends to same");
}

#[test]
fn ldrsw_negative() {
    let (mut a, mut m) = setup();
    write_u32(&mut m, DATA, 0x8000_0000);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsw_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0xFFFF_FFFF_8000_0000, "LDRSW sign-extends");
}

#[test]
fn ldrsb_positive() {
    let (mut a, mut m) = setup();
    write_u8(&mut m, DATA, 0x7F);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsb_w_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0x7F);
}

#[test]
fn ldrsb_negative() {
    let (mut a, mut m) = setup();
    write_u8(&mut m, DATA, 0x80);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsb_w_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0xFFFF_FF80, "LDRSB to W sign-extends within 32-bit");
}

#[test]
fn ldrsh_positive() {
    let (mut a, mut m) = setup();
    write_u16(&mut m, DATA, 0x7FFF);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsh_w_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0x7FFF);
}

#[test]
fn ldrsh_negative() {
    let (mut a, mut m) = setup();
    write_u16(&mut m, DATA, 0x8000);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldrsh_w_uimm(0, 2, 0));
    assert_eq!(a.x[0], 0xFFFF_8000, "LDRSH to W sign-extends within 32-bit");
}

// ===================================================================
//  STP / LDP -- signed offset, pre-index, post-index
// ===================================================================

#[test]
fn stp_ldp_x_roundtrip() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xAAAA;
    a.x[1] = 0xBBBB;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_stp_x(0, 1, 2, 0));
    step(&mut a, &mut m, encode_ldp_x(0, 3, 2, 4));
    assert_eq!(a.x[4], 0xAAAA);
    assert_eq!(a.x[3], 0xBBBB);
}

#[test]
fn stp_x_positive_offset() {
    let (mut a, mut m) = setup();
    a.x[0] = 0x1111;
    a.x[1] = 0x2222;
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_stp_x(2, 1, 2, 0));
    assert_eq!(read_u64(&mut m, DATA + 16), 0x1111);
    assert_eq!(read_u64(&mut m, DATA + 24), 0x2222);
}

#[test]
fn stp_x_pre_index() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xAA;
    a.x[1] = 0xBB;
    a.x[2] = DATA + 32;
    step(&mut a, &mut m, encode_stp_x_pre(-2, 1, 2, 0)); // #-16
    assert_eq!(a.x[2], DATA + 16, "pre-index decrements base");
    assert_eq!(read_u64(&mut m, DATA + 16), 0xAA);
    assert_eq!(read_u64(&mut m, DATA + 24), 0xBB);
}

#[test]
fn ldp_x_post_index() {
    let (mut a, mut m) = setup();
    write_u64(&mut m, DATA, 0x1111);
    write_u64(&mut m, DATA + 8, 0x2222);
    a.x[2] = DATA;
    step(&mut a, &mut m, encode_ldp_x_post(2, 3, 2, 4)); // #16
    assert_eq!(a.x[4], 0x1111);
    assert_eq!(a.x[3], 0x2222);
    assert_eq!(a.x[2], DATA + 16, "post-index increments after load");
}

// ===================================================================
//  Exclusive loads/stores
// ===================================================================

#[test]
fn ldxr_stxr_success() {
    // LDXR X0, [X1] ; STXR W2, X3, [X1]
    let (mut a, mut m) = setup();
    write_u64(&mut m, DATA, 42);
    a.x[1] = DATA;
    a.x[3] = 99;
    step(&mut a, &mut m, 0xC85F_7C20); // LDXR
    assert_eq!(a.x[0], 42);
    step(&mut a, &mut m, 0xC803_7C23); // STXR
    assert_eq!(a.x[2], 0, "STXR success");
    assert_eq!(read_u64(&mut m, DATA), 99);
}

#[test]
fn online_css_like_sequence_preserves_base_pointer() {
    const OBJ: u64 = DATA + 0x1000;
    const HDR: u64 = DATA + 0x2000;
    const LIST: u64 = DATA + 0x3000;
    const CB: u64 = BASE + 0x100;

    let (mut a, mut m) = setup();
    a.pc = BASE;
    a.sp = DATA + 0x8000;
    a.x[0] = OBJ;
    a.x[29] = 0xAAAA_BBBB_CCCC_DDDD;
    a.x[30] = 0x1111_2222_3333_4444;

    write_u64(&mut m, OBJ + 8, HDR);
    write_u64(&mut m, OBJ + 0, LIST);
    write_u32(&mut m, OBJ + 84, 0x10);
    write_u32(&mut m, OBJ + 0x60, 7);
    write_u64(&mut m, OBJ + 192, 0);
    write_u64(&mut m, HDR + 8, CB);
    write_u32(&mut m, HDR + 164, 0);

    // Prologue + callback dispatch.
    step(&mut a, &mut m, 0xA9BE_7BFD); // stp x29, x30, [sp, #-32]!
    step(&mut a, &mut m, 0xAA00_03E1); // mov x1, x0
    step(&mut a, &mut m, 0x9100_03FD); // mov x29, sp
    step(&mut a, &mut m, 0xF940_0403); // ldr x3, [x0, #8]
    step(&mut a, &mut m, 0xF940_0462); // ldr x2, [x3, #8]
    step(&mut a, &mut m, 0xB400_00A2); // cbz x2, ...
    step(&mut a, &mut m, 0xA901_03E3); // stp x3, x0, [sp, #16]
    step(&mut a, &mut m, 0xD63F_0040); // blr x2
    assert_eq!(a.pc, CB);

    // Callback returns w0=0 so the fast path continues.
    step(&mut a, &mut m, 0x5280_0000); // mov w0, #0
    step(&mut a, &mut m, 0xD65F_03C0); // ret
    assert_eq!(a.pc, BASE + 32);

    // The kernel path restores x1 from the stack slot saved before BLR.
    step(&mut a, &mut m, 0xA941_07E3); // ldp x3, x1, [sp, #16]
    assert_eq!(a.x[1], OBJ, "LDP must restore the original object pointer");

    // The subsequent refcount path must keep using that same pointer.
    step(&mut a, &mut m, 0x3500_0380); // cbnz w0, ...
    step(&mut a, &mut m, 0xB940_5420); // ldr w0, [x1, #84]
    assert_eq!(a.x[1], OBJ, "LDR W must preserve x1");
    step(&mut a, &mut m, 0xF940_0022); // ldr x2, [x1]
    assert_eq!(a.x[1], OBJ, "LDR X must preserve x1");
    step(&mut a, &mut m, 0x321F_0000); // orr w0, w0, #0x2
    assert_eq!(a.x[1], OBJ, "ORR W must preserve x1");
    step(&mut a, &mut m, 0xB900_5420); // str w0, [x1, #84]
    assert_eq!(a.x[1], OBJ, "STR W must preserve x1");
    step(&mut a, &mut m, 0xB980_A460); // ldrsw x0, [x3, #164]
    assert_eq!(a.x[1], OBJ, "LDRSW must preserve x1");
    step(&mut a, &mut m, 0x9101_1400); // add x0, x0, #0x45
    assert_eq!(a.x[1], OBJ, "ADD immediate must preserve x1");
    step(&mut a, &mut m, 0x8B00_0C40); // add x0, x2, x0, lsl #3
    assert_eq!(a.x[1], OBJ, "ADD shifted register must preserve x1");
    let stlr = helm_arch::aarch64::decode::decode(0xC89F_FC01, a.pc).expect("decode stlr");
    assert_eq!(stlr.opcode, Opcode::Stlr);
    assert_eq!(stlr.rd, 1);
    assert_eq!(stlr.rn, 0);
    step(&mut a, &mut m, 0xC89F_FC01); // stlr x1, [x0]
    assert_eq!(a.x[1], OBJ, "STLR must preserve x1");
    step(&mut a, &mut m, 0x1400_0016); // b ...
    assert_eq!(a.x[1], OBJ, "B must preserve x1");
    step(&mut a, &mut m, 0x9101_8023); // add x3, x1, #0x60
    assert_eq!(a.x[1], OBJ, "ADD x3, x1, #0x60 must preserve x1");
    step(&mut a, &mut m, 0xF980_0071); // prfm
    assert_eq!(a.x[1], OBJ, "PRFM must preserve x1");
    step(&mut a, &mut m, 0x885F_7C60); // ldxr w0, [x3]

    assert_eq!(a.x[1], OBJ, "refcount sequence must not clobber x1");
    assert_eq!(
        a.x[3],
        OBJ + 0x60,
        "LDXR must use the object refcount field"
    );
    assert_eq!(a.x[0], 7, "LDXR should read the refcount value");
    assert_eq!(
        read_u32(&mut m, OBJ + 84),
        0x12,
        "flag update must target the object"
    );
    assert_eq!(
        read_u64(&mut m, LIST + (0x45 * 8)),
        OBJ,
        "STLR must publish the object pointer"
    );
}

// ===================================================================
//  Atomics -- SWP
// ===================================================================

#[test]
fn swp_x() {
    let (mut a, mut m) = setup();
    write_u64(&mut m, DATA, 100);
    a.x[0] = 200;
    a.x[2] = DATA;
    step(&mut a, &mut m, 0xF820_8041); // SWP X0, X1, [X2]
    assert_eq!(a.x[1], 100, "old value returned");
    assert_eq!(read_u64(&mut m, DATA), 200, "new value stored");
}

// #288: LDAPR decoded as SWP, so it wrote Xt (garbage) into memory.
#[test]
fn ldapr_loads_without_modifying_memory() {
    let (mut a, mut m) = setup();
    write_u64(&mut m, DATA, 100);
    a.x[1] = 0xDEAD;
    a.x[2] = DATA;
    step(&mut a, &mut m, 0xF8BF_C041); // LDAPR X1, [X2]
    assert_eq!(a.x[1], 100, "LDAPR loads the value");
    assert_eq!(read_u64(&mut m, DATA), 100, "LDAPR must not write memory");
}

// ===================================================================
//  Store/load to SP (Rn=31)
// ===================================================================

#[test]
fn str_ldr_via_sp() {
    let (mut a, mut m) = setup();
    a.x[0] = 0xCAFE_BABE;
    step(&mut a, &mut m, encode_str_x_uimm(0, 31, 0));
    step(&mut a, &mut m, encode_ldr_x_uimm(0, 31, 1));
    assert_eq!(a.x[1], 0xCAFE_BABE, "load/store via SP");
}

#[test]
fn stp_q_offset_stores_at_base_plus_offset() {
    let (mut a, mut m) = setup();
    let base = a.sp;
    a.v[0] = 0x1111_2222_3333_4444u128 | (0x5555_6666_7777_8888u128 << 64);
    a.v[1] = 0x9999_AAAA_BBBB_CCCCu128 | (0xDDDD_EEEE_FFFF_0001u128 << 64);

    step(&mut a, &mut m, 0xAD01_07E0); // STP Q0, Q1, [SP, #0x20]

    assert_eq!(read_u64(&mut m, base + 0x20), 0x1111_2222_3333_4444);
    assert_eq!(read_u64(&mut m, base + 0x28), 0x5555_6666_7777_8888);
    assert_eq!(read_u64(&mut m, base + 0x30), 0x9999_AAAA_BBBB_CCCC);
    assert_eq!(read_u64(&mut m, base + 0x38), 0xDDDD_EEEE_FFFF_0001);
}

#[test]
fn ldp_q_offset_loads_from_base_plus_offset() {
    let (mut a, mut m) = setup();
    let base = a.sp;
    write_u64(&mut m, base + 0x20, 0x1111_2222_3333_4444);
    write_u64(&mut m, base + 0x28, 0x5555_6666_7777_8888);
    write_u64(&mut m, base + 0x30, 0x9999_AAAA_BBBB_CCCC);
    write_u64(&mut m, base + 0x38, 0xDDDD_EEEE_FFFF_0001);

    step(&mut a, &mut m, 0xAD41_0FE2); // LDP Q2, Q3, [SP, #0x20]

    assert_eq!(
        a.v[2],
        0x1111_2222_3333_4444u128 | (0x5555_6666_7777_8888u128 << 64)
    );
    assert_eq!(
        a.v[3],
        0x9999_AAAA_BBBB_CCCCu128 | (0xDDDD_EEEE_FFFF_0001u128 << 64)
    );
}

// ── RCPC2 LDAPUR / STLUR / LDAPURS* (issue #358) ───────────────────────────────
//
// The LDAPR/STLR unscaled-immediate class shares one encoding space
// (bits[29:24] = 011001) and is split by `opc`, bits[23:22]. The decoder
// ignored `opc` and labelled every match LDAPUR*, so STLUR executed as a load
// into Rt (clobbering the register it should have stored) and the
// sign-extending LDAPURS* forms zero-extended. A "011000" STLUR arm existed
// but was unreachable because the literal-load test above it claimed the
// bit pattern first. Issue #358.

/// LDAPR/STLR unscaled-immediate class: size, opc, imm9, Rn, Rt.
fn encode_rcpc2_unscaled(size: u32, opc: u32, imm9: i32, rn: u32, rt: u32) -> u32 {
    (size << 30) | (0b011001 << 24) | (opc << 22) | (((imm9 as u32) & 0x1FF) << 12) | (rn << 5) | rt
}

#[test]
fn stlur_stores_and_ldapur_loads() {
    // STLUR X1,[X2,#0] must write memory and leave X1 alone.
    let (mut a, mut m) = setup();
    a.write_x(1, 0x1122_3344_5566_7788);
    a.write_x(2, DATA);
    write_u64(&mut m, DATA, 0xDEAD_BEEF_DEAD_BEEF);
    step(&mut a, &mut m, encode_rcpc2_unscaled(3, 0b00, 0, 2, 1));
    assert_eq!(read_u64(&mut m, DATA), 0x1122_3344_5566_7788);
    assert_eq!(a.read_x(1), 0x1122_3344_5566_7788);

    // Neighbour: LDAPUR X1,[X2] still loads.
    a.write_x(1, 0);
    write_u64(&mut m, DATA, 0xCAFE_F00D_0123_4567);
    step(&mut a, &mut m, encode_rcpc2_unscaled(3, 0b01, 0, 2, 1));
    assert_eq!(a.read_x(1), 0xCAFE_F00D_0123_4567);

    // W form: STLUR W1 stores 32 bits only; LDAPUR W1 zero-extends.
    a.write_x(1, 0xFFFF_FFFF_1234_5678);
    write_u64(&mut m, DATA, u64::MAX);
    step(&mut a, &mut m, encode_rcpc2_unscaled(2, 0b00, 0, 2, 1));
    assert_eq!(read_u64(&mut m, DATA), 0xFFFF_FFFF_1234_5678);
    assert_eq!(a.read_x(1), 0xFFFF_FFFF_1234_5678);
    write_u64(&mut m, DATA, 0xFFFF_FFFF_8000_0001);
    step(&mut a, &mut m, encode_rcpc2_unscaled(2, 0b01, 0, 2, 1));
    assert_eq!(a.read_x(1), 0x8000_0001);

    // STLURB / STLURH with a negative imm9 (base DATA+16, offset -16).
    a.write_x(1, 0xAABB_CCDD_EEFF_1122);
    a.write_x(2, DATA + 16);
    write_u64(&mut m, DATA, 0);
    step(&mut a, &mut m, encode_rcpc2_unscaled(0, 0b00, -16, 2, 1));
    assert_eq!(read_u64(&mut m, DATA), 0x22);
    assert_eq!(a.read_x(1), 0xAABB_CCDD_EEFF_1122);
    step(&mut a, &mut m, encode_rcpc2_unscaled(1, 0b00, -16, 2, 1));
    assert_eq!(read_u64(&mut m, DATA), 0x1122);
    assert_eq!(a.read_x(1), 0xAABB_CCDD_EEFF_1122);

    // STLUR WZR stores zero (Rt=31 is the zero register).
    write_u64(&mut m, DATA, u64::MAX);
    step(&mut a, &mut m, encode_rcpc2_unscaled(3, 0b00, -16, 2, 31));
    assert_eq!(read_u64(&mut m, DATA), 0);
}

#[test]
fn ldapurs_sign_extends() {
    let (mut a, mut m) = setup();
    a.write_x(2, DATA);
    write_u64(&mut m, DATA, 0xFFFF_FFFF_8000_8080);

    // Neighbour: LDAPURB of 0x80 still zero-extends.
    step(&mut a, &mut m, encode_rcpc2_unscaled(0, 0b01, 0, 2, 1));
    assert_eq!(a.read_x(1), 0x80);
    // Neighbour: LDAPURH of 0x8080 still zero-extends.
    step(&mut a, &mut m, encode_rcpc2_unscaled(1, 0b01, 0, 2, 1));
    assert_eq!(a.read_x(1), 0x8080);

    // LDAPURSB Xt / Wt.
    step(&mut a, &mut m, encode_rcpc2_unscaled(0, 0b10, 0, 2, 1));
    assert_eq!(a.read_x(1), 0xFFFF_FFFF_FFFF_FF80);
    step(&mut a, &mut m, encode_rcpc2_unscaled(0, 0b11, 0, 2, 1));
    assert_eq!(a.read_x(1), 0x0000_0000_FFFF_FF80);

    // LDAPURSH Xt / Wt.
    step(&mut a, &mut m, encode_rcpc2_unscaled(1, 0b10, 0, 2, 1));
    assert_eq!(a.read_x(1), 0xFFFF_FFFF_FFFF_8080);
    step(&mut a, &mut m, encode_rcpc2_unscaled(1, 0b11, 0, 2, 1));
    assert_eq!(a.read_x(1), 0x0000_0000_FFFF_8080);

    // LDAPURSW Xt.
    step(&mut a, &mut m, encode_rcpc2_unscaled(2, 0b10, 0, 2, 1));
    assert_eq!(a.read_x(1), 0xFFFF_FFFF_8000_8080);

    // Positive values are unchanged, and a positive imm9 offset is honoured.
    write_u64(&mut m, DATA + 8, 0x7F);
    step(&mut a, &mut m, encode_rcpc2_unscaled(0, 0b10, 8, 2, 1));
    assert_eq!(a.read_x(1), 0x7F);
}

// #316: LDLAR/STLLR decoded as CAS, so LDLAR wrote Xt into memory and never
// loaded, and STLLR did a compare-and-swap instead of a plain store.
#[test]
fn ldlar_loads_without_writing_memory_and_stllr_stores() {
    let (mut a, mut m) = setup();
    write_u64(&mut m, DATA, 100);
    a.x[1] = 0xDEAD;
    a.x[2] = DATA;
    step(&mut a, &mut m, 0xC8DF_7C41); // LDLAR X1, [X2]
    assert_eq!(a.x[1], 100, "LDLAR loads the value");
    assert_eq!(read_u64(&mut m, DATA), 100, "LDLAR leaves memory unchanged");

    a.x[1] = 0x1234;
    step(&mut a, &mut m, 0xC89F_7C41); // STLLR X1, [X2]
    assert_eq!(read_u64(&mut m, DATA), 0x1234, "STLLR stores Xt");
    assert_eq!(a.x[1], 0x1234, "STLLR leaves Xt unchanged");
}

// ── CASP (#367) ───────────────────────────────────────────────────────────────
// CASP decoded as STXP/LDXP and its executor arm returned illegal_instruction,
// so no compare-and-swap-pair ever executed. The pair must compare as a unit,
// always return the old pair in the Rs pair, and leave the Rt pair alone.

const CASP_X: u32 = 0x4820_7C82; // CASP X0, X1, X2, X3, [X4]
const CASP_W: u32 = 0x0820_7C82; // CASP W0, W1, W2, W3, [X4]

fn casp_setup(old: [u64; 2], expect: [u64; 2], new: [u64; 2]) -> (Aarch64ArchState, TestMem) {
    let (mut a, mut mem) = setup();
    a.write_x(4, DATA);
    write_u64(&mut mem, DATA, old[0]);
    write_u64(&mut mem, DATA + 8, old[1]);
    a.write_x(0, expect[0]);
    a.write_x(1, expect[1]);
    a.write_x(2, new[0]);
    a.write_x(3, new[1]);
    (a, mem)
}

#[test]
fn casp_swaps_when_the_pair_matches_and_returns_the_old_pair() {
    let (mut a, mut mem) = casp_setup([0x11, 0x22], [0x11, 0x22], [0xAA, 0xBB]);
    step(&mut a, &mut mem, CASP_X);
    assert_eq!(read_u64(&mut mem, DATA), 0xAA);
    assert_eq!(read_u64(&mut mem, DATA + 8), 0xBB);
    assert_eq!((a.read_x(0), a.read_x(1)), (0x11, 0x22));
    assert_eq!((a.read_x(2), a.read_x(3)), (0xAA, 0xBB));

    // W form: one 64-bit access, low word pairs with W[s], high with W[s+1].
    let old = 0x2222_2222_1111_1111u64;
    let (mut a, mut mem) = casp_setup([old, 0], [0x1111_1111, 0x2222_2222], [0xAAAA, 0xBBBB]);
    // Upper halves of the registers are junk and must be ignored.
    a.write_x(0, 0xFFFF_FFFF_1111_1111);
    step(&mut a, &mut mem, CASP_W);
    assert_eq!(read_u64(&mut mem, DATA), 0x0000_BBBB_0000_AAAA);
    assert_eq!((a.read_x(0), a.read_x(1)), (0x1111_1111, 0x2222_2222));
    assert_eq!((a.read_x(2), a.read_x(3)), (0xAAAA, 0xBBBB));
}

#[test]
fn casp_leaves_memory_unchanged_when_either_half_differs() {
    // Mismatch in the high half only: a half-compare would wrongly swap.
    let (mut a, mut mem) = casp_setup([0x11, 0x22], [0x11, 0x99], [0xAA, 0xBB]);
    step(&mut a, &mut mem, CASP_X);
    assert_eq!(read_u64(&mut mem, DATA), 0x11);
    assert_eq!(read_u64(&mut mem, DATA + 8), 0x22);
    assert_eq!((a.read_x(0), a.read_x(1)), (0x11, 0x22), "Rs pair gets old");
    assert_eq!(
        (a.read_x(2), a.read_x(3)),
        (0xAA, 0xBB),
        "Rt pair untouched"
    );

    // Mismatch in the low half only.
    let (mut a, mut mem) = casp_setup([0x11, 0x22], [0x98, 0x22], [0xAA, 0xBB]);
    step(&mut a, &mut mem, CASP_X);
    assert_eq!(read_u64(&mut mem, DATA), 0x11);
    assert_eq!((a.read_x(0), a.read_x(1)), (0x11, 0x22));

    // W form, mismatch in only the high word.
    let old = 0x2222_2222_1111_1111u64;
    let (mut a, mut mem) = casp_setup([old, 0], [0x1111_1111, 0x3333_3333], [0xAAAA, 0xBBBB]);
    step(&mut a, &mut mem, CASP_W);
    assert_eq!(read_u64(&mut mem, DATA), old);
    assert_eq!((a.read_x(0), a.read_x(1)), (0x1111_1111, 0x2222_2222));
    assert_eq!((a.read_x(2), a.read_x(3)), (0xAAAA, 0xBBBB));
}

// ── CAS (#378) ────────────────────────────────────────────────────────────────
// The decoder puts Rt in `rd` and Rs in `rm`, but the Cas executor arm read the
// expected value from `rd`, stored `rm`, and wrote the old value to `rd`: Rs and
// Rt were swapped. No executor test ever covered Cas, so nothing noticed.
// CAS compares memory with Rs, stores Rt on a match, and always returns the old
// value (zero-extended for B/H/W) in Rs, leaving Rt unchanged.

const CAS_X: u32 = 0xC8A3_7C41; // CAS  X3, X1, [X2]
const CAS_W: u32 = 0x88A3_7C41; // CAS  W3, W1, [X2]
const CAS_H: u32 = 0x48A3_7C41; // CASH W3, W1, [X2]
const CAS_B: u32 = 0x08A3_7C41; // CASB W3, W1, [X2]

fn cas_run(insn: u32, mem_val: u64, rs: u64, rt: u64) -> (Aarch64ArchState, TestMem) {
    let (mut a, mut mem) = setup();
    a.write_x(2, DATA);
    write_u64(&mut mem, DATA, mem_val);
    a.write_x(3, rs);
    a.write_x(1, rt);
    step(&mut a, &mut mem, insn);
    (a, mem)
}

#[test]
fn cas_encodings_decode_as_cas_with_rs_in_rm_and_rt_in_rd() {
    for w in [CAS_X, CAS_W, CAS_H, CAS_B] {
        let i = helm_arch::aarch64::decode::decode(w, 0).expect("decodes");
        assert_eq!(i.opcode, Opcode::Cas, "{w:#x}");
        assert_eq!((i.rm, i.rd, i.rn), (3, 1, 2), "{w:#x}: Rs=3 Rt=1 Rn=2");
    }
}

#[test]
fn cas_compares_rs_stores_rt_and_returns_old_in_rs() {
    // X form, match.
    let (a, mut mem) = cas_run(CAS_X, 5, 5, 9);
    assert_eq!(read_u64(&mut mem, DATA), 9, "match stores Rt");
    assert_eq!((a.read_x(3), a.read_x(1)), (5, 9), "Rs=old, Rt unchanged");

    // X form, mismatch.
    let (a, mut mem) = cas_run(CAS_X, 7, 5, 9);
    assert_eq!(read_u64(&mut mem, DATA), 7, "mismatch leaves memory");
    assert_eq!((a.read_x(3), a.read_x(1)), (7, 9), "Rs=old, Rt unchanged");

    // W form: upper bits of Rs are ignored for the compare; old is zero-extended.
    let (a, mut mem) = cas_run(CAS_W, 0xAAAA_AAAA_1234_5678, 0xFFFF_FFFF_1234_5678, 9);
    assert_eq!(read_u64(&mut mem, DATA), 0xAAAA_AAAA_0000_0009);
    assert_eq!((a.read_x(3), a.read_x(1)), (0x1234_5678, 9));
    let (a, mut mem) = cas_run(CAS_W, 0xAAAA_AAAA_1234_5678, 0x1234_5679, 9);
    assert_eq!(read_u64(&mut mem, DATA), 0xAAAA_AAAA_1234_5678);
    assert_eq!((a.read_x(3), a.read_x(1)), (0x1234_5678, 9));

    // H form.
    let (a, mut mem) = cas_run(CAS_H, 0xBBBB_ABCD, 0xFFFF_ABCD, 0x1_0007);
    assert_eq!(read_u64(&mut mem, DATA), 0xBBBB_0007);
    assert_eq!((a.read_x(3), a.read_x(1)), (0xABCD, 0x1_0007));
    let (a, mut mem) = cas_run(CAS_H, 0xBBBB_ABCD, 0xABCE, 7);
    assert_eq!(read_u64(&mut mem, DATA), 0xBBBB_ABCD);
    assert_eq!((a.read_x(3), a.read_x(1)), (0xABCD, 7));

    // B form.
    let (a, mut mem) = cas_run(CAS_B, 0xCCCC_CC42, 0xFFFF_FF42, 0x107);
    assert_eq!(read_u64(&mut mem, DATA), 0xCCCC_CC07);
    assert_eq!((a.read_x(3), a.read_x(1)), (0x42, 0x107));
    let (a, mut mem) = cas_run(CAS_B, 0xCCCC_CC42, 0x43, 7);
    assert_eq!(read_u64(&mut mem, DATA), 0xCCCC_CC42);
    assert_eq!((a.read_x(3), a.read_x(1)), (0x42, 7));
}
