//! FEAT_FCMA: FCADD and FCMLA, vector and by-element forms (issue #320).
//!
//! Expected values are either literals worked out in the comment beside them or
//! come from `ref_fcadd` / `ref_fcmla` below, which follow the Arm ARM
//! pseudocode with host arithmetic (exact for non-NaN values under the default
//! FPCR) and share no code with the interpreter. Encodings were checked with
//! `llvm-mc -triple=aarch64 -mattr=+complxnum,+fullfp16`.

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

fn run(a: &mut Aarch64ArchState, raw: u32) {
    let insn = decode(raw, a.pc).expect("decode");
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

const S: u32 = 0b10;
const DBL: u32 = 0b11;

/// FCMLA (vector): `0 Q 1 01110 size 0 Rm 110 rot 1 Rn Rd`, rot * 90 degrees.
fn fcmla(q: u32, size: u32, rot: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    0x2E00_C400 | (q << 30) | (size << 22) | (rm << 16) | (rot << 11) | (rn << 5) | rd
}

/// FCADD (vector): `0 Q 1 01110 size 0 Rm 111 rot 01 Rn Rd`, rot 0 = #90,
/// rot 1 = #270.
fn fcadd(q: u32, size: u32, rot: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    0x2E00_E400 | (q << 30) | (size << 22) | (rm << 16) | (rot << 12) | (rn << 5) | rd
}

/// FCMLA (by element), raw fields: `0 Q 1 01111 size L M Rm 0 rot 1 H 0 Rn Rd`.
/// `rm` is M:Rm.
fn fcmla_elem_raw(q: u32, size: u32, l: u32, h: u32, rot: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    0x2F00_1000
        | (q << 30)
        | (size << 22)
        | (l << 21)
        | (rm << 16)
        | (rot << 13)
        | (h << 11)
        | (rn << 5)
        | rd
}

/// FCMLA (by element) `.4S`: the index is H alone.
fn fcmla_elem_4s(index: u32, rot: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    fcmla_elem_raw(1, S, 0, index, rot, rm, rn, rd)
}

fn lane(v: u128, i: u32, size: u32) -> u64 {
    if size == DBL {
        (v >> (64 * i)) as u64
    } else {
        u64::from((v >> (32 * i)) as u32)
    }
}

fn neg(x: u64, size: u32) -> u64 {
    x ^ if size == DBL { 1 << 63 } else { 1 << 31 }
}

fn host_add(x: u64, y: u64, size: u32) -> u64 {
    if size == DBL {
        (f64::from_bits(x) + f64::from_bits(y)).to_bits()
    } else {
        u64::from((f32::from_bits(x as u32) + f32::from_bits(y as u32)).to_bits())
    }
}

/// FPMulAdd(addend, op1, op2) = addend + op1 * op2, fused.
fn host_mul_add(addend: u64, x: u64, y: u64, size: u32) -> u64 {
    if size == DBL {
        f64::from_bits(x)
            .mul_add(f64::from_bits(y), f64::from_bits(addend))
            .to_bits()
    } else {
        let f = |v: u64| f32::from_bits(v as u32);
        u64::from(f(x).mul_add(f(y), f(addend)).to_bits())
    }
}

fn pairs(q: u32, size: u32) -> u32 {
    if size == DBL {
        1
    } else {
        1 + q
    }
}

fn set_pair(out: &mut u128, e: u32, size: u32, re: u64, im: u64) {
    let width = if size == DBL { 64 } else { 32 };
    *out |= u128::from(re) << (width * 2 * e);
    *out |= u128::from(im) << (width * (2 * e + 1));
}

/// The Arm ARM FCADD operation.
fn ref_fcadd(n: u128, m: u128, q: u32, size: u32, rot: u32) -> u128 {
    let mut out = 0;
    for e in 0..pairs(q, size) {
        let (mr, mi) = (lane(m, 2 * e, size), lane(m, 2 * e + 1, size));
        let (el1, el3) = if rot == 0 {
            (neg(mi, size), mr)
        } else {
            (mi, neg(mr, size))
        };
        let re = host_add(lane(n, 2 * e, size), el1, size);
        let im = host_add(lane(n, 2 * e + 1, size), el3, size);
        set_pair(&mut out, e, size, re, im);
    }
    out
}

/// The Arm ARM FCMLA operation. With `index`, that complex pair of Vm serves
/// every destination pair.
fn ref_fcmla(d: u128, n: u128, m: u128, q: u32, size: u32, rot: u32, index: Option<u32>) -> u128 {
    let mut out = 0;
    for e in 0..pairs(q, size) {
        let k = index.unwrap_or(e);
        let (mr, mi) = (lane(m, 2 * k, size), lane(m, 2 * k + 1, size));
        let (nr, ni) = (lane(n, 2 * e, size), lane(n, 2 * e + 1, size));
        // (element1, element2, element3, element4)
        let (el1, el2, el3, el4) = match rot {
            0 => (mr, nr, mi, nr),
            1 => (neg(mi, size), ni, mr, ni),
            2 => (neg(mr, size), nr, neg(mi, size), nr),
            _ => (mi, ni, neg(mr, size), ni),
        };
        let re = host_mul_add(lane(d, 2 * e, size), el2, el1, size);
        let im = host_mul_add(lane(d, 2 * e + 1, size), el4, el3, size);
        set_pair(&mut out, e, size, re, im);
    }
    out
}

fn words(w: [u32; 4]) -> u128 {
    w.iter()
        .rev()
        .fold(0, |acc, &x| (acc << 32) | u128::from(x))
}

fn floats(f: [f32; 4]) -> u128 {
    words(f.map(f32::to_bits))
}

fn doubles(f: [f64; 2]) -> u128 {
    u128::from(f[0].to_bits()) | (u128::from(f[1].to_bits()) << 64)
}

/// (Vd, Vn, Vm) for an element size. Lane 0 of the S set, and of the D set,
/// is chosen so that a separately rounded multiply then add differs from the
/// fused one.
fn inputs(size: u32) -> (u128, u128, u128) {
    if size == DBL {
        let one_ulp = f64::from_bits(0x3FF0_0000_0000_0001);
        (
            doubles([-f64::from_bits(0x3FF0_0000_0000_0002), 0.1]),
            doubles([one_ulp, -2.75]),
            doubles([one_ulp, 0.3]),
        )
    } else {
        let one_ulp = f32::from_bits(0x3F80_0001);
        (
            floats([-f32::from_bits(0x3F80_0002), 0.1, 100.0, -7.5]),
            floats([one_ulp, -2.75, 3.5, 0.2]),
            floats([one_ulp, 0.3, -1.25, 11.0]),
        )
    }
}

fn state(rd: u32, d: u128, rn: u32, n: u128, rm: u32, m: u128) -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x40_0000;
    a.v[rm as usize] = m;
    a.v[rn as usize] = n;
    a.v[rd as usize] = d;
    a
}

const IOC: u32 = 1 << 0;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const IXC: u32 = 1 << 4;
const FPCR_RZ: u32 = 0b11 << 22;

#[test]
fn the_test_encoders_agree_with_llvm_mc() {
    assert_eq!(fcmla(1, S, 0, 2, 1, 0), 0x6E82_C420); // fcmla v0.4s, v1.4s, v2.4s, #0
    assert_eq!(fcmla(1, S, 1, 2, 1, 0), 0x6E82_CC20); // ... #90
    assert_eq!(fcmla(1, S, 2, 2, 1, 0), 0x6E82_D420); // ... #180
    assert_eq!(fcmla(1, S, 3, 2, 1, 0), 0x6E82_DC20); // ... #270
    assert_eq!(fcmla(0, S, 0, 2, 1, 0), 0x2E82_C420); // .2s
    assert_eq!(fcmla(1, DBL, 1, 2, 1, 0), 0x6EC2_CC20); // .2d, #90
    assert_eq!(fcmla(1, S, 3, 17, 4, 3), 0x6E91_DC83); // v3, v4, v17, #270
    assert_eq!(fcadd(1, S, 0, 2, 1, 0), 0x6E82_E420); // fcadd .4s, #90
    assert_eq!(fcadd(1, S, 1, 2, 1, 0), 0x6E82_F420); // #270
    assert_eq!(fcadd(0, S, 0, 2, 1, 0), 0x2E82_E420); // .2s, #90
    assert_eq!(fcadd(1, DBL, 1, 2, 1, 0), 0x6EC2_F420); // .2d, #270
    assert_eq!(fcmla_elem_4s(0, 0, 2, 1, 0), 0x6F82_1020); // v2.s[0], #0
    assert_eq!(fcmla_elem_4s(1, 1, 2, 1, 0), 0x6F82_3820); // v2.s[1], #90
    assert_eq!(fcmla_elem_4s(1, 2, 18, 1, 0), 0x6F92_5820); // v18.s[1], #180
    assert_eq!(fcmla_elem_4s(0, 3, 18, 1, 0), 0x6F92_7020); // v18.s[0], #270
    assert_eq!(fcmla(1, 0b01, 0, 2, 1, 0), 0x6E42_C420); // .8h
    assert_eq!(fcadd(0, 0b01, 0, 2, 1, 0), 0x2E42_E420); // .4h, #90
    assert_eq!(fcmla_elem_raw(1, 0b01, 1, 0, 0, 2, 1, 0), 0x6F62_1020); // v2.h[1]
    assert_eq!(fcmla_elem_raw(1, 0b01, 1, 1, 0, 2, 1, 0), 0x6F62_1820); // v2.h[3]
    assert_eq!(fcmla_elem_raw(0, 0b01, 1, 0, 0, 2, 1, 0), 0x2F62_1020); // .4h
}

// ── Vector forms ────────────────────────────────────────────────────────────

// Issue #320: FCADD was decoded and then unconditionally refused by the
// executor. `FCADD V0.4S, V1.4S, V2.4S, #90` is the issue's acceptance.
#[test]
fn fcadd_v0_4s_rot_90_and_270_add_the_rotated_operand_instead_of_being_refused() {
    let (d, n, m) = inputs(S);
    for rot in 0..2 {
        let mut a = state(0, d, 1, n, 2, m);
        run(&mut a, fcadd(1, S, rot, 2, 1, 0));
        assert_eq!(a.v[0], ref_fcadd(n, m, 1, S, rot), "rot={rot}");
        assert_eq!((a.v[1], a.v[2]), (n, m), "sources are only read");
    }
}

// Issue #320: the .2S and .2D arrangements of FCADD were refused too.
#[test]
fn fcadd_2s_and_2d_produce_exact_lanes_instead_of_being_refused() {
    for (q, size) in [(0, S), (1, DBL)] {
        let (d, n, m) = inputs(size);
        for rot in 0..2 {
            let mut a = state(0, d, 1, n, 2, m);
            run(&mut a, fcadd(q, size, rot, 2, 1, 0));
            assert_eq!(
                a.v[0],
                ref_fcadd(n, m, q, size, rot),
                "q={q} size={size} rot={rot}"
            );
        }
    }
}

// Issue #320: FCMLA (vector) was decoded and then unconditionally refused.
// Each rotation picks different operands and signs, so all four are pinned.
#[test]
fn fcmla_vector_applies_each_rotation_fused_instead_of_being_refused() {
    for (q, size) in [(1, S), (0, S), (1, DBL)] {
        let (d, n, m) = inputs(size);
        for rot in 0..4 {
            let mut a = state(0, d, 1, n, 2, m);
            run(&mut a, fcmla(q, size, rot, 2, 1, 0));
            assert_eq!(
                a.v[0],
                ref_fcmla(d, n, m, q, size, rot, None),
                "q={q} size={size} rot={rot}"
            );
        }
    }
}

// Issue #320: with FCMLA refused no guest could form a complex product.
// #0 then #90: (1+2i)(3+4i) = -5+10i and (5+6i)(7+8i) = -13+82i.
#[test]
fn fcmla_rot_0_then_rot_90_forms_the_full_complex_product() {
    let n = floats([1.0, 2.0, 5.0, 6.0]);
    let m = floats([3.0, 4.0, 7.0, 8.0]);
    let mut a = state(0, 0, 1, n, 2, m);
    run(&mut a, fcmla(1, S, 0, 2, 1, 0));
    assert_eq!(a.v[0], floats([3.0, 4.0, 35.0, 40.0]));
    run(&mut a, fcmla(1, S, 1, 2, 1, 0));
    assert_eq!(a.v[0], floats([-5.0, 10.0, -13.0, 82.0]));
}

// Issue #320: the refused instructions had no defined aliasing behaviour.
// Both lanes of a pair must see the sources as they were before the write.
#[test]
fn fcadd_and_fcmla_read_both_sources_before_writing_an_aliased_vd() {
    let (_, n, m) = inputs(S);
    for rot in 0..2 {
        for (rd, label) in [(1, "Vd=Vn"), (2, "Vd=Vm")] {
            let mut a = state(1, n, 1, n, 2, m);
            run(&mut a, fcadd(1, S, rot, 2, 1, rd));
            assert_eq!(a.v[rd as usize], ref_fcadd(n, m, 1, S, rot), "{label}");
        }
    }
    for rot in 0..4 {
        for (rd, old, label) in [(1, n, "Vd=Vn"), (2, m, "Vd=Vm")] {
            let mut a = state(1, n, 1, n, 2, m);
            run(&mut a, fcmla(1, S, rot, 2, 1, rd));
            assert_eq!(
                a.v[rd as usize],
                ref_fcmla(old, n, m, 1, S, rot, None),
                "{label} rot={rot}"
            );
        }
    }
}

// ── By element ──────────────────────────────────────────────────────────────

// Issue #320: FCMLA by element was not decoded at all; it fell into SimdOther
// and raised IllegalInstruction.
#[test]
fn fcmla_by_element_uses_the_indexed_complex_pair_instead_of_being_refused() {
    let (d, n, m) = inputs(S);
    for index in 0..2 {
        for rot in 0..4 {
            let mut a = state(0, d, 1, n, 2, m);
            run(&mut a, fcmla_elem_4s(index, rot, 2, 1, 0));
            assert_eq!(
                a.v[0],
                ref_fcmla(d, n, m, 1, S, rot, Some(index)),
                "index={index} rot={rot}"
            );
            assert_eq!(a.v[2], m, "Vm is only read");
        }
    }
}

// Issue #320: by-element FCMLA was not decoded. Vm is M:Rm, five bits; V2
// holds a decoy that a decode ignoring M would read for V18.
#[test]
fn fcmla_by_element_vm_above_v15_takes_its_top_bit_from_m() {
    let (d, n, m) = inputs(S);
    for index in 0..2 {
        for rot in 0..4 {
            let mut a = state(0, d, 1, n, 18, m);
            a.v[2] = floats([9.0, 9.0, 9.0, 9.0]);
            run(&mut a, fcmla_elem_4s(index, rot, 18, 1, 0));
            assert_eq!(
                a.v[0],
                ref_fcmla(d, n, m, 1, S, rot, Some(index)),
                "index={index} rot={rot}"
            );
        }
    }
}

// Issue #320: by-element FCMLA was not decoded. When Vd is also Vm, the
// indexed pair must be the value before the instruction for every pair.
#[test]
fn fcmla_by_element_reads_the_indexed_pair_before_writing_an_aliased_vd() {
    let (_, n, m) = inputs(S);
    for index in 0..2 {
        for rot in 0..4 {
            let mut a = state(2, m, 1, n, 2, m);
            run(&mut a, fcmla_elem_4s(index, rot, 2, 1, 2));
            assert_eq!(
                a.v[2],
                ref_fcmla(m, n, m, 1, S, rot, Some(index)),
                "index={index} rot={rot}"
            );
        }
    }
}

// Issue #320: the refused Q=0 forms never wrote Vd, so nothing checked that
// bits [127:64] are cleared.
#[test]
fn fcadd_and_fcmla_2s_clear_the_upper_half_of_vd() {
    let (_, n, m) = inputs(S);
    let d = u128::MAX << 64;
    let raws = [
        fcadd(0, S, 0, 2, 1, 0),
        fcadd(0, S, 1, 2, 1, 0),
        fcmla(0, S, 0, 2, 1, 0),
        fcmla(0, S, 3, 2, 1, 0),
    ];
    for raw in raws {
        let mut a = state(0, d, 1, n, 2, m);
        run(&mut a, raw);
        assert_eq!(a.v[0] >> 64, 0, "{raw:#010x}");
    }
}

// ── FPSR, FPCR and NaNs ─────────────────────────────────────────────────────

// Issue #320: a refused FCADD raised no FP exception. Lane 0 is
// 1.0 - (-2^-25), inexact, rounding to 1.0; every other lane is exact. The
// flags already set stay set.
#[test]
fn an_inexact_fcadd_sets_ixc_and_keeps_the_earlier_flags() {
    let n = floats([1.0, 0.0, 0.0, 0.0]);
    let m = words([0, 0xB300_0000, 0, 0]);
    let mut a = state(0, 0, 1, n, 2, m);
    a.fpsr = DZC | OFC;
    run(&mut a, fcadd(1, S, 0, 2, 1, 0));
    assert_eq!(a.v[0], floats([1.0, 0.0, 0.0, 0.0]));
    assert_eq!(a.fpsr, DZC | OFC | IXC);
}

// Issue #320: a refused FCMLA never signalled Invalid Operation. Lane 0 is
// 0 + inf * 0, the default NaN; lane 1 is 0 + inf * 1; the second pair is
// exact.
#[test]
fn fcmla_of_infinity_by_zero_yields_the_default_nan_and_accumulates_ioc() {
    let n = floats([f32::INFINITY, 9.0, 1.0, 0.0]);
    let m = floats([0.0, 1.0, 2.0, 3.0]);
    let mut a = state(0, 0, 1, n, 2, m);
    a.fpsr = IXC;
    run(&mut a, fcmla(1, S, 0, 2, 1, 0));
    assert_eq!(
        a.v[0],
        words([0x7FC0_0000, 0x7F80_0000, 0x4000_0000, 0x4040_0000])
    );
    assert_eq!(a.fpsr, IXC | IOC);
}

// Issue #320: the fix must honour FPCR.RMode rather than use host rounding.
// Lane 1 of #90 is 1.0 + 0x33800001 (2^-24 + 2^-47), just above half an ulp:
// RN gives 0x3F800001, RZ gives 0x3F800000.
#[test]
fn fcadd_rounds_as_fpcr_rmode_says() {
    for (fpcr, want) in [(0, 0x3F80_0001), (FPCR_RZ, 0x3F80_0000)] {
        let n = floats([0.0, 1.0, 0.0, 0.0]);
        let m = words([0x3380_0001, 0, 0, 0]);
        let mut a = state(0, 0, 1, n, 2, m);
        a.fpcr = fpcr;
        run(&mut a, fcadd(1, S, 0, 2, 1, 0));
        assert_eq!(a.v[0], words([0, want, 0, 0]), "fpcr={fpcr:#x}");
        assert_eq!(a.fpsr, IXC, "fpcr={fpcr:#x}");
    }
}

// Issue #320: #180 is FPNeg of Vm before FPMulAdd, not a negated result, so a
// quiet NaN in Vm propagates with its sign flipped. Lane 1 is 10 - 2 * 3.
#[test]
fn fcmla_rot_180_propagates_a_negated_quiet_nan_from_vm() {
    let d = floats([1.0, 10.0, 0.0, 0.0]);
    let n = floats([2.0, 0.0, 0.0, 0.0]);
    let m = words([0x7FC0_0001, 3.0f32.to_bits(), 0, 0]);
    let mut a = state(0, d, 1, n, 2, m);
    run(&mut a, fcmla(1, S, 2, 2, 1, 0));
    assert_eq!(lane(a.v[0], 0, S), 0xFFC0_0001);
    assert_eq!(lane(a.v[0], 1, S), u64::from(4.0f32.to_bits()));
    assert_eq!(a.fpsr, 0, "a quiet NaN raises no flag");
}

// ── Forms that stay refused ─────────────────────────────────────────────────

// Issue #320: implementing the S and D forms must not let the half-precision
// ones through; FEAT_FP16 is not implemented (#323).
#[test]
fn half_precision_fcadd_and_fcmla_stay_refused_without_fp16() {
    let raws = [
        fcmla(1, 0b01, 0, 2, 1, 0),                // fcmla v0.8h, ..., #0
        fcadd(0, 0b01, 0, 2, 1, 0),                // fcadd v0.4h, ..., #90
        fcmla_elem_raw(1, 0b01, 1, 0, 0, 2, 1, 0), // fcmla v0.8h, ..., v2.h[1]
    ];
    for raw in raws {
        let mut a = state(0, 0, 1, 0, 2, 0);
        let insn = decode(raw, a.pc).expect("decode");
        let got = execute(&insn, &mut a, &mut Mem, None);
        assert!(
            matches!(got, Err(HartException::IllegalInstruction { .. })),
            "{raw:#010x}: {got:?}"
        );
    }
}

// Issue #320: decoding FCMLA by element must not accept the unallocated
// encodings around it: S with L=1 or Q=0, and sizes 00 and 11.
#[test]
fn unallocated_fcmla_by_element_encodings_stay_undefined() {
    let mut raws = Vec::new();
    for rot in 0..4 {
        for h in 0..2 {
            raws.push(fcmla_elem_raw(1, S, 1, h, rot, 2, 1, 0));
            raws.push(fcmla_elem_raw(0, S, 0, h, rot, 2, 1, 0));
            for size in [0b00, 0b11] {
                for q in 0..2 {
                    raws.push(fcmla_elem_raw(q, size, 0, h, rot, 2, 1, 0));
                }
            }
        }
    }
    for raw in raws {
        let mut a = state(0, 0, 1, 0, 2, 0);
        // Refusal at decode or at execute is equally undefined to the guest.
        if let Ok(insn) = decode(raw, a.pc) {
            let got = execute(&insn, &mut a, &mut Mem, None);
            assert!(
                matches!(got, Err(HartException::IllegalInstruction { .. })),
                "{raw:#010x}: {got:?}"
            );
        }
    }
}
