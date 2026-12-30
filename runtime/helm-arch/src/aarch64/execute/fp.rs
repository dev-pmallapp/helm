//! AArch64 execute — fp group.
#![allow(unused_imports, unused_variables)]
use super::fp_exc::{FPSR_IOC, FPSR_IXC};
use super::fp_f16;
use super::helpers::*;
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::exception;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::{AccessType, HartException, MemFault, MemInterface};
#[allow(unused_imports)]
use helm_diag::{sim_stub, sim_warn};

#[allow(clippy::too_many_lines)]
pub fn exec_fp(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    mem: &mut impl MemInterface,
) -> Result<bool, HartException> {
    use Opcode::*;
    let pc_written = false;
    match insn.opcode {
        // ── Half precision (FEAT_FP16, issue #399) ───────────────────────────
        // These arms come first: the S/D helpers must never see ftype 3.
        // FMOV (register) and FCSEL mask with `fp_elem_mask` and need none.
        Fadd | Fsub | Fmul | Fdiv | Fnmul | Fmax | Fmin | Fmaxnm | Fminnm if insn.ftype == 3 => {
            fp_f16::exec_binary(a, insn);
        }
        Fsqrt | Fabs | Fneg if insn.ftype == 3 => fp_f16::exec_unary(a, insn),
        Frint if insn.ftype == 3 => fp_f16::exec_frint(a, insn),
        Fmadd | Fmsub | Fnmadd | Fnmsub if insn.ftype == 3 => fp_f16::exec_fused(a, insn),
        Fcmp | Fcmpe if insn.ftype == 3 => fp_f16::exec_cmp(a, insn),
        Fccmp | Fccmpe if insn.ftype == 3 => fp_f16::exec_ccmp(a, insn),
        FmovImm if insn.ftype == 3 => fp_f16::exec_mov_imm(a, insn),
        FmovGpr if insn.ftype == 3 => fp_f16::exec_mov_gpr(a, insn),
        ScvtfGpr | UcvtfGpr | ScvtfFixed | UcvtfFixed if insn.ftype == 3 => {
            fp_f16::exec_int_to_h(a, insn);
        }
        FcvtnsGpr | FcvtnuGpr | FcvtpsGpr | FcvtpuGpr | FcvtmsGpr | FcvtmuGpr | FcvtzsGpr
        | FcvtzuGpr | FcvtasGpr | FcvtauGpr | FcvtzsFixed | FcvtzuFixed
            if insn.ftype == 3 =>
        {
            fp_f16::exec_h_to_int(a, insn);
        }
        ScalarScvtf | ScalarUcvtf | ScalarFcvtzs | ScalarFcvtzu if insn.ftype == 3 => {
            fp_f16::exec_scalar_convert(a, insn);
        }

        // ── FP ───────────────────────────────────────────────────────────────
        FmovReg => {
            // FMOV between FP registers
            // The result is the element only: bits above it become zero.
            let src = a.v[insn.rn as usize];
            a.v[insn.rd as usize] = src & fp_elem_mask(insn.ftype);
        }
        FmovGpr => {
            // FMOV between GPR and FP register.
            // Direction: opcode bits[18:16] = 110 → FP to GPR, 111 → GPR to FP.
            let to_gpr = (insn.raw >> 16) & 7 == 0b110;
            if (insn.raw >> 19) & 3 == 0b01 {
                // rmode 01: FMOV Xd, Vn.D[1] / FMOV Vd.D[1], Xn. Writing the
                // upper half keeps the lower 64 bits (issue #48).
                if to_gpr {
                    a.write_x(insn.rd, (a.v[insn.rn as usize] >> 64) as u64);
                } else {
                    let lo = a.v[insn.rd as usize] & u64::MAX as u128;
                    a.v[insn.rd as usize] = lo | ((a.read_x(insn.rn) as u128) << 64);
                }
            } else if insn.sf {
                if to_gpr {
                    a.write_x(insn.rd, a.v[insn.rn as usize] as u64);
                } else {
                    a.v[insn.rd as usize] = a.read_x(insn.rn) as u128;
                }
            } else {
                if to_gpr {
                    a.write_w(insn.rd, a.v[insn.rn as usize] as u32);
                } else {
                    a.v[insn.rd as usize] = a.read_w(insn.rn) as u128;
                }
            }
        }
        FmovImm => {
            // 8-bit immediate to FP register
            let imm8 = insn.imm as u32;
            a.v[insn.rd as usize] = if insn.ftype == 1 {
                fp_imm8_to_f64(imm8).to_bits() as u128
            } else {
                fp_imm8_to_f32(imm8).to_bits() as u128
            };
        }
        Fadd | Fsub | Fmul | Fdiv | Fmax | Fmin | Fmaxnm | Fminnm => {
            exec_fp_binary(a, insn);
        }
        Fsqrt | Fabs | Fneg => {
            exec_fp_unary(a, insn);
        }
        Fcmp | Fcmpe => {
            exec_fcmp(a, insn);
        }
        Fcvt => {
            exec_fcvt(a, insn);
        }
        Frint => exec_frint(a, insn),
        ScvtfFixed | UcvtfFixed | FcvtzsFixed | FcvtzuFixed => exec_fp_fixed_convert(a, insn),
        FcvtzsGpr | FcvtzuGpr | ScvtfGpr | UcvtfGpr => {
            exec_fp_gpr_convert(a, insn);
        }
        Fmadd | Fmsub | Fnmadd | Fnmsub => {
            exec_fp_fused(a, insn);
        }
        ScalarScvtf | ScalarUcvtf | ScalarFcvtzs | ScalarFcvtzu => {
            exec_scalar_fp_int_convert(a, insn);
        }
        Fsel => {
            let val = if a.eval_cond(insn.cond) {
                a.v[insn.rn as usize]
            } else {
                a.v[insn.rm as usize]
            };
            a.v[insn.rd as usize] = val & fp_elem_mask(insn.ftype);
        }

        // ── CRC32 / CRC32C ──────────────────────────────────────────────
        Crc32 | Crc32c => {
            let crc_c = matches!(insn.opcode, Crc32c);
            let sz = insn.size; // 0=B, 1=H, 2=W, 3=X
            let mut crc = a.read_w(insn.rn);
            let data = if sz == 3 {
                a.read_x(insn.rm)
            } else {
                a.read_w(insn.rm) as u64
            };
            let nbytes = 1usize << sz;
            for i in 0..nbytes {
                let byte = ((data >> (i * 8)) & 0xFF) as u8;
                crc = if crc_c {
                    crc32c_byte(crc, byte)
                } else {
                    crc32_byte(crc, byte)
                };
            }
            a.write_w(insn.rd, crc);
        }

        // ── FP conditional compare ───────────────────────────────────────
        Fccmp | Fccmpe => {
            if a.eval_cond(insn.cond) {
                // Compares, and so may raise IOC, only when the condition
                // holds (issue #181).
                let n = a.v[insn.rn as usize] as u64;
                let m = a.v[insn.rm as usize] as u64;
                let mask = if insn.ftype == 1 {
                    u64::MAX
                } else {
                    u64::from(u32::MAX)
                };
                let signal = matches!(insn.opcode, Fccmpe);
                fp_compare_and_flag(a, insn.ftype, n & mask, m & mask, signal);
            } else {
                let nz = insn.nzcv_imm;
                a.set_nzcv(nz & 8 != 0, nz & 4 != 0, nz & 2 != 0, nz & 1 != 0);
            }
        }
        Fnmul => exec_fnmul(a, insn),

        // ── FJCVTZS (v8.3 JSCVT): float64 → JS ToInt32 ──────────────────
        Fjcvtzs => {
            // Arm ARM FPToFixedJS: truncate toward zero, take the integer
            // modulo 2^32 (no saturation). Z = 1 only when the input was
            // finite, the truncation exact, and the value an int32 that is
            // not -0.0; N = C = V = 0. IOC for a NaN, infinity or a value
            // outside int32, else IXC when inexact (issue #181).
            // FPUnpack: a subnormal is a zero under FPCR.FZ (issue #182).
            let d = fp_value(a, 1, insn.rn);
            let (result, z, flags) = if d.is_finite() {
                let t = d.trunc();
                // fmod by 2^32 is exact, so this wraps without rounding.
                let m = t % 4294967296.0;
                let w = (m as i64) as u32;
                let in_range = (-2147483648.0..=2147483647.0).contains(&t);
                let flags = if !in_range {
                    FPSR_IOC
                } else if t != d {
                    FPSR_IXC
                } else {
                    0
                };
                let exact = t == d && !(d == 0.0 && d.is_sign_negative());
                (w, exact && in_range, flags)
            } else {
                (0, false, FPSR_IOC)
            };
            a.write_w(insn.rd, result);
            a.nzcv = if z { 0x4000_0000 } else { 0 };
            a.fpsr |= flags;
        }

        // ── FP rounding-mode converts ────────────────────────────────────
        FcvtnsGpr | FcvtnuGpr | FcvtmsGpr | FcvtmuGpr | FcvtpsGpr | FcvtpuGpr | FcvtasGpr
        | FcvtauGpr => {
            // Round per opcode, then FPToFixed's saturation and flags: IOC for
            // NaN or out of range, IXC when inexact (issue #181). An S value
            // and its rounded integer are exact in f64.
            let signed = matches!(insn.opcode, FcvtnsGpr | FcvtmsGpr | FcvtpsGpr | FcvtasGpr);
            // FPUnpack: a subnormal is a zero under FPCR.FZ (issue #182).
            let x = fp_value(a, insn.ftype, insn.rn);
            let mode = match insn.opcode {
                FcvtnsGpr | FcvtnuGpr => 0, // nearest, ties to even
                FcvtmsGpr | FcvtmuGpr => 2, // toward -inf
                FcvtpsGpr | FcvtpuGpr => 1, // toward +inf
                _ => 4,                     // nearest, ties away
            };
            let (val, flags) = fp_to_int(x, round_f64(x, mode), signed, insn.sf);
            a.write_x(insn.rd, val);
            a.fpsr |= flags;
        }

        _ => return Err(illegal_instruction(insn)),
    }
    Ok(pc_written)
}

/// CRC32 (ISO 3309) one byte: reflected polynomial 0xEDB88320
fn crc32_byte(crc: u32, byte: u8) -> u32 {
    let mut c = crc ^ (byte as u32);
    for _ in 0..8 {
        c = if c & 1 != 0 {
            (c >> 1) ^ 0xEDB8_8320
        } else {
            c >> 1
        };
    }
    c
}

/// CRC32C (Castagnoli) one byte: reflected polynomial 0x82F63B78
fn crc32c_byte(crc: u32, byte: u8) -> u32 {
    let mut c = crc ^ (byte as u32);
    for _ in 0..8 {
        c = if c & 1 != 0 {
            (c >> 1) ^ 0x82F6_3B78
        } else {
            c >> 1
        };
    }
    c
}
