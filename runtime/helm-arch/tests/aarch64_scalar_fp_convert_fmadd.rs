//! Scalar AdvSIMD SCVTF/UCVTF/FCVTZS/FCVTZU and FP data-processing 3-source
//! (FMADD/FMSUB/FNMADD/FNMSUB). Issue #53.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::insn::Opcode;
use helm_core::{AccessType, HartException, MemFault, MemInterface};

struct NoMem;

impl MemInterface for NoMem {
    fn read(&mut self, addr: u64, _size: usize, _ty: AccessType) -> Result<u64, MemFault> {
        Err(MemFault::AccessFault { addr })
    }
    fn write(&mut self, addr: u64, _s: usize, _v: u64, _ty: AccessType) -> Result<(), MemFault> {
        Err(MemFault::AccessFault { addr })
    }
}

fn garbage(n: usize) -> u128 {
    0x1111_2222_3333_4444_5555_6666_7777_8888u128 ^ n as u128
}

fn state() -> Aarch64ArchState {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    for (n, v) in a.v.iter_mut().enumerate() {
        *v = garbage(n);
    }
    a
}

fn run(a: &mut Aarch64ArchState, raw: u32) -> Result<(), HartException> {
    let insn = decode(raw, a.pc).expect("decode");
    helm_arch::aarch64::execute::execute(&insn, a, &mut NoMem, None).map(|_| ())
}

/// Seed `vn` with `bits` in the low 64 bits and garbage above, run, return V[vd].
fn run_d(raw: u32, vn: usize, vd: usize, bits: u64) -> u128 {
    let mut a = state();
    a.v[vn] = (garbage(vn) << 64) | bits as u128;
    run(&mut a, raw).expect("execute");
    a.v[vd]
}

/// Seed `vn` with `bits` in the low 32 bits and garbage above, run, return V[vd].
fn run_s(raw: u32, vn: usize, vd: usize, bits: u32) -> u128 {
    let mut a = state();
    a.v[vn] = (garbage(vn) << 32) | bits as u128;
    run(&mut a, raw).expect("execute");
    a.v[vd]
}

fn assert_illegal_and_v_unchanged(raw: u32) {
    let mut a = state();
    let before = a.v;
    let err = run(&mut a, raw).unwrap_err();
    assert!(
        matches!(err, HartException::IllegalInstruction { .. }),
        "{raw:#010x}: {err:?}"
    );
    assert_eq!(a.v, before, "{raw:#010x} modified a V register");
}

// ── SCVTF / UCVTF ────────────────────────────────────────────────────────

/// Scalar SCVTF (vector, integer) raised IllegalInstruction since #42 made
/// the unrecognised scalar AdvSIMD space illegal; no arm decoded it. Issue #53.
#[test]
fn scalar_scvtf_d_converts_signed_integer_and_clears_upper_bits() {
    assert_eq!(
        run_d(0x5e61_d820, 1, 0, (-3i64) as u64),
        (-3.0f64).to_bits() as u128
    );
}

/// The exact encoding the L4Re Ned loader hits (`scvtf d30, d30`). Issue #53.
#[test]
fn ned_scvtf_d30_d30_converts_in_place() {
    assert_eq!(run_d(0x5e61_dbde, 30, 30, 5), 5.0f64.to_bits() as u128);
}

/// Integer to double rounds to nearest even, not truncation. Issue #53.
#[test]
fn scalar_scvtf_d_rounds_to_nearest_even() {
    assert_eq!(
        run_d(0x5e61_d820, 1, 0, (1u64 << 53) + 1),
        9007199254740992.0f64.to_bits() as u128
    );
}

/// The S form reads only the low 32 bits of Vn, however much garbage is above.
/// Issue #53.
#[test]
fn scalar_scvtf_s_ignores_upper_bits_of_source() {
    assert_eq!(
        run_s(0x5e21_d820, 1, 0, (-7i32) as u32),
        (-7.0f32).to_bits() as u128
    );
}

/// Scalar UCVTF treats the source as unsigned. Issue #53.
#[test]
fn scalar_ucvtf_treats_source_as_unsigned() {
    assert_eq!(
        run_d(0x7e61_d820, 1, 0, u64::MAX),
        (u64::MAX as f64).to_bits() as u128
    );
    assert_eq!(
        run_s(0x7e21_d820, 1, 0, 0xFFFF_FFFF),
        4294967296.0f32.to_bits() as u128
    );
}

// ── FCVTZS / FCVTZU ──────────────────────────────────────────────────────

/// Scalar FCVTZS (vector, integer) raised IllegalInstruction (and before #42
/// ran as ADDP). Truncates toward zero. Issue #53.
#[test]
fn scalar_fcvtzs_d_truncates_toward_zero() {
    assert_eq!(
        run_d(0x5ee1_b820, 1, 0, (-2.75f64).to_bits()),
        (-2i64) as u64 as u128
    );
}

/// FCVTZS saturates on overflow and maps NaN to zero. Issue #53.
#[test]
fn scalar_fcvtzs_d_saturates_and_maps_nan_to_zero() {
    assert_eq!(
        run_d(0x5ee1_b820, 1, 0, 1e300f64.to_bits()),
        i64::MAX as u128
    );
    assert_eq!(run_d(0x5ee1_b820, 1, 0, f64::NAN.to_bits()), 0);
}

/// The exact encoding the L4Re Ned loader hits (`fcvtzs d31, d31`). Issue #53.
#[test]
fn ned_fcvtzs_d31_d31_converts_in_place() {
    assert_eq!(run_d(0x5ee1_bbff, 31, 31, 7.9f64.to_bits()), 7);
}

/// The S form writes a 32-bit result with the upper 96 bits cleared. Issue #53.
#[test]
fn scalar_fcvtzs_s_writes_32_bit_result_and_clears_upper_bits() {
    assert_eq!(
        run_s(0x5ea1_b820, 1, 0, (-2.75f32).to_bits()),
        (-2i32) as u32 as u128
    );
}

/// FCVTZU clamps negatives to zero and saturates high. Issue #53.
#[test]
fn scalar_fcvtzu_clamps_negative_and_saturates() {
    assert_eq!(run_d(0x7ee1_b820, 1, 0, (-1.0f64).to_bits()), 0);
    assert_eq!(
        run_d(0x7ee1_b820, 1, 0, 1e300f64.to_bits()),
        u64::MAX as u128
    );
    assert_eq!(run_s(0x7ea1_b820, 1, 0, 3.9f32.to_bits()), 3);
}

// ── FMADD family ─────────────────────────────────────────────────────────

fn run_fused_d(raw: u32, rn: f64, rm: f64, ra: f64) -> u128 {
    let mut a = state();
    a.v[1] = (garbage(1) << 64) | rn.to_bits() as u128;
    a.v[2] = (garbage(2) << 64) | rm.to_bits() as u128;
    a.v[3] = (garbage(3) << 64) | ra.to_bits() as u128;
    run(&mut a, raw).expect("execute");
    a.v[0]
}

fn run_fused_s(raw: u32, rn: f32, rm: f32, ra: f32) -> u128 {
    let mut a = state();
    a.v[1] = (garbage(1) << 32) | rn.to_bits() as u128;
    a.v[2] = (garbage(2) << 32) | rm.to_bits() as u128;
    a.v[3] = (garbage(3) << 32) | ra.to_bits() as u128;
    run(&mut a, raw).expect("execute");
    a.v[0]
}

/// FP 3-source (bits 28:24 = 11111) had no decode arm and fell into the vector
/// groups as SimdOther, so FMADD raised IllegalInstruction. Issue #53.
#[test]
fn fmadd_d_decodes_and_executes() {
    assert_eq!(decode(0x1f42_0c20, 0).unwrap().opcode, Opcode::Fmadd);
    assert_eq!(
        run_fused_d(0x1f42_0c20, 2.0, 3.0, 1.0),
        7.0f64.to_bits() as u128
    );
}

/// exec_fp_fused computed `rn * rm + ra`, rounding twice, so the tiny residue
/// was lost. FMADD rounds once. Issue #53.
#[test]
fn fmadd_d_is_fused_with_a_single_rounding() {
    let e = 2f64.powi(-30);
    assert_eq!(
        run_fused_d(0x1f42_0c20, 1.0 + e, 1.0 - e, -1.0),
        (-(2f64.powi(-60))).to_bits() as u128
    );
}

/// exec_fp_fused did nothing at all for ftype 0 (single precision), leaving
/// Vd untouched. The S form must also be fused. Issue #53.
#[test]
fn fmadd_s_is_fused_with_a_single_rounding() {
    let e = 2f32.powi(-14);
    assert_eq!(
        run_fused_s(0x1f02_0c20, 1.0 + e, 1.0 - e, -1.0),
        (-(2f32.powi(-28))).to_bits() as u128
    );
}

/// Sign handling of the four variants, D and S, with rn=2 rm=3 ra=1.
/// Issue #53.
#[test]
fn fused_family_signs_d_and_s() {
    let d = [
        (0x1f42_0c20u32, 7.0f64),
        (0x1f42_8c20, -5.0),
        (0x1f62_0c20, -7.0),
        (0x1f62_8c20, 5.0),
    ];
    for (raw, want) in d {
        assert_eq!(
            run_fused_d(raw, 2.0, 3.0, 1.0),
            want.to_bits() as u128,
            "{raw:#010x}"
        );
    }
    let s = [
        (0x1f02_0c20u32, 7.0f32),
        (0x1f02_8c20, -5.0),
        (0x1f22_0c20, -7.0),
        (0x1f22_8c20, 5.0),
    ];
    for (raw, want) in s {
        assert_eq!(
            run_fused_s(raw, 2.0, 3.0, 1.0),
            want.to_bits() as u128,
            "{raw:#010x}"
        );
    }
}

/// The exact encoding the L4Re Ned loader hits (`fmadd d0, d0, d30, d31`).
/// Issue #53.
#[test]
fn ned_fmadd_d0_d0_d30_d31_computes_multiply_add() {
    let mut a = state();
    a.v[0] = 4.0f64.to_bits() as u128;
    a.v[30] = 2.5f64.to_bits() as u128;
    a.v[31] = 0.5f64.to_bits() as u128;
    run(&mut a, 0x1f5e_7c00).expect("execute");
    assert_eq!(a.v[0], 10.5f64.to_bits() as u128);
}

// ── Neighbours that must not change ──────────────────────────────────────

/// Half-precision FMADD was illegal (issue #53) until FEAT_FP16 (#399); its
/// results are covered by `aarch64_fp16_scalar.rs`.
#[test]
fn fmadd_half_precision_decodes_as_fmadd() {
    assert_eq!(decode(0x1fc2_0c20, 0x1000).unwrap().opcode, Opcode::Fmadd);
}

/// ftype=10 is unallocated in FP 3-source. Issue #53.
#[test]
fn fmadd_ftype_10_stays_illegal() {
    assert_illegal_and_v_unchanged(0x1f82_0c20);
}

/// Fixed-point scalar SCVTF (`scvtf d0, d1, #3`) was out of scope for issue
/// #53 and stayed illegal until issue #409.
#[test]
fn scalar_scvtf_fixed_point_converts_and_clears_upper_bits() {
    assert_eq!(
        run_d(0x5f7d_e420, 1, 0, (-24i64) as u64),
        (-3.0f64).to_bits() as u128
    );
}

/// The GPR conversions and ordinary FP arithmetic keep their decoding.
/// Issue #53.
#[test]
fn gpr_conversions_and_fadd_keep_their_decoding() {
    let op = |raw| decode(raw, 0x1000).unwrap().opcode;
    assert_eq!(op(0x9e62_0020), Opcode::ScvtfGpr);
    assert_eq!(op(0x1e78_0020), Opcode::FcvtzsGpr);
    assert_eq!(op(0x1e62_2820), Opcode::Fadd);
}
