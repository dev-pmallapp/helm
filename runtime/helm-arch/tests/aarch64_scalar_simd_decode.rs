//! Scalar AdvSIMD / SHA encodings must not be decoded as scalar FP.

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

fn opcode(raw: u32) -> Opcode {
    decode(raw, 0x1000).expect("decode").opcode
}

/// The scalar AdvSIMD integer forms the interpreter implements (D registers).
fn is_scalar_integer_simd(op: Opcode) -> bool {
    use Opcode::*;
    matches!(
        op,
        SimdAdd
            | SimdSub
            | SimdMul
            | SimdCmtst
            | SimdCmeq
            | SimdCmgt
            | SimdCmhi
            | SimdCmge
            | SimdCmhs
            | SimdCmgt0
            | SimdCmeq0
            | SimdCmlt0
            | SimdCmge0
            | SimdCmle0
            | SimdAbs
            | SimdNeg
            | ScalarAddp
            | ScalarScvtf
            | ScalarUcvtf
            | ScalarFcvtzs
            | ScalarFcvtzu
            | ScalarFabd
            | ScalarUqsub
            | SimdDupScalar
            | SimdOther
    )
}

/// Bits 31:30 = 01 with bits 28:24 = 11110 is scalar AdvSIMD or SHA1/SHA256,
/// never scalar FP (which has bits 31:29 = x00). The decoder fell back to
/// `decode_fp_data` for anything it did not recognise, so unknown encodings in
/// this space executed as Fcvt/Fadd/ScalarAddp. Issue #42.
#[test]
fn scalar_simd_space_is_never_decoded_as_scalar_fp() {
    for u in 0..2u32 {
        for rest in 0..(1u32 << 14) {
            // bits 23:10 swept; bits 9:0 vary over a few rn/rd values
            for lo in [0x020u32, 0x3e1, 0x0a7] {
                let raw = (0b01 << 30) | (u << 29) | (0b11110 << 24) | (rest << 10) | lo;
                let op = opcode(raw);
                assert!(
                    is_scalar_integer_simd(op),
                    "{raw:#010x} decoded as {op:?}, which is not a scalar AdvSIMD form"
                );
            }
        }
    }
}

/// Same sweep with bit 29 set and bit 30 clear is not scalar FP either.
/// Issue #42.
#[test]
fn bit29_set_in_scalar_fp_group_is_never_decoded_as_scalar_fp() {
    for rest in 0..(1u32 << 14) {
        let raw = (0b001 << 29) | (0b11110 << 24) | (rest << 10) | 0x020;
        let op = opcode(raw);
        assert_eq!(op, Opcode::SimdOther, "{raw:#010x} decoded as {op:?}");
    }
}

fn assert_illegal_and_v_unchanged(raw: u32) {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    for (n, v) in a.v.iter_mut().enumerate() {
        *v = 0x1111_2222_3333_4444_5555_6666_7777_8888u128 ^ n as u128;
    }
    let before = a.v;
    let insn = decode(raw, a.pc).expect("decode");
    let err = helm_arch::aarch64::execute::execute(&insn, &mut a, &mut NoMem, None).unwrap_err();
    assert!(
        matches!(err, HartException::IllegalInstruction { .. }),
        "{raw:#010x}: {err:?}"
    );
    assert_eq!(a.v, before, "{raw:#010x} modified a V register");
}

/// SHA256H ran as Fcvt. Issue #42.
#[test]
fn sha256h_raises_illegal_instruction_instead_of_running_as_fcvt() {
    assert_illegal_and_v_unchanged(0x5e02_4020);
}

/// SHA256SU0 ran as Fadd. Issue #42.
#[test]
fn sha256su0_raises_illegal_instruction_instead_of_running_as_fadd() {
    assert_illegal_and_v_unchanged(0x5e28_2820);
}

/// Scalar SCVTF (vector form, D) ran as the FP-to-FP Fcvt fallback (#42),
/// then raised IllegalInstruction until it was implemented. It must convert
/// the integer, not be a no-op Fcvt. Issues #42, #53.
#[test]
fn scalar_simd_scvtf_converts_instead_of_running_as_fcvt() {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    a.v[1] = 6u128;
    let insn = decode(0x5e61_d820, a.pc).expect("decode");
    assert_eq!(insn.opcode, Opcode::ScalarScvtf);
    helm_arch::aarch64::execute::execute(&insn, &mut a, &mut NoMem, None).expect("execute");
    assert_eq!(a.v[0], 6.0f64.to_bits() as u128);
}

/// Scalar FCVTZS (vector form, D) matched the ScalarAddp bits[15:10] test
/// and summed the two lanes (#42). It must convert lane 0 only. Issues #42,
/// #53.
#[test]
fn scalar_simd_fcvtzs_converts_instead_of_running_as_addp() {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    a.v[1] = (100u128 << 64) | 2.5f64.to_bits() as u128;
    let insn = decode(0x5ee1_b820, a.pc).expect("decode");
    assert_eq!(insn.opcode, Opcode::ScalarFcvtzs);
    helm_arch::aarch64::execute::execute(&insn, &mut a, &mut NoMem, None).expect("execute");
    assert_eq!(a.v[0], 2);
}

/// ADDP must match only its exact encoding; neighbours with other
/// bits 21:16 are not ADDP. Issue #42.
#[test]
fn addp_matches_only_its_exact_encoding() {
    assert_eq!(opcode(0x5ef1_b820), Opcode::ScalarAddp);
    assert_ne!(opcode(0x5ee1_b820), Opcode::ScalarAddp);
    assert_ne!(opcode(0x5ef0_b820), Opcode::ScalarAddp);
    assert_ne!(opcode(0x5ef1_b420), Opcode::ScalarAddp);
}

/// Two-register-misc forms need bits 20:17 = 0000; other values are not
/// CMGT/CMEQ/ABS/NEG. Issue #42.
#[test]
fn scalar_two_reg_misc_requires_zero_bits_20_17() {
    assert_eq!(opcode(0x5ee0_b820), Opcode::SimdAbs);
    assert_eq!(opcode(0x5ee2_b820), Opcode::SimdOther);
    assert_eq!(
        opcode(0x5ee1_b820 & !(1 << 16) | (1 << 17)),
        Opcode::SimdOther
    );
    assert_eq!(opcode(0x5ee0_8820 | (1 << 18)), Opcode::SimdOther);
}

// ── The other direction: what worked must keep working ────────────────────

#[test]
fn scalar_fp_forms_still_decode_as_scalar_fp() {
    assert_eq!(opcode(0x1e62_2820), Opcode::Fadd); // fadd d0, d1, d2
    assert_eq!(opcode(0x1e22_c020), Opcode::Fcvt); // fcvt d0, s1
    assert_eq!(opcode(0x9e67_0020), Opcode::FmovGpr); // fmov d0, x1
    assert_eq!(opcode(0x9e62_0020), Opcode::ScvtfGpr); // scvtf d0, x1
    assert_eq!(opcode(0x1e61_2000), Opcode::Fcmp); // fcmp d0, d1
    assert_eq!(opcode(0x1e6e_1000), Opcode::FmovImm); // fmov d0, #1.0
    assert_eq!(opcode(0x1e61_c020), Opcode::Fsqrt); // fsqrt d0, d1
    assert_eq!(opcode(0x1e62_0c20), Opcode::Fsel); // fcsel d0, d1, d2, eq
}

#[test]
fn scalar_integer_simd_forms_still_decode() {
    let cases = [
        (0x5ee2_8420, Opcode::SimdAdd),
        (0x7ee2_8420, Opcode::SimdSub),
        (0x7ee2_8c20, Opcode::SimdCmeq),
        (0x5ee2_3420, Opcode::SimdCmgt),
        (0x5ee2_3c20, Opcode::SimdCmge),
        (0x7ee2_3420, Opcode::SimdCmhi),
        (0x7ee2_3c20, Opcode::SimdCmhs),
        (0x5ee2_8c20, Opcode::SimdCmtst),
        (0x5ee0_8820, Opcode::SimdCmgt0),
        (0x5ee0_9820, Opcode::SimdCmeq0),
        (0x5ee0_a820, Opcode::SimdCmlt0),
        (0x7ee0_8820, Opcode::SimdCmge0),
        (0x7ee0_9820, Opcode::SimdCmle0),
        (0x5ee0_b820, Opcode::SimdAbs),
        (0x7ee0_b820, Opcode::SimdNeg),
        (0x5ef1_b820, Opcode::ScalarAddp),
    ];
    for (raw, op) in cases {
        assert_eq!(opcode(raw), op, "{raw:#010x}");
    }
}
