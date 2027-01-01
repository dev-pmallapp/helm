//! AdvSIMD SCVTF/UCVTF/FCVTZS/FCVTZU with `#fbits` on S and D lanes, vector
//! and scalar (issue #409).
//!
//! Each lane is the `FixedToFP` / `FPToFixed` of the general-register forms:
//! the integer rounds once as FPCR.RMode says and scaling by 2^-fbits is
//! exact; the float scales by 2^fbits, truncates and saturates. The FPSR flags
//! of all lanes accumulate.

use super::fp_nan::{F32, F64};
use super::fp_round::flush;
use super::helpers::{fp_to_int, int_to_fp};
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::insn::Instruction;

/// One `FixedToFP` lane: an esize-bit integer to S or D (`double`).
fn fixed_to_fp(fpcr: u32, x: u64, unsigned: bool, double: bool, fbits: i32) -> (u64, u32) {
    let src = match (unsigned, double) {
        (false, true) => i128::from(x as i64),
        (false, false) => i128::from(x as u32 as i32),
        (true, _) => i128::from(x),
    };
    let (int_bits, flags) = int_to_fp(fpcr, src, double);
    let res = if double {
        (f64::from_bits(int_bits) * 2f64.powi(-fbits)).to_bits()
    } else {
        let f = f32::from_bits(int_bits as u32);
        // Two scalings keep 2^-64 representable in f32.
        u64::from((f * 2f32.powi(-(fbits / 2)) * 2f32.powi(-(fbits - fbits / 2))).to_bits())
    };
    (res, flags)
}

/// One `FPToFixed` lane: S or D (`double`) to an integer of the same width,
/// rounding toward zero.
fn fp_to_fixed(fpcr: u32, x: u64, unsigned: bool, double: bool, fbits: i32) -> (u64, u32) {
    let (x, idc) = flush(fpcr, if double { F64 } else { F32 }, x);
    let value = if double {
        f64::from_bits(x)
    } else {
        f64::from(f32::from_bits(x as u32))
    };
    // Multiplying by 2^fbits only changes the exponent; overflow to infinity
    // saturates just as the true value would.
    let scaled = value * 2f64.powi(fbits);
    let (res, flags) = fp_to_int(scaled, scaled.trunc(), !unsigned, double);
    (res, flags | idc)
}

/// Execute one fixed-point conversion row.
pub(super) fn exec_fp_fixed_convert_simd(insn: &Instruction, a: &mut Aarch64ArchState) {
    let raw = insn.raw;
    let scalar = (raw >> 28) & 1 != 0;
    let unsigned = (raw >> 29) & 1 != 0;
    let to_fixed = (raw >> 11) & 0x1F == 0b11111;
    let double = (raw >> 22) & 1 != 0; // immh = 1xxx
    let esize: u32 = if double { 64 } else { 32 };
    let fbits = (2 * esize - ((raw >> 16) & 0x7F)) as i32; // immh:immb
    let lanes = match (scalar, insn.sf) {
        (true, _) => 1,
        (false, true) => 128 / esize,
        (false, false) => 64 / esize,
    };
    let mask = u128::from(u64::MAX >> (64 - esize));
    // Read before writing: Vd may be Vn.
    let vn = a.v[insn.rn as usize];
    let mut out = 0u128;
    let mut flags = 0;
    for i in 0..lanes {
        let x = ((vn >> (i * esize)) & mask) as u64;
        let (res, raised) = if to_fixed {
            fp_to_fixed(a.fpcr, x, unsigned, double, fbits)
        } else {
            fixed_to_fp(a.fpcr, x, unsigned, double, fbits)
        };
        out |= (u128::from(res) & mask) << (i * esize);
        flags |= raised;
    }
    a.v[insn.rd as usize] = out;
    a.fpsr |= flags;
}
