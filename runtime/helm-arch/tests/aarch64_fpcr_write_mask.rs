//! `MSR FPCR` must keep only the FPCR bits helm implements. Issue #185.

use helm_arch::aarch64::arch_state::Aarch64ArchState;
use helm_arch::aarch64::decode::decode;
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

fn run(a: &mut Aarch64ArchState, raw: u32) -> Result<(), HartException> {
    let insn = decode(raw, a.pc).expect("decode");
    helm_arch::aarch64::execute::execute(&insn, a, &mut NoMem, None).map(|_| ())
}

const MSR_FPCR_X0: u32 = 0xd51b_4400;
const MRS_X1_FPCR: u32 = 0xd53b_4401;
const FADD_D0_D1_D2: u32 = 0x1e62_2820;

/// AHP(26) | DN(25) | FZ(24) | RMode(23:22) | FZ16(19): the bits helm
/// implements (FZ16 since FEAT_FP16, #399).
const IMPLEMENTED: u64 = 0b1_1111 << 22 | 1 << 19;

fn write_then_read(val: u64) -> u64 {
    let mut a = Aarch64ArchState::new();
    a.pc = 0x1000;
    a.x[0] = val;
    run(&mut a, MSR_FPCR_X0).expect("msr");
    run(&mut a, MRS_X1_FPCR).expect("mrs");
    a.x[1]
}

/// helm has no FP exception trapping, so the trap-enable bits must be RAZ/WI.
/// Keeping them let a guest probe "set IOE, read back" and conclude trapping
/// exists, then never get a trap. Issue #185.
#[test]
fn fpcr_trap_enable_bits_read_as_zero_after_msr() {
    let trap_enables = 0x1f << 8 | 1 << 15; // IOE DZE OFE UFE IXE, IDE
    assert_eq!(write_then_read(trap_enables), 0);
    assert_eq!(write_then_read(u64::MAX), IMPLEMENTED);
}

/// The neighbouring correct case: the implemented bits must still round-trip.
#[test]
fn fpcr_implemented_bits_read_back_as_written() {
    for v in [
        1u64 << 26,
        1 << 25,
        1 << 24,
        0b11 << 22,
        1 << 19, // FZ16, #399
        IMPLEMENTED,
    ] {
        assert_eq!(write_then_read(v), v, "{v:#x}");
    }
}

/// Masking must not break RMode: 1.0 + 2^-60 rounds up under RP, stays 1.0
/// under RN.
#[test]
fn fp_op_after_fpcr_write_honours_rmode() {
    let fadd = |fpcr: u64| {
        let mut a = Aarch64ArchState::new();
        a.pc = 0x1000;
        a.x[0] = fpcr;
        run(&mut a, MSR_FPCR_X0).unwrap();
        a.v[1] = 1.0f64.to_bits() as u128;
        a.v[2] = (2f64.powi(-60)).to_bits() as u128;
        run(&mut a, FADD_D0_D1_D2).unwrap();
        a.v[0] as u64
    };
    assert_eq!(fadd(0), 1.0f64.to_bits());
    assert_eq!(fadd(0b01 << 22), 1.0f64.to_bits() + 1);
}
