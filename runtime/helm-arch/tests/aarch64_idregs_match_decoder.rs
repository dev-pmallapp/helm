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

/// (APA, API, GPA, GPI, APA3, GPA3): any non-zero field advertises PAuth.
fn advertises_pauth(a: &Aarch64ArchState) -> bool {
    [4, 8, 24, 28]
        .iter()
        .any(|&lo| field(a.id_aa64isar1_el1, lo) != 0)
        || [8, 12].iter().any(|&lo| field(a.id_aa64isar2_el1, lo) != 0)
}

/// Every model, and the reset state, advertised an IMPLEMENTATION DEFINED
/// pointer authentication whatever its architecture version, although
/// FEAT_PAuth arrives with Armv8.3. Issue #296.
#[test]
fn a_model_advertises_pauth_only_if_its_architecture_version_has_it() {
    assert!(
        !advertises_pauth(&Aarch64ArchState::new()),
        "the reset state is an A55-like v8.2 core"
    );
    for (name, _) in ArmCoreModel::list_models() {
        let m = ArmCoreModel::from_name(name).expect(name);
        let mut a = Aarch64ArchState::new();
        m.apply(&mut a);
        assert_eq!(
            advertises_pauth(&a),
            m.arch_version().v8_level() >= 3,
            "{name} ({})",
            m.arch_version()
        );
    }
}

/// On the default `virt.py` model (Cortex-A55, Armv8.2) PACIA is UNDEFINED
/// and PACIASP is a NOP; raising the version to v8.3 makes PACIA sign.
#[test]
fn on_an_armv8_2_core_pacia_is_undefined_and_paciasp_a_nop() {
    use helm_arch::aarch64::pauth::PacAlgorithm;
    use helm_arch::aarch64::ArmArchVersion;
    const PACIA_X0_X1: u32 = 0xDAC1_0020;
    const PACIASP: u32 = 0xD503_233F;
    let run = |a: &mut Aarch64ArchState, raw: u32| {
        let insn = decode(raw, a.pc).expect("decode");
        helm_arch::aarch64::execute::execute(&insn, a, &mut NoMem, None).expect("execute")
    };
    let core = |v: ArmArchVersion| {
        let mut a = Aarch64ArchState::new();
        ArmCoreModel::CortexA55
            .apply_with(&mut a, v, PacAlgorithm::Qarma5)
            .expect("version");
        a.current_el = 1;
        a.spsel = true;
        a.pc = 0x1000;
        a.vbar_el1 = 0x8000;
        a.sctlr_el1 |= 1 << 31; // EnIA
        a.tcr_el1 = 0x19 | (0x19 << 16);
        a.apia_key = [0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210];
        a.x[0] = 0x1234_5670;
        a.x[30] = 0x1234_5670;
        a
    };
    let mut a = core(ArmArchVersion::V8_2);
    assert!(!run(&mut a, PACIASP));
    assert_eq!(a.x[30], 0x1234_5670, "PACIASP is a NOP");
    assert!(run(&mut a, PACIA_X0_X1), "PACIA takes an exception");
    assert_eq!((a.pc, a.esr_el1 >> 26), (0x8200, 0x00), "UNDEFINED");
    assert_eq!(a.x[0], 0x1234_5670);

    let mut a = core(ArmArchVersion::V8_3);
    run(&mut a, PACIA_X0_X1);
    assert_ne!(a.x[0], 0x1234_5670, "PACIA signs at v8.3");
}

/// ID_AA64MMFR0_EL1 told the guest it could use 64KB pages (TGran64=0 means
/// "supported") and mixed-endian data accesses (BigEnd=1). The stage-1
/// walker never reads TCR.TG0/TG1 (it is 4KB-only) and nothing implements
/// SCTLR.EE/E0E, so a CONFIG_ARM64_64K_PAGES kernel was walked as 4KB and
/// got wrong translations. Until those features exist the fields must say
/// "not supported". Issue #359.
#[test]
fn mmfr0_does_not_claim_64k_granule_or_big_endian() {
    for (name, a) in all_states() {
        let r = a.id_aa64mmfr0_el1;
        assert_eq!(
            field(r, 24),
            0xF,
            "{name}: TGran64 must be 0xF (not supported)"
        );
        assert_eq!(field(r, 8), 0, "{name}: BigEnd must be 0 (no SCTLR.EE/E0E)");
        assert_eq!(field(r, 16), 0, "{name}: BigEndEL0 must be 0");
        // TGran64_2 is either 0 ("as stage 1") or 1 ("as TGran64"), never "supported".
        assert!(matches!(field(r, 36), 0 | 1), "{name}: TGran64_2");
    }
}

/// The neighbouring fields that were right must not move: 48-bit-or-less
/// PARange, 16-bit ASIDs, and 4KB/16KB granule claims. Issue #359.
#[test]
fn mmfr0_still_advertises_asid16_and_the_4k_granule() {
    for (name, a) in all_states() {
        let r = a.id_aa64mmfr0_el1;
        assert_eq!(field(r, 4), 2, "{name}: ASIDBits");
        assert_eq!(field(r, 28), 0, "{name}: TGran4 (4KB supported)");
        assert_eq!(field(r, 20), 0, "{name}: TGran16 (not supported)");
        assert!(matches!(field(r, 0), 4 | 5), "{name}: PARange");
    }
}

/// ID_AA64PFR0_EL1.CSV2 was forced to 2 (FEAT_CSV2_2) on every model, but
/// FEAT_CSV2_2 architecturally implies SCXTNUM_EL0/EL1/EL2 exist; none are
/// modelled, so Linux's per-task SCXTNUM_EL0 switch hit an unimplemented
/// sysreg. FEAT_CSV2 (=1) holds trivially for a non-speculative model and
/// promises no extra registers. Issue #362.
#[test]
fn no_model_advertises_csv2_2_without_scxtnum_registers() {
    for (name, a) in all_states() {
        assert_eq!(field(a.id_aa64pfr0_el1, 56), 1, "{name}: CSV2");
    }
}

/// The neighbouring claim that was right: CSV3=1 (no speculative data
/// loads) stays, and CSV2_frac stays 0 so CSV2=1 is not read as CSV2_1p1/2.
/// Issue #362.
#[test]
fn csv3_stays_advertised_and_csv2_frac_stays_clear() {
    for (name, a) in all_states() {
        assert_eq!(field(a.id_aa64pfr0_el1, 60), 1, "{name}: CSV3");
        assert_eq!(field(a.id_aa64pfr1_el1, 32), 0, "{name}: CSV2_frac");
    }
}

/// ID_AA64PFR1_EL1.BT was 1 (or the undefined 2) on five models, but BTI
/// executes as a NOP: there is no PSTATE.BTYPE, no SCTLR.BT0/BT1 and no
/// guarded-page check, so a guest's BTI self-checks passed trivially on a
/// feature that does not exist. Cleared until FEAT_BTI is implemented
/// (#386). Issue #360.
#[test]
fn no_model_advertises_bti_it_executes_as_a_nop() {
    for (name, a) in all_states() {
        assert_eq!(field(a.id_aa64pfr1_el1, 0), 0, "{name}: BT");
    }
}

/// The neighbouring field of the same register, pinned to its value on main:
/// SSBS (bits [7:4]) is 1 on exactly the five models that also had BT set,
/// and 0 elsewhere. Clearing BT must not take SSBS with it. Issue #360.
#[test]
fn clearing_bt_leaves_ssbs_as_it_was() {
    const SSBS_ONE: [&str; 5] = [
        "neoverse-n1",
        "cortex-a78",
        "cortex-x1",
        "cortex-a510",
        "cortex-a710",
    ];
    for (name, a) in all_states() {
        let want = u64::from(SSBS_ONE.contains(&name.as_str()));
        assert_eq!(field(a.id_aa64pfr1_el1, 4), want, "{name}: SSBS");
    }
}
