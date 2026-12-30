//! Scalar FP data processing with `ptype` 0b11 (half precision, FEAT_FP16, not
//! implemented or advertised) or the unallocated 0b10 is UNDEFINED (issue #403).
//!
//! Half-precision encodings were checked with
//! `llvm-mc -triple=aarch64 -mattr=+fullfp16 -show-encoding`. `ptype` 0b10
//! cannot be assembled, so those encodings are the H ones with bits[23:22]
//! changed to 0b10 (`with_ptype`); S and D neighbours are derived the same way.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
use helm_core::{AccessType, HartException, MemFault, MemInterface};

struct Mem;

impl MemInterface for Mem {
    fn read(&mut self, _a: u64, _s: usize, _t: AccessType) -> Result<u64, MemFault> {
        Ok(0)
    }
    fn write(&mut self, _a: u64, _s: usize, _v: u64, _t: AccessType) -> Result<(), MemFault> {
        Ok(())
    }
}

const PT_S: u32 = 0b00;
const PT_D: u32 = 0b01;
const PT_UNALLOCATED: u32 = 0b10;

const SENTINEL: u64 = 0x5a5a_5a5a_5a5a_5a5a;
const V_SENTINEL: u128 = 0xa5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5_a5a5;
/// N=0 Z=1 C=0 V=1: no compare in this file produces it.
const NZCV_SENTINEL: u32 = 0x5000_0000;

fn with_ptype(raw: u32, ptype: u32) -> u32 {
    (raw & !(0b11 << 22)) | (ptype << 22)
}

fn state(v1: u128, v2: u128, x1: u64) -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.v[0] = V_SENTINEL;
    a.v[1] = v1;
    a.v[2] = v2;
    a.write_x(0, SENTINEL);
    a.write_x(1, x1);
    a.set_nzcv(false, true, false, true);
    a
}

/// `None` when `raw` is refused and V0, X0 and NZCV are untouched, else a
/// description of what it did.
fn accepted(name: &str, raw: u32) -> Option<String> {
    // Half 1.0 and half 2.0: read as S these are tiny subnormals.
    let mut a = state(0x3c00, 0x4000, 1);
    let result = decode(raw, a.pc).map(|insn| execute(&insn, &mut a, &mut Mem, None));
    let refused = matches!(
        result,
        Err(_) | Ok(Err(HartException::IllegalInstruction { .. }))
    );
    let untouched = a.v[0] == V_SENTINEL && a.read_x(0) == SENTINEL && a.nzcv == NZCV_SENTINEL;
    (!refused || !untouched).then(|| {
        format!(
            "{name} {raw:#010x}: V0={:#x} X0={:#x} NZCV={:#x}",
            a.v[0],
            a.read_x(0),
            a.nzcv
        )
    })
}

fn assert_all_refused(cases: &[(&str, u32)]) {
    let ran: Vec<String> = cases
        .iter()
        .filter_map(|&(name, raw)| accepted(name, raw))
        .collect();
    assert!(
        ran.is_empty(),
        "{} of {} encodings were not refused:\n{}",
        ran.len(),
        cases.len(),
        ran.join("\n")
    );
}

/// Most `decode_fp_data` arms never looked at `ptype`, and the executor treated
/// any `ftype` other than 1 as single precision, so an H instruction ran on S
/// values and wrote a wrong result with no fault (#403).
#[test]
fn half_precision_scalar_fp_is_undefined_instead_of_running_as_single() {
    assert_all_refused(&[
        ("fadd h0,h1,h2", 0x1EE2_2820),
        ("fsub h0,h1,h2", 0x1EE2_3820),
        ("fmul h0,h1,h2", 0x1EE2_0820),
        ("fdiv h0,h1,h2", 0x1EE2_1820),
        ("fmax h0,h1,h2", 0x1EE2_4820),
        ("fminnm h0,h1,h2", 0x1EE2_7820),
        ("fnmul h0,h1,h2", 0x1EE2_8820),
        ("fabs h0,h1", 0x1EE0_C020),
        ("fneg h0,h1", 0x1EE1_4020),
        ("fsqrt h0,h1", 0x1EE1_C020),
        ("fmov h0,h1", 0x1EE0_4020),
        ("fcmp h1,h2", 0x1EE2_2020),
        ("fcmp h1,#0.0", 0x1EE0_2028),
        ("fccmp h1,h2,#0,al", 0x1EE2_E420),
        ("fcsel h0,h1,h2,al", 0x1EE2_EC20),
        ("fmov h0,#1.0", 0x1EEE_1000),
        ("scvtf h0,w1", 0x1EE2_0020),
        ("ucvtf h0,x1", 0x9EE3_0020),
        ("fcvtzs w0,h1", 0x1EF8_0020),
        ("fcvtns x0,h1", 0x9EE0_0020),
        ("fmov w0,h1", 0x1EE6_0020),
        ("fmov h0,w1", 0x1EE7_0020),
    ]);
}

/// `ptype` 0b10 names no format, yet the same unguarded arms accepted it and
/// ran it as single precision (#403).
#[test]
fn unallocated_ptype_10_scalar_fp_is_undefined() {
    let u = |raw| with_ptype(raw, PT_UNALLOCATED);
    assert_all_refused(&[
        ("fadd", u(0x1EE2_2820)),
        ("fmul", u(0x1EE2_0820)),
        ("fsqrt", u(0x1EE1_C020)),
        ("fcmp", u(0x1EE2_2020)),
        ("fcsel", u(0x1EE2_EC20)),
        ("fmov imm", u(0x1EEE_1000)),
        ("scvtf", u(0x1EE2_0020)),
        ("fcvtzs", u(0x1EF8_0020)),
    ]);
}

/// FMOV between a GPR and a scalar register pairs W with S and X with D. The
/// decode arm checked neither `sf` nor `ptype`, so the crossed pairs, which are
/// unallocated, executed too (#403).
#[test]
fn fmov_gpr_with_mismatched_width_is_undefined() {
    assert_all_refused(&[
        ("sf=0 ptype=01 to gpr", 0x1E66_0020),
        ("sf=0 ptype=01 from gpr", 0x1E67_0020),
        ("sf=1 ptype=00 to gpr", 0x9E26_0020),
        ("sf=1 ptype=00 from gpr", 0x9E27_0020),
    ]);
}

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

fn s(x: f32) -> u128 {
    u128::from(x.to_bits())
}

fn d(x: f64) -> u128 {
    u128::from(x.to_bits())
}

/// The neighbours of the refused encodings: a guard on `ptype` must not take S
/// or D with it (#403).
#[test]
fn single_and_double_scalar_fp_still_execute() {
    // (H encoding, V1, V2, V0 expected): V1 = 4.0, V2 = 2.0 unless unary.
    let ops = [
        (0x1EE2_2820, 4.0, 2.0, 6.0),  // fadd
        (0x1EE2_3820, 4.0, 2.0, 2.0),  // fsub
        (0x1EE2_0820, 4.0, 2.0, 8.0),  // fmul
        (0x1EE2_1820, 4.0, 2.0, 2.0),  // fdiv
        (0x1EE2_4820, 4.0, 2.0, 4.0),  // fmax
        (0x1EE2_7820, 4.0, 2.0, 2.0),  // fminnm
        (0x1EE2_8820, 4.0, 2.0, -8.0), // fnmul
        (0x1EE0_C020, -4.0, 0.0, 4.0), // fabs
        (0x1EE1_4020, 4.0, 0.0, -4.0), // fneg
        (0x1EE1_C020, 4.0, 0.0, 2.0),  // fsqrt
        (0x1EE0_4020, 4.0, 0.0, 4.0),  // fmov
        (0x1EE2_EC20, 4.0, 2.0, 4.0),  // fcsel al
        (0x1EEE_1000, 0.0, 0.0, 1.0),  // fmov #1.0
    ];
    for (h, x, y, want) in ops {
        let mut a = state(s(x as f32), s(y as f32), 0);
        run(&mut a, with_ptype(h, PT_S));
        assert_eq!(a.v[0], s(want as f32), "S form of {h:#010x}");
        let mut a = state(d(x), d(y), 0);
        run(&mut a, with_ptype(h, PT_D));
        assert_eq!(a.v[0], d(want), "D form of {h:#010x}");
    }
}

#[test]
fn single_and_double_compares_and_gpr_conversions_still_execute() {
    for (ptype, one, two) in [(PT_S, s(1.0), s(2.0)), (PT_D, d(1.0), d(2.0))] {
        // fcmp v1,v2; fcmp v1,#0.0; fccmp v1,v2,#0,al
        for (h, nzcv) in [
            (0x1EE2_2020, 0x8000_0000),
            (0x1EE0_2028, 0x2000_0000),
            (0x1EE2_E420, 0x8000_0000),
        ] {
            let mut a = state(one, two, 0);
            run(&mut a, with_ptype(h, ptype));
            assert_eq!(a.nzcv, nzcv, "{h:#010x} ptype {ptype}");
        }
        // scvtf v0,w1; ucvtf v0,x1
        for h in [0x1EE2_0020, 0x9EE3_0020] {
            let mut a = state(0, 0, 2);
            run(&mut a, with_ptype(h, ptype));
            assert_eq!(a.v[0], two, "{h:#010x} ptype {ptype}");
        }
        // fcvtzs w0,v1; fcvtns x0,v1
        for h in [0x1EF8_0020, 0x9EE0_0020] {
            let mut a = state(two, 0, 0);
            run(&mut a, with_ptype(h, ptype));
            assert_eq!(a.read_x(0), 2, "{h:#010x} ptype {ptype}");
        }
    }
}

#[test]
fn fmov_between_gpr_and_vector_still_works() {
    let v1 = 0x1111_2222_3333_4444_5555_6666_7777_8888;

    let mut a = state(v1, 0, 0);
    run(&mut a, 0x1E26_0020); // fmov w0, s1
    assert_eq!(a.read_x(0), 0x7777_8888);
    run(&mut a, 0x9E66_0020); // fmov x0, d1
    assert_eq!(a.read_x(0), 0x5555_6666_7777_8888);
    run(&mut a, 0x9EAE_0020); // fmov x0, v1.d[1]
    assert_eq!(a.read_x(0), 0x1111_2222_3333_4444);

    let x1 = 0x9999_aaaa_bbbb_cccc;
    let mut a = state(0, 0, x1);
    run(&mut a, 0x9EAF_0020); // fmov v0.d[1], x1
    assert_eq!(
        a.v[0],
        (u128::from(x1) << 64) | (V_SENTINEL & u128::from(u64::MAX))
    );
    run(&mut a, 0x1E27_0020); // fmov s0, w1
    assert_eq!(a.v[0], 0xbbbb_cccc);
    run(&mut a, 0x9E67_0020); // fmov d0, x1
    assert_eq!(a.v[0], u128::from(x1));
}
