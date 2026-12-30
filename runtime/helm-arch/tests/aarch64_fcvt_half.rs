//! FCVT to and from half precision: scalar `FCVT` and vector `FCVTL`/`FCVTN`
//! (issue #398). These are base Armv8.0 FP/AdvSIMD, not FEAT_FP16.
//!
//! Every expected value is derived by hand, in the comment beside it, from the
//! Arm ARM pseudocode (`FPConvert`, `FPUnpackCV`, `FPRoundCV`, `FPRoundBase`,
//! `FPConvertNaN`). Encodings were checked with
//! `llvm-mc -triple=aarch64 -show-encoding`.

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
    let insn =
        decode(raw, a.pc).unwrap_or_else(|e| panic!("{raw:#010x} was refused by decode: {e:?}"));
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

// FPSR cumulative flags.
const IOC: u32 = 1 << 0;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const IDC: u32 = 1 << 7;

// FPCR: RMode [23:22], FZ16 19, FZ 24, DN 25, AHP 26.
const RN: u32 = 0b00 << 22;
const RP: u32 = 0b01 << 22;
const RM: u32 = 0b10 << 22;
const RZ: u32 = 0b11 << 22;
const FZ16: u32 = 1 << 19;
const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;
const AHP: u32 = 1 << 26;

// Scalar `ptype` / `opc` values.
const S: u32 = 0b00;
const D: u32 = 0b01;
const H: u32 = 0b11;

// Vector `sz`: which pair of formats FCVTL/FCVTN convert between.
const HS: u32 = 0;
const SD: u32 = 1;

const ONES: u128 = u128::MAX;

/// Scalar FCVT: `0 0 0 11110 ptype 1 0001 opc 10000 Rn Rd`, `ptype` is the
/// source format and `opc` the destination format.
fn fcvt(ptype: u32, opc: u32, rn: u32, rd: u32) -> u32 {
    0x1E22_4000 | (ptype << 22) | (opc << 15) | (rn << 5) | rd
}

/// FCVTN{2}: `0 Q 0 01110 0 sz 10000 10110 10 Rn Rd`.
fn fcvtn(q: u32, sz: u32, rn: u32, rd: u32) -> u32 {
    0x0E21_6800 | (q << 30) | (sz << 22) | (rn << 5) | rd
}

/// FCVTL{2}: `0 Q 0 01110 0 sz 10000 10111 10 Rn Rd`.
fn fcvtl(q: u32, sz: u32, rn: u32, rd: u32) -> u32 {
    0x0E21_7800 | (q << 30) | (sz << 22) | (rn << 5) | rd
}

/// Run scalar `FCVT <dst>0, <src>1` with `src` in the low bits of V1, ones
/// above it in V1 and ones throughout V0. Returns (all of V0, FPSR).
fn convert(ptype: u32, opc: u32, src: u64, fpcr: u32) -> (u128, u32) {
    let width = match ptype {
        S => 32,
        D => 64,
        _ => 16,
    };
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = ONES;
    a.v[1] = (ONES << width) | u128::from(src);
    run(&mut a, fcvt(ptype, opc, 1, 0));
    (a.v[0], a.fpsr)
}

/// Each case is (source bits, FPCR, expected destination, expected FPSR).
fn check(ptype: u32, opc: u32, cases: &[(u64, u32, u64, u32)]) {
    for &(src, fpcr, want, flags) in cases {
        let (got, fpsr) = convert(ptype, opc, src, fpcr);
        assert_eq!(
            (got, fpsr),
            (u128::from(want), flags),
            "source {src:#x} FPCR {fpcr:#x}: got {got:#x} FPSR {fpsr:#x}, \
             want {want:#x} FPSR {flags:#x}"
        );
    }
}

fn halves(h: [u16; 4]) -> u64 {
    h.iter().rev().fold(0, |acc, &x| (acc << 16) | u64::from(x))
}

fn words(w: [u32; 4]) -> u128 {
    w.iter()
        .rev()
        .fold(0, |acc, &x| (acc << 32) | u128::from(x))
}

fn dwords(d: [u64; 2]) -> u128 {
    u128::from(d[0]) | (u128::from(d[1]) << 64)
}

/// Run `raw` (Rn = V1, Rd = V0) and return (V0, FPSR).
fn vector(raw: u32, vn: u128, vd: u128, fpcr: u32) -> (u128, u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = vd;
    a.v[1] = vn;
    run(&mut a, raw);
    assert_eq!(a.v[1], vn, "{raw:#010x}: the source is only read");
    (a.v[0], a.fpsr)
}

#[test]
fn the_test_encoders_agree_with_llvm_mc() {
    assert_eq!(fcvt(S, H, 1, 0), 0x1E23_C020); // fcvt h0, s1
    assert_eq!(fcvt(D, H, 1, 0), 0x1E63_C020); // fcvt h0, d1
    assert_eq!(fcvt(H, S, 1, 0), 0x1EE2_4020); // fcvt s0, h1
    assert_eq!(fcvt(H, D, 1, 0), 0x1EE2_C020); // fcvt d0, h1
    assert_eq!(fcvt(S, D, 1, 0), 0x1E22_C020); // fcvt d0, s1
    assert_eq!(fcvt(D, S, 1, 0), 0x1E62_4020); // fcvt s0, d1
    assert_eq!(fcvtn(0, HS, 1, 0), 0x0E21_6820); // fcvtn v0.4h, v1.4s
    assert_eq!(fcvtn(1, HS, 1, 0), 0x4E21_6820); // fcvtn2 v0.8h, v1.4s
    assert_eq!(fcvtn(0, SD, 1, 0), 0x0E61_6820); // fcvtn v0.2s, v1.2d
    assert_eq!(fcvtn(1, SD, 1, 0), 0x4E61_6820); // fcvtn2 v0.4s, v1.2d
    assert_eq!(fcvtl(0, HS, 1, 0), 0x0E21_7820); // fcvtl v0.4s, v1.4h
    assert_eq!(fcvtl(1, HS, 1, 0), 0x4E21_7820); // fcvtl2 v0.4s, v1.8h
    assert_eq!(fcvtl(0, SD, 1, 0), 0x0E61_7820); // fcvtl v0.2d, v1.2s
    assert_eq!(fcvtl(1, SD, 1, 0), 0x4E61_7820); // fcvtl2 v0.2d, v1.4s
}

// ── Scalar, to half ─────────────────────────────────────────────────────────

// Issue #398: the decoder only knew the S<->D pair of FCVT, so every H form
// was refused although it is base Armv8.0.
#[test]
fn fcvt_h_from_s_rounds_ties_to_even() {
    // Half 1.0 is 0x3C00 and its ulp is 2^-10; single's ulp at 1.0 is 2^-23.
    check(
        S,
        H,
        &[
            // 1 + 2^-11 (frac bit 12): half way 0x3C00/0x3C01, even is 0x3C00.
            (0x3F80_1000, RN, 0x3C00, IXC),
            // 1 + 3*2^-11: half way 0x3C01/0x3C02, even is 0x3C02.
            (0x3F80_3000, RN, 0x3C02, IXC),
            // 1.5 = 1 + 512 * 2^-10.
            (0x3FC0_0000, RN, 0x3E00, 0),
            // -0.0 keeps its sign.
            (0x8000_0000, RN, 0x8000, 0),
        ],
    );
}

// Issue #398: a narrowing FCVT is the case that has to honour FPCR.RMode.
#[test]
fn fcvt_h_from_s_honours_every_rounding_mode() {
    check(
        S,
        H,
        &[
            // 1 + 2^-12, a quarter of an ulp above 0x3C00: only RP goes up.
            (0x3F80_0800, RN, 0x3C00, IXC),
            (0x3F80_0800, RP, 0x3C01, IXC),
            (0x3F80_0800, RM, 0x3C00, IXC),
            (0x3F80_0800, RZ, 0x3C00, IXC),
            // Negated: only RM goes away from zero.
            (0xBF80_0800, RN, 0xBC00, IXC),
            (0xBF80_0800, RP, 0xBC00, IXC),
            (0xBF80_0800, RM, 0xBC01, IXC),
            (0xBF80_0800, RZ, 0xBC00, IXC),
            // 1 + 3*2^-12, three quarters of an ulp: RN and RP go up.
            (0x3F80_1800, RN, 0x3C01, IXC),
            (0x3F80_1800, RP, 0x3C01, IXC),
            (0x3F80_1800, RM, 0x3C00, IXC),
            (0x3F80_1800, RZ, 0x3C00, IXC),
            (0xBF80_1800, RN, 0xBC01, IXC),
            (0xBF80_1800, RP, 0xBC00, IXC),
            (0xBF80_1800, RM, 0xBC01, IXC),
            (0xBF80_1800, RZ, 0xBC00, IXC),
        ],
    );
}

// Issue #398: half has a far smaller range than single, so FCVT overflows for
// ordinary inputs, to infinity or to 0x7BFF depending on the rounding mode.
#[test]
fn fcvt_h_from_s_overflows_to_infinity_or_max_normal() {
    // Max normal half 0x7BFF = 65504, ulp 32.
    check(
        S,
        H,
        &[
            // 65504 itself is exact.
            (0x477F_E000, RN, 0x7BFF, 0),
            // 65519 is below the half-way point: stays at max, inexact only.
            (0x477F_EF00, RN, 0x7BFF, IXC),
            // 65520 is half way and 0x7BFF is odd: rounds to 2^16, overflow.
            (0x477F_F000, RN, 0x7C00, OFC | IXC),
            // RZ truncates 65520 to max normal: no overflow at all.
            (0x477F_F000, RZ, 0x7BFF, IXC),
            // 65505 rounded up reaches 2^16.
            (0x477F_E100, RP, 0x7C00, OFC | IXC),
            // 1e6 (0x49742400) is out of range in every mode.
            (0x4974_2400, RN, 0x7C00, OFC | IXC),
            (0x4974_2400, RZ, 0x7BFF, OFC | IXC),
            (0x4974_2400, RM, 0x7BFF, OFC | IXC),
            (0xC974_2400, RN, 0xFC00, OFC | IXC),
            (0xC974_2400, RM, 0xFC00, OFC | IXC),
            (0xC974_2400, RP, 0xFBFF, OFC | IXC),
            // Infinity is not an overflow.
            (0x7F80_0000, RN, 0x7C00, 0),
            (0xFF80_0000, RN, 0xFC00, 0),
        ],
    );
}

// Issue #398: with FPCR.AHP the destination has no infinities or NaNs, reaches
// 131008, and saturates with Invalid Operation instead of Overflow/Inexact.
#[test]
fn fcvt_h_from_s_in_alternative_half_precision_saturates_with_invalid() {
    check(
        S,
        H,
        &[
            // 65536 = 2^16: biased exponent 31 is normal in AHP, exact.
            (0x4780_0000, AHP, 0x7C00, 0),
            // 70000 = 65536 + 69.75 * 64 (ulp 64 at 2^16): 70 = 0x46.
            (0x4788_B800, AHP, 0x7C46, IXC),
            // 1e6 needs biased exponent 34 (>= 32): all ones, IOC, no IXC.
            (0x4974_2400, AHP, 0x7FFF, IOC),
            (0xC974_2400, AHP, 0xFFFF, IOC),
            // 131040 is half way above 131008 (0x7FFF, odd): rounds to 2^17.
            (0x47FF_F000, AHP, 0x7FFF, IOC),
            // Truncated, it stays in range and is merely inexact.
            (0x47FF_F000, AHP | RZ, 0x7FFF, IXC),
            (0x7F80_0000, AHP, 0x7FFF, IOC),
            (0xFF80_0000, AHP, 0xFFFF, IOC),
        ],
    );
}

// Issue #398: half subnormals are produced from normal singles; tininess is
// detected before rounding and a half result is never flushed.
#[test]
fn fcvt_h_from_s_produces_subnormals_and_reports_underflow() {
    // The smallest half subnormal is 2^-24; the smallest normal is 2^-14.
    check(
        S,
        H,
        &[
            // 2^-24 is exact: tiny, but no Underflow.
            (0x3380_0000, RN, 0x0001, 0),
            // 2^-14 is the smallest normal, exact.
            (0x3880_0000, RN, 0x0400, 0),
            // 1.5 * 2^-24: half way 1/2 ulp units, even is 2.
            (0x33C0_0000, RN, 0x0002, UFC | IXC),
            // 2.5 * 2^-24 = 1.25 * 2^-23: even is 2 again.
            (0x3420_0000, RN, 0x0002, UFC | IXC),
            // 2^-26, a quarter of the smallest subnormal.
            (0x3280_0000, RN, 0x0000, UFC | IXC),
            (0x3280_0000, RP, 0x0001, UFC | IXC),
            (0xB280_0000, RM, 0x8001, UFC | IXC),
            (0xB280_0000, RN, 0x8000, UFC | IXC),
            // 2^-14 - 2^-38 rounds up to the smallest normal, but it was tiny
            // before rounding, so Underflow is still raised.
            (0x387F_FFFF, RN, 0x0400, UFC | IXC),
            // FPCR.FZ does not flush a half result.
            (0x3380_0000, FZ, 0x0001, 0),
        ],
    );
}

// Issue #398: FPCR.FZ flushes a subnormal single source (IDC, not UFC); without
// it the same value is merely tiny.
#[test]
fn fcvt_h_from_s_flushes_a_subnormal_source_only_under_fz() {
    check(
        S,
        H,
        &[
            (0x0000_0001, FZ, 0x0000, IDC),
            (0x8000_0001, FZ, 0x8000, IDC),
            // RP would give 0x0001 were the source not flushed first.
            (0x0000_0001, FZ | RP, 0x0000, IDC),
            (0x0000_0001, RN, 0x0000, UFC | IXC),
            (0x0000_0001, RP, 0x0001, UFC | IXC),
        ],
    );
}

// Issue #398: NaN conversion has its own rules (payload truncation, quieting,
// DN, and zero under AHP).
#[test]
fn fcvt_h_from_s_converts_nans() {
    check(
        S,
        H,
        &[
            // qNaN, frac 0x557FFF: frac >> 13 = 0x2AB, low bits dropped.
            (0x7FD5_7FFF, RN, 0x7EAB, 0),
            (0xFFD5_7FFF, RN, 0xFEAB, 0),
            // sNaN, frac 0x012345: frac >> 13 = 9, quiet bit 0x200 set.
            (0x7F81_2345, RN, 0x7E09, IOC),
            // sNaN whose payload is entirely truncated is still a NaN.
            (0x7F80_0001, RN, 0x7E00, IOC),
            // DN: the default NaN, sign dropped.
            (0xFFD5_7FFF, DN, 0x7E00, 0),
            (0x7F81_2345, DN, 0x7E00, IOC),
            // AHP has no NaN: signed zero and IOC, even for a qNaN or with DN.
            (0x7FD5_7FFF, AHP, 0x0000, IOC),
            (0xFFD5_7FFF, AHP, 0x8000, IOC),
            (0xFF81_2345, AHP | DN, 0x8000, IOC),
        ],
    );
}

// Issue #398: D to H must round once. Going through single first rounds twice
// and lands on the wrong half.
#[test]
fn fcvt_h_from_d_rounds_once() {
    // x = 1 + 2^-11 + 2^-30 = 0x3FF0_0200_0040_0000 (frac bits 41 and 22).
    // It is above the half-way point 1 + 2^-11, so the half is 0x3C01.
    // Via single: 2^-30 is under half an S ulp (2^-24), giving exactly
    // 1 + 2^-11, which then ties to even 0x3C00.
    check(
        D,
        H,
        &[
            (0x3FF0_0200_0040_0000, RN, 0x3C01, IXC),
            (0xBFF0_0200_0040_0000, RN, 0xBC01, IXC),
        ],
    );
}

// Issue #398: the rest of D to H (the double source has its own NaN payload
// position, range and flush).
#[test]
fn fcvt_h_from_d_converts_ordinary_and_special_values() {
    check(
        D,
        H,
        &[
            // -2.5 = -1.25 * 2: biased exponent 16, frac 0x100.
            (0xC004_0000_0000_0000, RN, 0xC100, 0),
            // 1e300.
            (0x7E37_E43C_8800_759C, RN, 0x7C00, OFC | IXC),
            // sNaN, frac bit 50: frac[50:42] = 0x100, plus the quiet bit.
            (0x7FF4_0000_0000_0000, RN, 0x7F00, IOC),
            (0x7FF4_0000_0000_0000, DN, 0x7E00, IOC),
            (0x0000_0000_0000_0001, FZ, 0x0000, IDC),
            (0x0000_0000_0000_0001, RN, 0x0000, UFC | IXC),
        ],
    );
}

// ── Scalar, from half ───────────────────────────────────────────────────────

// Issue #398: widening from half is always exact, including half subnormals.
#[test]
fn fcvt_s_from_h_is_exact() {
    check(
        H,
        S,
        &[
            (0x3C00, RN, 0x3F80_0000, 0),
            // 2^-24.
            (0x0001, RN, 0x3380_0000, 0),
            (0x8001, RN, 0xB380_0000, 0),
            // 1023 * 2^-24 = 2^-15 * (1 + 511/512).
            (0x03FF, RN, 0x387F_C000, 0),
            // 65504: frac 0x3FF << 13.
            (0x7BFF, RN, 0x477F_E000, 0),
            (0x7C00, RN, 0x7F80_0000, 0),
            (0xFC00, RN, 0xFF80_0000, 0),
            // qNaN: frac 0x2AB << 13.
            (0x7EAB, RN, 0x7FD5_6000, 0),
            // sNaN frac 0x101, quieted to 0x301 << 13.
            (0x7D01, RN, 0x7FE0_2000, IOC),
            (0xFD01, RN, 0xFFE0_2000, IOC),
            (0xFEAB, DN, 0x7FC0_0000, 0),
            (0x7D01, DN, 0x7FC0_0000, IOC),
        ],
    );
}

// Issue #398: the same into double, whose fraction shift is 42 bits.
#[test]
fn fcvt_d_from_h_is_exact() {
    check(
        H,
        D,
        &[
            (0x0001, RN, 0x3E70_0000_0000_0000, 0),
            (0x7BFF, RN, 0x40EF_FC00_0000_0000, 0),
            (0xC100, RN, 0xC004_0000_0000_0000, 0),
            (0x7C00, RN, 0x7FF0_0000_0000_0000, 0),
            (0xFC00, RN, 0xFFF0_0000_0000_0000, 0),
            (0x7EAB, RN, 0x7FFA_AC00_0000_0000, 0),
            (0x7D01, RN, 0x7FFC_0400_0000_0000, IOC),
            (0x7D01, DN, 0x7FF8_0000_0000_0000, IOC),
        ],
    );
}

// Issue #398: an AHP source has no infinities or NaNs; exponent 31 is normal.
#[test]
fn fcvt_from_h_in_alternative_half_precision_reads_exponent_31_as_normal() {
    check(
        H,
        S,
        &[
            // 65536.
            (0x7C00, AHP, 0x4780_0000, 0),
            // 131008 = (2 - 2^-10) * 2^16.
            (0x7FFF, AHP, 0x47FF_E000, 0),
            (0xFFFF, AHP, 0xC7FF_E000, 0),
            // Would be an sNaN in IEEE half: 2^16 * (1 + 0x101/1024).
            (0x7D01, AHP, 0x47A0_2000, 0),
        ],
    );
    check(
        H,
        D,
        &[
            (0x7C00, AHP, 0x40F0_0000_0000_0000, 0),
            (0x7FFF, AHP, 0x40FF_FC00_0000_0000, 0),
        ],
    );
}

// Issue #398: FPUnpackCV forces FZ16 to 0, so neither FZ nor FZ16 may flush a
// half source of a conversion.
#[test]
fn fcvt_from_h_never_flushes_a_subnormal_source() {
    check(H, S, &[(0x0001, FZ | FZ16, 0x3380_0000, 0)]);
    check(H, D, &[(0x8001, FZ | FZ16, 0xBE70_0000_0000_0000, 0)]);
}

// Issue #398: a scalar write clears the rest of the 128-bit register, which an
// H-sized write is the easiest to get wrong.
#[test]
fn fcvt_with_a_half_operand_zeroes_the_rest_of_the_destination_register() {
    // `convert` presets V0 to all ones and compares all 128 bits.
    for (ptype, opc, src, want) in [
        (S, H, 0x3F80_0000, 0x3C00),
        (D, H, 0x3FF0_0000_0000_0000, 0x3C00),
        (H, S, 0x3C00, 0x3F80_0000),
        (H, D, 0x3C00, 0x3FF0_0000_0000_0000_u64),
    ] {
        let (got, _) = convert(ptype, opc, src, RN);
        assert_eq!(got, u128::from(want), "ptype {ptype} opc {opc}");
    }
}

// ── Vector ──────────────────────────────────────────────────────────────────

/// V0 before an FCVTN2: the low half must survive.
const KEEP: u128 = 0xDEAD_BEEF_CAFE_F00D_0123_4567_89AB_CDEF;

// Issue #398: FCVTN/FCVTN2 had no decode and fell into the refused SIMD arm.
#[test]
fn fcvtn_4s_to_4h_narrows_into_the_half_selected_by_q() {
    // 1.0 -> 0x3C00; 1 + 2^-12 -> 0x3C00 (IXC); -2.5 -> 0xC100;
    // 65536 -> infinity (OFC, IXC).
    let vn = words([0x3F80_0000, 0x3F80_0800, 0xC020_0000, 0x4780_0000]);
    let want = halves([0x3C00, 0x3C00, 0xC100, 0x7C00]);

    let (v, fpsr) = vector(fcvtn(0, HS, 1, 0), vn, ONES, RN);
    assert_eq!(v, u128::from(want), "FCVTN zeroes the upper 64 bits");
    assert_eq!(fpsr, OFC | IXC);

    let (v, fpsr) = vector(fcvtn(1, HS, 1, 0), vn, KEEP, RN);
    assert_eq!(
        v,
        dwords([KEEP as u64, want]),
        "FCVTN2 keeps the low 64 bits"
    );
    assert_eq!(fpsr, OFC | IXC);
}

// Issue #398: each lane raises its own flags and they accumulate in FPSR.
#[test]
fn fcvtn_4s_to_4h_accumulates_the_flags_of_every_lane() {
    // sNaN -> 0x7E09 (IOC); 2^-26 -> 0 (UFC, IXC); 1.5 -> 0x3E00; -0.0.
    let vn = words([0x7F81_2345, 0x3280_0000, 0x3FC0_0000, 0x8000_0000]);
    let mut a = Aarch64ArchState::new();
    a.fpsr = DZC;
    a.v[1] = vn;
    run(&mut a, fcvtn(0, HS, 1, 0));
    assert_eq!(a.v[0], u128::from(halves([0x7E09, 0, 0x3E00, 0x8000])));
    assert_eq!(a.fpsr, DZC | IOC | UFC | IXC, "flags are cumulative");

    // One inexact lane, last: 1 + 2^-12.
    let vn = words([0x3F80_0000, 0x3F80_0000, 0x3F80_0000, 0x3F80_0800]);
    let (v, fpsr) = vector(fcvtn(0, HS, 1, 0), vn, 0, RN);
    assert_eq!(v, u128::from(halves([0x3C00; 4])));
    assert_eq!(fpsr, IXC);
}

// Issue #398: the vector form takes its controls from FPCR like the scalar one.
#[test]
fn fcvtn_4s_to_4h_honours_rounding_mode_and_alternative_half_precision() {
    // +/-(1 + 2^-12) under RP: up to 0x3C01, toward zero to 0xBC00.
    let vn = words([0x3F80_0800, 0xBF80_0800, 0x3F80_0800, 0xBF80_0800]);
    let (v, fpsr) = vector(fcvtn(0, HS, 1, 0), vn, 0, RP);
    assert_eq!(
        v,
        u128::from(halves([0x3C01, 0xBC00, 0x3C01, 0xBC00])),
        "RP"
    );
    assert_eq!(fpsr, IXC);

    // AHP: infinity -> 0x7FFF (IOC); 65536 -> 0x7C00; qNaN -> 0 (IOC); 1.0.
    let vn = words([0x7F80_0000, 0x4780_0000, 0x7FC0_0000, 0x3F80_0000]);
    let (v, fpsr) = vector(fcvtn(0, HS, 1, 0), vn, 0, AHP);
    assert_eq!(
        v,
        u128::from(halves([0x7FFF, 0x7C00, 0x0000, 0x3C00])),
        "AHP"
    );
    assert_eq!(fpsr, IOC);
}

// Issue #398: the 2D to 2S size of FCVTN was refused too.
#[test]
fn fcvtn_2d_to_2s_narrows_into_the_half_selected_by_q() {
    // 1 + 2^-11 + 2^-30 -> S 1 + 2^-11 (0x3F80_1000, IXC); -2.5 exact.
    let vn = dwords([0x3FF0_0200_0040_0000, 0xC004_0000_0000_0000]);
    let want = 0xC020_0000_3F80_1000_u64;

    let (v, fpsr) = vector(fcvtn(0, SD, 1, 0), vn, ONES, RN);
    assert_eq!(v, u128::from(want), "FCVTN zeroes the upper 64 bits");
    assert_eq!(fpsr, IXC);

    let (v, fpsr) = vector(fcvtn(1, SD, 1, 0), vn, KEEP, RN);
    assert_eq!(
        v,
        dwords([KEEP as u64, want]),
        "FCVTN2 keeps the low 64 bits"
    );
    assert_eq!(fpsr, IXC);

    // 1e300 overflows single (OFC, IXC); sNaN frac bit 50 -> frac[51:29] has
    // bit 21, quieted: 0x7FE0_0000 (IOC).
    let vn = dwords([0x7E37_E43C_8800_759C, 0x7FF4_0000_0000_0000]);
    let (v, fpsr) = vector(fcvtn(0, SD, 1, 0), vn, 0, RN);
    assert_eq!(v, u128::from(0x7FE0_0000_7F80_0000_u64));
    assert_eq!(fpsr, IOC | OFC | IXC);
}

// Issue #398: FCVTL/FCVTL2 had no decode and fell into the refused SIMD arm.
#[test]
fn fcvtl_4h_to_4s_widens_the_half_selected_by_q() {
    let low = halves([0x3C00, 0x0001, 0xC100, 0x7D01]);
    let high = halves([0x7BFF, 0x7C00, 0x8000, 0x3E00]);
    let vn = dwords([low, high]);

    // 1.0, 2^-24, -2.5, quieted sNaN (IOC).
    let (v, fpsr) = vector(fcvtl(0, HS, 1, 0), vn, ONES, RN);
    assert_eq!(
        v,
        words([0x3F80_0000, 0x3380_0000, 0xC020_0000, 0x7FE0_2000])
    );
    assert_eq!(fpsr, IOC);

    // 65504, infinity, -0.0, 1.5.
    let (v, fpsr) = vector(fcvtl(1, HS, 1, 0), vn, ONES, RN);
    assert_eq!(
        v,
        words([0x477F_E000, 0x7F80_0000, 0x8000_0000, 0x3FC0_0000])
    );
    assert_eq!(fpsr, 0);
}

// Issue #398: the 2S to 2D size of FCVTL was refused too.
#[test]
fn fcvtl_2s_to_2d_widens_the_half_selected_by_q() {
    // Low: 1.5, -2.5. High: the smallest S subnormal, an sNaN.
    let vn = words([0x3FC0_0000, 0xC020_0000, 0x0000_0001, 0x7F80_0001]);

    let (v, fpsr) = vector(fcvtl(0, SD, 1, 0), vn, ONES, RN);
    assert_eq!(v, dwords([0x3FF8_0000_0000_0000, 0xC004_0000_0000_0000]));
    assert_eq!(fpsr, 0);

    // 2^-149 is normal in double; the sNaN payload shifts up by 29 and is
    // quieted.
    let (v, fpsr) = vector(fcvtl(1, SD, 1, 0), vn, ONES, RN);
    assert_eq!(v, dwords([0x36A0_0000_0000_0000, 0x7FF8_0000_2000_0000]));
    assert_eq!(fpsr, IOC);

    // FZ flushes the subnormal source.
    let (v, fpsr) = vector(fcvtl(1, SD, 1, 0), vn, ONES, FZ);
    assert_eq!(v, dwords([0, 0x7FF8_0000_2000_0000]));
    assert_eq!(fpsr, IOC | IDC);
}

// Issue #398: with Vd == Vn a lane-by-lane implementation can overwrite a
// source lane before reading it.
#[test]
fn fcvtl_and_fcvtn2_read_the_source_before_writing_an_aliased_destination() {
    let low = halves([0x3C00, 0x4000, 0x4200, 0x4400]); // 1, 2, 3, 4
    let high = halves([0x4500, 0x4600, 0x4700, 0x4800]); // 5, 6, 7, 8
    let floats = |f: [f32; 4]| words(f.map(f32::to_bits));
    for (q, want) in [(0, [1.0, 2.0, 3.0, 4.0]), (1, [5.0, 6.0, 7.0, 8.0])] {
        let mut a = Aarch64ArchState::new();
        a.v[1] = dwords([low, high]);
        run(&mut a, fcvtl(q, HS, 1, 1));
        assert_eq!(a.v[1], floats(want), "fcvtl q={q}");
    }

    let mut a = Aarch64ArchState::new();
    a.v[1] = floats([1.0, 2.0, 3.0, 4.0]);
    let kept = a.v[1] as u64;
    run(&mut a, fcvtn(1, HS, 1, 1));
    assert_eq!(a.v[1], dwords([kept, low]), "fcvtn2 v1, v1");
}

// ── Neighbours ──────────────────────────────────────────────────────────────

/// Adding the H forms must not disturb the S<->D pair that already worked
/// (#398).
#[test]
fn fcvt_between_single_and_double_still_converts() {
    let (v, _) = convert(S, D, 0x3F80_0000, RN);
    assert_eq!(v, 0x3FF0_0000_0000_0000);
    // 0.1 in double rounds up to 0x3DCC_CCCD in single.
    let (v, _) = convert(D, S, 0x3FB9_9999_9999_999A, RN);
    assert_eq!(v, 0x3DCC_CCCD);
}

/// The unallocated scalar combinations next to the new ones stay UNDEFINED
/// (#398). `ptype` 01 / `opc` 10 is BFCVT and is not asserted here.
#[test]
fn unallocated_scalar_fcvt_combinations_stay_refused() {
    const P10: u32 = 0b10;
    for (ptype, opc) in [
        (S, S),
        (D, D),
        (H, H),
        (S, P10),
        (H, P10),
        (P10, S),
        (P10, D),
        (P10, P10),
        (P10, H),
    ] {
        let raw = fcvt(ptype, opc, 1, 0);
        let mut a = Aarch64ArchState::new();
        a.v[0] = ONES;
        a.v[1] = 0x3C00;
        let result = decode(raw, a.pc).map(|insn| execute(&insn, &mut a, &mut Mem, None));
        assert!(
            matches!(
                result,
                Err(_) | Ok(Err(HartException::IllegalInstruction { .. }))
            ),
            "ptype {ptype:02b} opc {opc:02b} ({raw:#010x}) was not refused"
        );
        assert_eq!(a.v[0], ONES, "{raw:#010x} wrote V0");
    }
}
