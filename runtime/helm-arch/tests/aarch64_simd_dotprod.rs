//! FEAT_DotProd: SDOT / UDOT, vector and by-element forms (issue #322).
//!
//! Expected values are either literals worked out in the comment beside them or
//! come from `reference` below, which follows the Arm ARM pseudocode and shares
//! no code with the interpreter. Encodings were checked with
//! `llvm-mc -triple=aarch64 -mattr=+dotprod`.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
use helm_arch::DecodeError;
use helm_core::{AccessType, MemFault, MemInterface};

struct Mem;

impl MemInterface for Mem {
    fn read(&mut self, _a: u64, _s: usize, _t: AccessType) -> Result<u64, MemFault> {
        Ok(0)
    }
    fn write(&mut self, _a: u64, _s: usize, _v: u64, _t: AccessType) -> Result<(), MemFault> {
        Ok(())
    }
}

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

/// Vector form: `0 Q U 01110 10 0 Rm 100101 Rn Rd`.
fn vector(q: u32, u: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    0x0E80_9400 | (q << 30) | (u << 29) | (rm << 16) | (rn << 5) | rd
}

/// By element: `0 Q U 01111 10 L M Rm 1110 H 0 Rn Rd`, index = H:L, Vm = M:Rm.
fn by_elem(q: u32, u: u32, index: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    0x0F80_E000
        | (q << 30)
        | (u << 29)
        | ((index & 1) << 21)
        | ((index >> 1) << 11)
        | (rm << 16)
        | (rn << 5)
        | rd
}

/// The Arm ARM operation. `index` of `None` is the vector form, where 32-bit
/// lane i of Vm supplies the four bytes; otherwise lane `index` supplies them
/// for every destination lane.
fn reference(d: u128, n: u128, m: u128, q: u32, signed: bool, index: Option<u32>) -> u128 {
    let byte = |v: u128, i: u32| -> i64 {
        let b = (v >> (8 * i)) as u8;
        if signed {
            i64::from(b as i8)
        } else {
            i64::from(b)
        }
    };
    let mut out = 0u128;
    for i in 0..if q == 1 { 4 } else { 2 } {
        let mut acc = i64::from((d >> (32 * i)) as u32);
        for j in 0..4 {
            acc += byte(n, 4 * i + j) * byte(m, 4 * index.unwrap_or(i) + j);
        }
        out |= u128::from(acc as u32) << (32 * i);
    }
    out
}

const D: u128 = 0x0000_0004_8000_0000_7FFF_FFFF_0000_0001;
const N: u128 = 0x807F_FF01_1234_5678_9ABC_DEF0_F00F_8001;
const M: u128 = 0x7F80_01FF_C040_2010_FEDC_BA98_0302_0180;

fn state(rd: u32, d: u128, rn: u32, n: u128, rm: u32, m: u128) -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a.v[rm as usize] = m;
    a.v[rn as usize] = n;
    a.v[rd as usize] = d;
    a
}

fn lanes(v: u32) -> u128 {
    u128::from(v) * 0x0000_0001_0000_0001_0000_0001_0000_0001
}

fn bytes(v: u8) -> u128 {
    u128::from_le_bytes([v; 16])
}

#[test]
fn the_test_encoders_agree_with_llvm_mc() {
    assert_eq!(vector(1, 0, 2, 1, 0), 0x4E82_9420); // sdot v0.4s, v1.16b, v2.16b
    assert_eq!(by_elem(1, 0, 0, 2, 1, 0), 0x4F82_E020); // ... v2.4b[0]
    assert_eq!(by_elem(1, 0, 1, 2, 1, 0), 0x4FA2_E020);
    assert_eq!(by_elem(1, 0, 2, 2, 1, 0), 0x4F82_E820);
    assert_eq!(by_elem(1, 0, 3, 2, 1, 0), 0x4FA2_E820);
    assert_eq!(by_elem(0, 1, 3, 17, 4, 3), 0x2FB1_E883); // udot v3.2s, v4.8b, v17.4b[3]
}

// ── Vector form ─────────────────────────────────────────────────────────────

// Issue #322: the vector form executed but no test ran it; only its decode was
// checked, so a wrong sign extension or Q=0 result would have gone unnoticed.
#[test]
fn vector_sdot_and_udot_produce_exact_lanes_for_both_q() {
    for u in 0..2 {
        for q in 0..2 {
            let mut a = state(0, D, 1, N, 2, M);
            run(&mut a, vector(q, u, 2, 1, 0));
            assert_eq!(a.v[0], reference(D, N, M, q, u == 0, None), "q={q} u={u}");
            if q == 0 {
                assert_eq!(a.v[0] >> 64, 0, "Q=0 must clear bits [127:64]");
            }
        }
    }
}

// Issue #322: INT8 extremes and 2^32 wrap-around of the vector form, never run.
#[test]
fn vector_dot_product_handles_int8_extremes_and_wraps_the_accumulator() {
    // (u, n byte, m byte, accumulator, expected lane)
    let cases = [
        (0, 0x80, 0x80, 0, 65_536),            // 4 * (-128 * -128)
        (1, 0xFF, 0xFF, 0, 260_100),           // 4 * (255 * 255)
        (0, 0x80, 0x7F, 0, 0xFFFF_0200),       // 4 * (-128 * 127) = -65024
        (0, 0x80, 0x80, 0xFFFF_FFF0, 0xFFF0),  // -16 + 65536
        (1, 0xFF, 0xFF, 0xFFFF_FFFF, 260_099), // -1 + 260100
    ];
    for (u, n, m, acc, want) in cases {
        let mut a = state(0, lanes(acc), 1, bytes(n), 2, bytes(m));
        run(&mut a, vector(1, u, 2, 1, 0));
        assert_eq!(a.v[0], lanes(want), "u={u} n={n:#x} m={m:#x}");
    }
}

// ── By element ──────────────────────────────────────────────────────────────

// Issue #322: the by-element SDOT/UDOT encodings fell through the decoder's
// "vector by element" tail into SimdOther and raised IllegalInstruction.
#[test]
fn by_element_sdot_and_udot_use_the_indexed_group_instead_of_being_refused() {
    for u in 0..2 {
        for q in 0..2 {
            for index in 0..4 {
                let mut a = state(0, D, 1, N, 2, M);
                run(&mut a, by_elem(q, u, index, 2, 1, 0));
                assert_eq!(
                    a.v[0],
                    reference(D, N, M, q, u == 0, Some(index)),
                    "q={q} u={u} index={index}"
                );
                assert_eq!(a.v[2], M, "Vm is only read");
            }
        }
    }
}

// Issue #322: by-element forms were refused. n bytes are all 1, so each lane is
// the sum of the selected group of Vm and every index gives a different value.
#[test]
fn by_element_index_h_l_selects_one_32_bit_group_of_vm() {
    let m = 0x2828_2828_1E1E_1E1E_1414_1414_0A0A_0A0A; // groups of 10, 20, 30, 40
    for (index, want) in [(0, 40), (1, 80), (2, 120), (3, 160)] {
        let mut a = state(0, 0, 1, bytes(1), 2, m);
        run(&mut a, by_elem(1, 0, index, 2, 1, 0));
        assert_eq!(a.v[0], lanes(want), "index={index}");
    }
}

// Issue #322: by-element forms were refused. INT8 extremes and wrap-around.
#[test]
fn by_element_dot_product_handles_int8_extremes_and_wraps_the_accumulator() {
    let cases = [
        (0, 0x80, 0x80, 0, 65_536),
        (1, 0xFF, 0xFF, 0, 260_100),
        (0, 0x80, 0x7F, 0, 0xFFFF_0200),
        (0, 0x7F, 0x80, 0, 0xFFFF_0200),
        (1, 0x80, 0x80, 0, 65_536), // unsigned 128 * 128 * 4
        (0, 0xFF, 0xFF, 0, 4),      // signed -1 * -1 * 4
        (0, 0x80, 0x80, 0xFFFF_FFF0, 0xFFF0),
        (1, 0xFF, 0xFF, 0xFFFF_FFFF, 260_099),
    ];
    for (u, n, m, acc, want) in cases {
        for index in 0..4 {
            let mut a = state(0, lanes(acc), 1, bytes(n), 2, bytes(m));
            run(&mut a, by_elem(1, u, index, 2, 1, 0));
            assert_eq!(a.v[0], lanes(want), "u={u} n={n:#x} m={m:#x}");
        }
    }
}

// Issue #322: Vm is M:Rm, five bits, unlike the 16-bit by-element long
// multiplies where bit 20 is part of the index. V1 holds a decoy that a decode
// ignoring M would read.
#[test]
fn by_element_vm_above_v15_takes_its_top_bit_from_m() {
    for u in 0..2 {
        let mut a = state(0, D, 3, N, 17, M);
        a.v[1] = bytes(0x55);
        run(&mut a, by_elem(1, u, 2, 17, 3, 0));
        assert_eq!(a.v[0], reference(D, N, M, 1, u == 0, Some(2)), "u={u}");
    }
}

// Issue #322: by-element forms were refused. When Vd is also Vm, the indexed
// group must be the value before the instruction for every destination lane.
#[test]
fn by_element_reads_the_indexed_group_before_writing_an_aliased_vd() {
    let mut a = state(2, M, 1, N, 2, M);
    run(&mut a, by_elem(1, 0, 0, 2, 1, 2));
    assert_eq!(a.v[2], reference(M, N, M, 1, true, Some(0)));
}

// Issue #322: size other than 10 is unallocated for opcode 1110. It reached
// the same SimdOther tail as the real instructions.
#[test]
fn by_element_with_size_other_than_10_is_undefined() {
    for size in [0b00u32, 0b01, 0b11] {
        for u in 0..2 {
            for q in 0..2 {
                let raw = (by_elem(q, u, 1, 2, 1, 0) & !(0b11 << 22)) | (size << 22);
                let got = decode(raw, 0).map(|i| i.opcode);
                assert!(
                    matches!(got, Err(DecodeError::Unknown { .. })),
                    "{raw:#010x}: {got:?}"
                );
            }
        }
    }
}
