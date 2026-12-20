//! ID_AA64ISAR0/1_EL1 must advertise only what the interpreter executes.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
use helm_arch::aarch64::ArmCoreModel;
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

fn field(reg: u64, lo: u32) -> u64 {
    (reg >> lo) & 0xF
}

fn all_states() -> Vec<(String, Aarch64ArchState)> {
    let mut v = vec![("reset".to_string(), Aarch64ArchState::new())];
    for (name, _) in ArmCoreModel::list_models() {
        let mut a = Aarch64ArchState::new();
        ArmCoreModel::from_name(name).expect(name).apply(&mut a);
        v.push((name.to_string(), a));
    }
    v
}

/// The models advertised AES/SHA1/SHA2/RDM/SHA3/SM3/SM4 while the decoder
/// turns every one of those instructions into an illegal-instruction fault,
/// so Linux enabled in-kernel crypto and crashed on it. Issue #43.
#[test]
fn no_model_advertises_instruction_sets_the_interpreter_lacks() {
    for (name, a) in all_states() {
        let r = a.id_aa64isar0_el1;
        assert_eq!(field(r, 4), 0, "{name}: AES");
        assert_eq!(field(r, 8), 0, "{name}: SHA1");
        assert_eq!(field(r, 12), 0, "{name}: SHA2");
        assert_eq!(field(r, 28), 0, "{name}: RDM");
        assert_eq!(field(r, 32), 0, "{name}: SHA3");
        assert_eq!(field(r, 36), 0, "{name}: SM3");
        assert_eq!(field(r, 40), 0, "{name}: SM4");
    }
}

/// The neighbouring case that was right: CRC32 is implemented and must stay
/// advertised, and Atomic must not be the reserved value 1. Issue #43.
#[test]
fn every_model_still_advertises_crc32_and_a_legal_atomic_value() {
    for (name, a) in all_states() {
        let r = a.id_aa64isar0_el1;
        assert_eq!(field(r, 16), 1, "{name}: CRC32");
        assert!(matches!(field(r, 20), 0 | 2), "{name}: Atomic");
    }
}

/// FJCVTZS saturates through i64 and sets Z when the result is zero rather
/// than when the conversion is exact; FCADD/FCMLA raise illegal instruction.
/// JSCVT and FCMA must not be advertised. Issue #43.
#[test]
fn no_model_advertises_jscvt_or_fcma() {
    for (name, a) in all_states() {
        assert_eq!(field(a.id_aa64isar1_el1, 12), 0, "{name}: JSCVT");
        assert_eq!(field(a.id_aa64isar1_el1, 16), 0, "{name}: FCMA");
    }
}

/// Ties the registers to the decoder: each instruction behind a cleared
/// feature must fault, so the two cannot drift apart. Issue #43.
#[test]
fn instructions_behind_cleared_features_raise_illegal_instruction() {
    let cases = [
        ("aese", 0x4e28_4820u32),
        ("pmull", 0x0ee3_e3e0),
        ("sha1h", 0x5e28_0820),
        ("sha256h", 0x5e02_4020),
        ("sqrdmlah", 0x6e82_8420),
        ("fcadd", 0x6e82_e420),
        ("fcmla", 0x6e82_c420),
    ];
    for (name, raw) in cases {
        let mut a = Aarch64ArchState::new();
        a.pc = 0x1000;
        let insn = decode(raw, a.pc).expect("decode");
        let r = helm_arch::aarch64::execute::execute(&insn, &mut a, &mut NoMem, None);
        assert!(
            matches!(r, Err(HartException::IllegalInstruction { .. })),
            "{name} {raw:#010x}: {r:?}"
        );
    }
}
