//! AdvSIMD floating-point multiply by element: FMLA, FMLS, FMUL and FMULX on
//! S and D lanes, vector and scalar (issue #410).
//!
//! The defect was possible because the decoder picked out only the by-element
//! rows that had been needed so far (the long multiplies, SDOT/UDOT and FCMLA)
//! and sent every other one, these floating-point rows among them, to a
//! catch-all that raises an illegal instruction.
//!
//! Expected values are derived from the Arm ARM pseudocode (`FPMul`,
//! `FPMulX`, `FPMulAdd`), never from the simulator. Encodings were checked
//! with `llvm-mc -triple=aarch64 -show-encoding`. Unless a name says otherwise
//! the operands are Vd = v0, Vn = v1 and Vm = v2.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::execute::execute;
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
    let insn =
        decode(raw, a.pc).unwrap_or_else(|e| panic!("{raw:#010x} was refused by decode: {e:?}"));
    execute(&insn, a, &mut Mem, None).unwrap_or_else(|e| panic!("{raw:#010x} was refused: {e:?}"));
}

// FPSR cumulative flags.
const IOC: u32 = 1 << 0;
const IDC: u32 = 1 << 7;

// FPCR.
const RN: u32 = 0;
const FZ: u32 = 1 << 24;
const DN: u32 = 1 << 25;

// `<op> v0.4s, v1.4s, v2.s[3]`. Clearing Q gives `.2s`.
const FMLA_4S: u32 = 0x4FA2_1820;
const FMLS_4S: u32 = 0x4FA2_5820;
const FMUL_4S: u32 = 0x4FA2_9820;
const FMULX_4S: u32 = 0x6FA2_9820;
// `<op> v0.2d, v1.2d, v2.d[1]`.
const FMLA_2D: u32 = 0x4FC2_1820;
const FMLS_2D: u32 = 0x4FC2_5820;
const FMUL_2D: u32 = 0x4FC2_9820;
const FMULX_2D: u32 = 0x6FC2_9820;
// `<op> s0, s1, v2.s[3]`.
const FMLA_S: u32 = 0x5FA2_1820;
const FMLS_S: u32 = 0x5FA2_5820;
const FMUL_S: u32 = 0x5FA2_9820;
const FMULX_S: u32 = 0x7FA2_9820;
// `<op> d0, d1, v2.d[1]`.
const FMLA_D: u32 = 0x5FC2_1820;
const FMLS_D: u32 = 0x5FC2_5820;
const FMUL_D: u32 = 0x5FC2_9820;
const FMULX_D: u32 = 0x7FC2_9820;

const L: u32 = 1 << 21;
const Q: u32 = 1 << 30;

/// What Vd holds before an instruction that must overwrite all of it.
const JUNK: u128 = 0xA5A5_A5A5_5A5A_5A5A_DEAD_BEEF_CAFE_F00D;

const INF: u32 = 0x7F80_0000;
const DNAN: u32 = 0x7FC0_0000;
const QNAN: u32 = 0x7FC0_1234;
const SNAN: u32 = 0x7F80_0001;
/// The smallest positive subnormal.
const SUB: u32 = 0x0000_0001;

/// Four S lanes, lane 0 first.
fn s4(x: [u32; 4]) -> u128 {
    x.iter()
        .rev()
        .fold(0, |acc, &l| (acc << 32) | u128::from(l))
}

/// Two D lanes, lane 0 first.
fn d2(x: [u64; 2]) -> u128 {
    (u128::from(x[1]) << 64) | u128::from(x[0])
}

fn fs(x: [f32; 4]) -> u128 {
    s4(x.map(f32::to_bits))
}

fn fd(x: [f64; 2]) -> u128 {
    d2(x.map(f64::to_bits))
}

fn one(x: f32) -> u32 {
    x.to_bits()
}

/// Run `raw` with V0 = `d`, V1 = `n`, V2 = `m`. Returns (V0, FPSR).
fn exec(raw: u32, d: u128, n: u128, m: u128, fpcr: u32) -> (u128, u32) {
    let mut a = Aarch64ArchState::new();
    a.fpcr = fpcr;
    a.v[0] = d;
    a.v[1] = n;
    a.v[2] = m;
    run(&mut a, raw);
    (a.v[0], a.fpsr)
}

#[track_caller]
fn check(raw: u32, d: u128, n: u128, m: u128, fpcr: u32, want: u128, flags: u32) {
    let (got, fpsr) = exec(raw, d, n, m, fpcr);
    assert_eq!(
        (got, fpsr),
        (want, flags),
        "{raw:#010x} n={n:#034x} m={m:#034x} FPCR {fpcr:#x}: got V0={got:#034x} \
         FPSR={fpsr:#x}, want {want:#034x} FPSR={flags:#x}"
    );
}

// ── Every row in every arrangement, on exact values ─────────────────────────

// Every Vm element differs, so a wrong index gives a wrong result. The indexed
// one is -0.5 (s[3], d[1]).
const DS: [f32; 4] = [1.0, 2.0, 3.0, 4.0];
const NS: [f32; 4] = [6.0, -2.0, 1.5, 8.0];
const MS: [f32; 4] = [10.0, 20.0, 30.0, -0.5];
const DD: [f64; 2] = [1.0, 2.0];
const ND: [f64; 2] = [6.0, -2.0];
const MD: [f64; 2] = [10.0, -0.5];

/// One test per row and arrangement, so that each refused form shows up by
/// name. FMUL and FMULX ignore Vd, which then holds junk.
macro_rules! row {
    ($name:ident, $raw:expr, s, $acc:expr, $want:expr) => {
        #[test]
        fn $name() {
            check($raw, $acc, fs(NS), fs(MS), RN, $want, 0);
        }
    };
    ($name:ident, $raw:expr, d, $acc:expr, $want:expr) => {
        #[test]
        fn $name() {
            check($raw, $acc, fd(ND), fd(MD), RN, $want, 0);
        }
    };
}

/// The low S lane of a scalar or the low half of a `.2s` result; all else zero.
fn low_s(x: f32) -> u128 {
    u128::from(x.to_bits())
}

fn low_2s(x: [f32; 2]) -> u128 {
    fs([x[0], x[1], 0.0, 0.0])
}

fn low_d(x: f64) -> u128 {
    u128::from(x.to_bits())
}

row!(
    fmla_by_element_4s_is_refused,
    FMLA_4S,
    s,
    fs(DS),
    fs([-2.0, 3.0, 2.25, 0.0])
);
row!(
    fmls_by_element_4s_is_refused,
    FMLS_4S,
    s,
    fs(DS),
    fs([4.0, 1.0, 3.75, 8.0])
);
row!(
    fmul_by_element_4s_is_refused,
    FMUL_4S,
    s,
    JUNK,
    fs([-3.0, 1.0, -0.75, -4.0])
);
row!(
    fmulx_by_element_4s_is_refused,
    FMULX_4S,
    s,
    JUNK,
    fs([-3.0, 1.0, -0.75, -4.0])
);

row!(
    fmla_by_element_2d_is_refused,
    FMLA_2D,
    d,
    fd(DD),
    fd([-2.0, 3.0])
);
row!(
    fmls_by_element_2d_is_refused,
    FMLS_2D,
    d,
    fd(DD),
    fd([4.0, 1.0])
);
row!(
    fmul_by_element_2d_is_refused,
    FMUL_2D,
    d,
    JUNK,
    fd([-3.0, 1.0])
);
row!(
    fmulx_by_element_2d_is_refused,
    FMULX_2D,
    d,
    JUNK,
    fd([-3.0, 1.0])
);

// `.2s` takes the index from all four S lanes of Vm and zeroes bits [127:64].
row!(
    fmla_by_element_2s_is_refused_or_keeps_the_upper_half,
    FMLA_4S & !Q,
    s,
    (JUNK & !u128::from(u64::MAX)) | low_2s([1.0, 2.0]),
    low_2s([-2.0, 3.0])
);
row!(
    fmls_by_element_2s_is_refused_or_keeps_the_upper_half,
    FMLS_4S & !Q,
    s,
    (JUNK & !u128::from(u64::MAX)) | low_2s([1.0, 2.0]),
    low_2s([4.0, 1.0])
);
row!(
    fmul_by_element_2s_is_refused_or_keeps_the_upper_half,
    FMUL_4S & !Q,
    s,
    JUNK,
    low_2s([-3.0, 1.0])
);
row!(
    fmulx_by_element_2s_is_refused_or_keeps_the_upper_half,
    FMULX_4S & !Q,
    s,
    JUNK,
    low_2s([-3.0, 1.0])
);

// The scalar forms compute lane 0 and zero the rest of Vd.
row!(
    scalar_fmla_s_by_element_is_refused_or_keeps_upper_lanes,
    FMLA_S,
    s,
    (JUNK & !u128::from(u32::MAX)) | low_s(1.0),
    low_s(-2.0)
);
row!(
    scalar_fmls_s_by_element_is_refused_or_keeps_upper_lanes,
    FMLS_S,
    s,
    (JUNK & !u128::from(u32::MAX)) | low_s(1.0),
    low_s(4.0)
);
row!(
    scalar_fmul_s_by_element_is_refused_or_keeps_upper_lanes,
    FMUL_S,
    s,
    JUNK,
    low_s(-3.0)
);
row!(
    scalar_fmulx_s_by_element_is_refused_or_keeps_upper_lanes,
    FMULX_S,
    s,
    JUNK,
    low_s(-3.0)
);
row!(
    scalar_fmla_d_by_element_is_refused_or_keeps_the_upper_half,
    FMLA_D,
    d,
    (JUNK & !u128::from(u64::MAX)) | low_d(1.0),
    low_d(-2.0)
);
row!(
    scalar_fmls_d_by_element_is_refused_or_keeps_the_upper_half,
    FMLS_D,
    d,
    (JUNK & !u128::from(u64::MAX)) | low_d(1.0),
    low_d(4.0)
);
row!(
    scalar_fmul_d_by_element_is_refused_or_keeps_the_upper_half,
    FMUL_D,
    d,
    JUNK,
    low_d(-3.0)
);
row!(
    scalar_fmulx_d_by_element_is_refused_or_keeps_the_upper_half,
    FMULX_D,
    d,
    JUNK,
    low_d(-3.0)
);

// ── Vm is M:Rm (encodings from the Alpine kernel) ───────────────────────────

#[test]
fn by_element_d_forms_lose_the_m_bit_of_vm() {
    let mut a = Aarch64ArchState::new();
    a.v[27] = fd([7.0, 5.0]);
    a.v[11] = fd([1000.0, 2000.0]); // Rm without M.
    a.v[9] = fd([3.0, 99.0]);
    a.v[19] = fd([3.0, 99.0]);
    a.v[29] = JUNK;
    a.v[13] = JUNK;
    run(&mut a, 0x7FDB_993D); // fmulx d29, d9, v27.d[1]
    assert_eq!(a.v[29], low_d(15.0));
    run(&mut a, 0x5FDB_926D); // fmul d13, d19, v27.d[0]
    assert_eq!(a.v[13], low_d(21.0));
}

#[test]
fn by_element_s_forms_lose_the_m_bit_of_vm() {
    let mut a = Aarch64ArchState::new();
    a.v[29] = fs([2.0, 3.0, 5.0, 7.0]);
    a.v[13] = fs([1000.0; 4]); // Rm without M.
    a.v[4] = fs([3.0, 99.0, 99.0, 99.0]);
    a.v[26] = fs([1.0, 9.0, 9.0, 9.0]);
    run(&mut a, 0x5F9D_189A); // fmla s26, s4, v29.s[2]
    assert_eq!(a.v[26], low_s(16.0));

    a.v[19] = fs([2.0, 3.0, 5.0, 7.0]);
    a.v[3] = fs([1000.0; 4]); // Rm without M.
    a.v[18] = fs([3.0, 99.0, 99.0, 99.0]);
    a.v[28] = fs([20.0, 9.0, 9.0, 9.0]);
    run(&mut a, 0x5F93_525C); // fmls s28, s18, v19.s[0]
    assert_eq!(a.v[28], low_s(14.0));
}

// ── Special values ──────────────────────────────────────────────────────────

const ZEROS: [u32; 4] = [0, 0x8000_0000, 0, 0x8000_0000];

#[test]
fn fmulx_by_element_of_zero_by_infinity_is_not_two() {
    let m = s4([0, 0, 0, INF]);
    let want = fs([2.0, -2.0, 2.0, -2.0]);
    check(FMULX_4S, JUNK, s4(ZEROS), m, RN, want, 0);
}

#[test]
fn fmul_by_element_of_zero_by_infinity_does_not_raise_invalid() {
    let m = s4([0, 0, 0, INF]);
    check(FMUL_4S, JUNK, s4(ZEROS), m, RN, s4([DNAN; 4]), IOC);
}

#[test]
fn fmla_by_element_rounds_twice_instead_of_once() {
    // (1 + 2^-12)^2 = 1 + 2^-11 + 2^-24. Rounding the product first drops the
    // 2^-24 (a tie, to even) and the sum would be zero.
    let x = 0x3F80_0800; // 1 + 2^-12
    let d = s4([0xBF80_1000; 4]); // -(1 + 2^-11)
    let m = s4([one(2.0), one(3.0), one(4.0), x]);
    check(FMLA_4S, d, s4([x; 4]), m, RN, s4([0x3380_0000; 4]), 0);
}

#[test]
fn fmls_by_element_does_not_negate_the_vn_operand() {
    // FPNeg applies to the Vn element, so a NaN there comes out sign-flipped.
    let n = s4([one(2.0), QNAN, one(2.0), one(2.0)]);
    let m = s4([one(7.0), one(8.0), one(9.0), one(3.0)]);
    let want = s4([one(-5.0), QNAN | 0x8000_0000, one(-5.0), one(-5.0)]);
    check(FMLS_4S, fs([1.0; 4]), n, m, RN, want, 0);
}

#[test]
fn signalling_nan_by_element_is_not_quieted_with_invalid_operation() {
    let n = s4([one(1.0), one(1.0), SNAN, one(1.0)]);
    let m = fs([10.0, 20.0, 30.0, 2.0]);
    let two = one(2.0);
    let want = s4([two, two, SNAN | 0x0040_0000, two]);
    check(FMUL_4S, JUNK, n, m, RN, want, IOC);
}

#[test]
fn by_element_ignores_fpcr_default_nan() {
    let n = s4([QNAN, SNAN, one(1.0), one(1.0)]);
    let m = fs([10.0, 20.0, 30.0, 2.0]);
    let want = s4([DNAN, DNAN, one(2.0), one(2.0)]);
    check(FMUL_4S, JUNK, n, m, DN, want, IOC);
}

#[test]
fn by_element_does_not_flush_subnormal_inputs_under_fz() {
    let m = fs([10.0, 20.0, 30.0, 2.0]);
    let n = s4([SUB, one(1.0), one(1.0), one(1.0)]);
    let two = one(2.0);
    check(FMUL_4S, JUNK, n, m, FZ, s4([0, two, two, two]), IDC);
    // The element itself is flushed too.
    let m = s4([one(10.0), one(20.0), one(30.0), SUB]);
    check(FMUL_4S, JUNK, fs([1.0; 4]), m, FZ, 0, IDC);
}

#[test]
fn fmla_by_element_reads_the_element_after_writing_vd() {
    // fmla v0.4s, v1.4s, v0.s[1]
    let n = fs([1.0, 10.0, 100.0, 1000.0]);
    let want = fs([3.0, 22.0, 203.0, 2004.0]);
    check(0x4FA0_1020, fs(DS), n, 0, RN, want, 0);
}

// ── Encodings that must stay refused ────────────────────────────────────────

#[track_caller]
fn refused(raw: u32) {
    let mut a = Aarch64ArchState::new();
    let Ok(insn) = decode(raw, a.pc) else {
        return;
    };
    assert!(
        execute(&insn, &mut a, &mut Mem, None).is_err(),
        "{raw:#010x} executed as {:?}",
        insn.opcode
    );
}

#[test]
fn half_precision_by_element_runs_as_single_or_double() {
    refused(0x4F32_1820); // fmla v0.8h, v1.8h, v2.h[7]
    refused(0x0F12_5020); // fmls v0.4h, v1.4h, v2.h[1]
    refused(0x4F32_9020); // fmul v0.8h, v1.8h, v2.h[3]
    refused(0x5F32_9020); // fmul h0, h1, v2.h[3]
    refused(0x7F32_9020); // fmulx h0, h1, v2.h[3]
}

#[test]
fn reserved_1d_by_element_arrangement_executes() {
    for raw in [FMLA_2D, FMLS_2D, FMUL_2D, FMULX_2D] {
        refused(raw & !Q);
    }
}

#[test]
fn d_by_element_with_l_set_executes() {
    for raw in [FMLA_2D, FMUL_2D, FMLA_D, FMULX_D] {
        refused(raw | L);
    }
}

#[test]
fn unallocated_size_01_by_element_executes() {
    for raw in [FMLA_4S, FMULX_4S, FMLA_S, FMUL_S] {
        refused((raw & !(0b11 << 22)) | (0b01 << 22));
    }
}

// ── Neighbouring by-element rows keep working ───────────────────────────────

#[test]
fn smlal_by_element_is_captured_by_the_fp_rows() {
    // smlal v0.4s, v1.4h, v2.h[3]
    let n = 0x0004_0003_FFFE_0001; // halfwords 1, -2, 3, 4
    let m = 0x0005_0000_0000_0000; // h[3] = 5
    let d = s4([1, 2, 3, 4]);
    let want = s4([6, (-8i32) as u32, 18, 24]);
    check(0x0F72_2020, d, n, m, RN, want, 0);
}

#[test]
fn sdot_by_element_is_captured_by_the_fp_rows() {
    // sdot v0.4s, v1.16b, v2.4b[3]
    let n = s4([0x0403_0201; 4]); // bytes 1, 2, 3, 4
    let m = s4([0, 0, 0, 0xFF01_0101]); // bytes 1, 1, 1, -1
    let d = s4([10, 20, 30, 40]);
    check(0x4FA2_E820, d, n, m, RN, s4([12, 22, 32, 42]), 0);
}

#[test]
fn fcmla_by_element_is_captured_by_the_fp_rows() {
    // fcmla v0.4s, v1.4s, v2.s[1], #0
    let n = fs([2.0, 100.0, 3.0, 100.0]);
    let m = fs([7.0, 7.0, 10.0, 20.0]);
    let want = fs([20.0, 40.0, 30.0, 60.0]);
    check(0x6F82_1820, 0, n, m, RN, want, 0);
}
