//! AArch64 execute — simd group.
#![allow(unused_imports, unused_variables)]
use super::helpers::*;
use super::{simd_fp3, simd_fp_fixed, simd_long, simd_misc};
use crate::aarch64::arch_state::Aarch64ArchState;
use crate::aarch64::exception;
use crate::aarch64::insn::{Instruction, Opcode};
use helm_core::{AccessType, HartException, MemFault, MemInterface};
#[allow(unused_imports)]
use helm_diag::{sim_stub, sim_warn};

fn dup32_to_64(imm: u32) -> u64 {
    let x = imm as u64;
    x | (x << 32)
}

fn expand_asimd_modified_imm(imm8: u32, cmode: u32, op: bool) -> u64 {
    // AdvSIMDExpandImm pseudocode adapted from QEMU's asimd_imm_const().
    let mut imm = imm8;
    match cmode {
        0 | 1 => {}
        2 | 3 => imm <<= 8,
        4 | 5 => imm <<= 16,
        6 | 7 => imm <<= 24,
        8 | 9 => imm |= imm << 16,
        10 | 11 => imm = (imm << 8) | (imm << 24),
        12 => imm = (imm << 8) | 0xFF,
        13 => imm = (imm << 16) | 0xFFFF,
        14 => {
            if op {
                let mut imm64 = 0u64;
                for n in 0..8 {
                    if (imm & (1 << n)) != 0 {
                        imm64 |= 0xFFu64 << (n * 8);
                    }
                }
                return imm64;
            }
            imm |= (imm << 8) | (imm << 16) | (imm << 24);
        }
        15 => {
            if op {
                let mut imm64 = ((imm & 0x3F) as u64) << 48;
                if (imm & 0x80) != 0 {
                    imm64 |= 0x8000_0000_0000_0000;
                }
                if (imm & 0x40) != 0 {
                    imm64 |= 0x3FC0_0000_0000_0000;
                } else {
                    imm64 |= 0x4000_0000_0000_0000;
                }
                return imm64;
            }
            imm = ((imm & 0x80) << 24)
                | ((imm & 0x3F) << 19)
                | if (imm & 0x40) != 0 {
                    0x1F << 25
                } else {
                    1 << 30
                };
        }
        _ => unreachable!(),
    }

    if op {
        imm = !imm;
    }

    dup32_to_64(imm)
}

/// AdvSIMD load/store structure (LD1-LD4, ST1-ST4, LDnR; multiple, lane and
/// replicate forms). `insn.imm` layout is documented on `decode_ldst_simd_struct`.
fn exec_simd_struct(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    mem: &mut impl MemInterface,
) -> Result<(), HartException> {
    let imm = insn.imm;
    let index = (imm & 0xF) as u32;
    let esize_log2 = ((imm >> 4) & 0xF) as u32;
    let selem = ((imm >> 8) & 0xF) as usize;
    let rpt = ((imm >> 12) & 0xF) as usize;
    let multiple = imm & (1 << 16) != 0;
    let post_index = imm & (1 << 17) != 0;
    let replicate = imm & (1 << 18) != 0;
    let is_load = matches!(
        insn.opcode,
        Opcode::SimdLd1 | Opcode::SimdLd2 | Opcode::SimdLd3 | Opcode::SimdLd4 | Opcode::SimdLd1r
    );
    let ebytes = 1u64 << esize_log2;
    let ebits = (ebytes * 8) as u32;
    let emask: u128 = (1u128 << ebits) - 1;
    let datasize: u64 = if insn.sf { 16 } else { 8 };
    let rt = insn.rd as usize;
    let base = a.read_xsp(insn.rn);

    let load = |mem: &mut dyn MemInterface, addr: u64| -> Result<u128, HartException> {
        mem.read(addr, ebytes as usize, AccessType::Load)
            .map(u128::from)
            .map_err(|_| HartException::LoadAccessFault { addr })
    };

    let transferred: u64 = if multiple {
        let elements = datasize / ebytes;
        let mut offs = 0u64;
        if is_load && !insn.sf {
            for r in 0..rpt {
                for s in 0..selem {
                    a.v[(rt + r + s) % 32] = 0;
                }
            }
        }
        for r in 0..rpt {
            for e in 0..elements {
                for s in 0..selem {
                    let tt = (rt + r + s) % 32;
                    let shift = (e * ebits as u64) as u32;
                    let addr = base.wrapping_add(offs);
                    if is_load {
                        let val = load(mem, addr)?;
                        a.v[tt] = (a.v[tt] & !(emask << shift)) | (val << shift);
                    } else {
                        let val = ((a.v[tt] >> shift) & emask) as u64;
                        mem.write(addr, ebytes as usize, val, AccessType::Store)
                            .map_err(|_| HartException::StoreAccessFault { addr })?;
                    }
                    offs += ebytes;
                }
            }
        }
        datasize * selem as u64 * rpt as u64
    } else {
        for s in 0..selem {
            let tt = (rt + s) % 32;
            let addr = base.wrapping_add(s as u64 * ebytes);
            if replicate {
                let val = load(mem, addr)?;
                let mut v = 0u128;
                for e in 0..(datasize / ebytes) {
                    v |= val << (e * ebits as u64);
                }
                a.v[tt] = v;
            } else {
                let shift = index * ebits;
                if is_load {
                    let val = load(mem, addr)?;
                    a.v[tt] = (a.v[tt] & !(emask << shift)) | (val << shift);
                } else {
                    let val = ((a.v[tt] >> shift) & emask) as u64;
                    mem.write(addr, ebytes as usize, val, AccessType::Store)
                        .map_err(|_| HartException::StoreAccessFault { addr })?;
                }
            }
        }
        selem as u64 * ebytes
    };

    if post_index {
        // Rm == 31 means "immediate": the number of bytes transferred.
        let step = if insn.rm == 31 {
            transferred
        } else {
            a.read_x(insn.rm)
        };
        a.write_xsp(insn.rn, base.wrapping_add(step));
    }
    Ok(())
}

/// All-ones mask for a lane of `bits` bits (`bits` is always 8..=64 here).
#[inline]
fn lane_mask(bits: u32) -> u128 {
    (1u128 << bits) - 1
}

/// Sign-extend the low `ebits` bits of a lane value.
fn sext_lane(v: u128, ebits: u32) -> i64 {
    ((v as u64) << (64 - ebits)) as i64 >> (64 - ebits)
}

/// Lane-wise vector/scalar compare writing all-ones or all-zeros per lane
/// (CMEQ/CMGT/CMGE/CMHI/CMHS, register forms). The predicate gets the two
/// zero-extended lane values and the lane width. The scalar `D` forms arrive
/// as `sf == false, size == 3` and are one 64-bit lane (#46).
fn simd_cmp_lanes(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    pred: impl Fn(u128, u128, u32) -> bool,
) -> Result<(), HartException> {
    // The vector `.1D` arrangement (size 11, Q 0) is unallocated; the scalar
    // encoding (bits[28:24] == 0b11110) shares sf == false and is fine.
    let scalar = (insn.raw >> 24) & 0x1F == 0b11110;
    if !scalar && insn.size == 3 && !insn.sf {
        return Err(HartException::IllegalInstruction {
            pc: a.pc,
            raw: insn.raw,
        });
    }
    let vn = a.v[insn.rn as usize];
    let vm = a.v[insn.rm as usize];
    let ebits = 8u32 << insn.size;
    let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
    let emask = lane_mask(ebits);
    let mut result = 0u128;
    for lane in 0..lanes {
        let shift = lane * ebits;
        if pred((vn >> shift) & emask, (vm >> shift) & emask, ebits) {
            result |= emask << shift;
        }
    }
    a.v[insn.rd as usize] = result;
    Ok(())
}

/// UMAXV / UMINV: reduce all lanes, zero-extend the result into Vd.
fn simd_reduce_unsigned(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    max: bool,
) -> Result<(), HartException> {
    // size 11 and the 2S arrangement (size 10, Q=0) are unallocated.
    if insn.size == 3 || (insn.size == 2 && !insn.sf) {
        return Err(HartException::IllegalInstruction {
            pc: a.pc,
            raw: insn.raw,
        });
    }
    let ebits = 8u32 << insn.size;
    let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
    let emask = lane_mask(ebits);
    let src = a.v[insn.rn as usize];
    let mut acc = src & emask;
    for lane in 1..lanes {
        let v = (src >> (lane * ebits)) & emask;
        acc = if max { acc.max(v) } else { acc.min(v) };
    }
    a.v[insn.rd as usize] = acc;
    Ok(())
}

/// Right-shift one lane, saturating the shift amount at the lane width so an
/// arithmetic shift still smears the sign bit and a logical one yields zero.
#[inline]
fn shift_right_lane(elem: u128, ebits: u32, amount: u32, signed: bool) -> u128 {
    let n = amount.min(ebits - 1);
    if signed {
        let sign_extended = ((elem << (128 - ebits)) as i128) >> (128 - ebits);
        ((sign_extended >> n) as u128) & lane_mask(ebits)
    } else if amount >= ebits {
        0
    } else {
        elem >> n
    }
}

/// Decode an AdvSIMD shift-by-immediate `immh:immb` field into the element
/// width and the raw `immh:immb` value, per the ARM `immh` table. `immh == 0`
/// is the modified-immediate encoding and never reaches here.
#[inline]
fn asimd_shift_esize(immhb: u32) -> Option<(u32, u32)> {
    let immh = immhb >> 3;
    let ebits = match immh {
        0b0001 => 8,
        0b0010 | 0b0011 => 16,
        0b0100..=0b0111 => 32,
        0b1000..=0b1111 => 64,
        _ => return None,
    };
    Some((ebits, immhb))
}

#[allow(clippy::too_many_lines)]
pub fn exec_simd(
    insn: &Instruction,
    a: &mut Aarch64ArchState,
    mem: &mut impl MemInterface,
) -> Result<bool, HartException> {
    use Opcode::*;
    let pc_written = false;
    match insn.opcode {
        // ── SIMD DUP (replicate scalar to vector) ─────────────────────────
        SimdDup => {
            // insn.imm holds imm5 which encodes element size + index
            let imm5 = insn.imm as u32;
            if imm5 & 1 != 0 {
                // Byte: DUP Vd.xB, Wn — replicate lowest byte
                let b = a.read_x(insn.rn) as u8;
                let mut val = 0u128;
                for i in 0..16 {
                    val |= (b as u128) << (i * 8);
                }
                a.v[insn.rd as usize] = if insn.sf {
                    val
                } else {
                    val & ((1u128 << 64) - 1)
                };
            } else if imm5 & 2 != 0 {
                // Halfword
                let h = a.read_x(insn.rn) as u16;
                let mut val = 0u128;
                for i in 0..8 {
                    val |= (h as u128) << (i * 16);
                }
                a.v[insn.rd as usize] = if insn.sf {
                    val
                } else {
                    val & ((1u128 << 64) - 1)
                };
            } else if imm5 & 4 != 0 {
                // Word
                let w = a.read_x(insn.rn) as u32;
                let mut val = 0u128;
                for i in 0..4 {
                    val |= (w as u128) << (i * 32);
                }
                a.v[insn.rd as usize] = if insn.sf {
                    val
                } else {
                    val & ((1u128 << 64) - 1)
                };
            } else if imm5 & 8 != 0 {
                // Doubleword
                let d = a.read_x(insn.rn);
                let val = (d as u128) | ((d as u128) << 64);
                a.v[insn.rd as usize] = if insn.sf { val } else { d as u128 };
            }
        }

        // ── SIMD UMOV / SMOV (move element to GPR) ──────────────────────
        SimdUmov | SimdSmov => {
            // The element size is the lowest set bit of imm5.
            let imm5 = insn.imm as u32;
            if imm5 & 0xF == 0 {
                return Err(HartException::IllegalInstruction {
                    pc: a.pc,
                    raw: insn.raw,
                });
            }
            let sh = (imm5 & 0xF).trailing_zeros();
            let idx = imm5 >> (sh + 1);
            let bits = 8u32 << sh;
            let v = a.v[insn.rn as usize];
            let raw = ((v >> (idx * bits)) & ((1u128 << bits) - 1)) as u64;
            let val = if insn.opcode == SimdSmov {
                let ext = ((raw << (64 - bits)) as i64 >> (64 - bits)) as u64;
                if insn.sf {
                    ext
                } else {
                    ext & 0xFFFF_FFFF
                }
            } else {
                raw
            };
            a.write_x(insn.rd, val);
        }

        // ── SIMD DUP (element): replicate Vn[index] across the vector ─────
        SimdDupElem => {
            let imm5 = insn.imm as u32;
            let sh = (imm5 & 0xF).trailing_zeros();
            if imm5 & 0xF == 0 || (sh == 3 && !insn.sf) {
                return Err(HartException::IllegalInstruction {
                    pc: a.pc,
                    raw: insn.raw,
                });
            }
            let idx = imm5 >> (sh + 1);
            let bits = 8u32 << sh;
            let e = (a.v[insn.rn as usize] >> (idx * bits)) & ((1u128 << bits) - 1);
            let total = if insn.sf { 128 } else { 64 };
            let mut val = 0u128;
            let mut pos = 0;
            while pos < total {
                val |= e << pos;
                pos += bits;
            }
            a.v[insn.rd as usize] = val;
        }

        // ── SIMD DUP (element, scalar): Vd = zero-extended Vn[index] ──────
        SimdDupScalar => {
            let imm5 = insn.imm as u32;
            if imm5 & 0xF == 0 {
                return Err(HartException::IllegalInstruction {
                    pc: a.pc,
                    raw: insn.raw,
                });
            }
            let sh = (imm5 & 0xF).trailing_zeros();
            let idx = imm5 >> (sh + 1);
            let bits = 8u32 << sh;
            a.v[insn.rd as usize] = (a.v[insn.rn as usize] >> (idx * bits)) & ((1u128 << bits) - 1);
        }

        // ── SIMD INS (element): Vd.T[i1] = Vn.T[i2] ──────────────────────
        SimdInsElem => {
            let imm5 = (insn.imm as u32) & 0x1F;
            let imm4 = ((insn.imm as u32) >> 5) & 0xF;
            if imm5 & 0xF == 0 {
                return Err(HartException::IllegalInstruction {
                    pc: a.pc,
                    raw: insn.raw,
                });
            }
            let sh = (imm5 & 0xF).trailing_zeros();
            let dst = imm5 >> (sh + 1);
            let src = imm4 >> sh;
            let bits = 8u32 << sh;
            let mask = (1u128 << bits) - 1;
            let e = (a.v[insn.rn as usize] >> (src * bits)) & mask;
            let d = &mut a.v[insn.rd as usize];
            *d = (*d & !(mask << (dst * bits))) | (e << (dst * bits));
        }

        // ── SIMD TBL / TBX ───────────────────────────────────────────────
        SimdTbl | SimdTbx => {
            let regs = insn.imm as usize + 1;
            let mut table = [0u8; 64];
            for r in 0..regs {
                let reg = (insn.rn as usize + r) % 32;
                table[r * 16..r * 16 + 16].copy_from_slice(&a.v[reg].to_le_bytes());
            }
            let idx = a.v[insn.rm as usize].to_le_bytes();
            let old = a.v[insn.rd as usize].to_le_bytes();
            let n = if insn.sf { 16 } else { 8 };
            let mut out = [0u8; 16];
            for k in 0..n {
                let ix = idx[k] as usize;
                out[k] = if ix < regs * 16 {
                    table[ix]
                } else if insn.opcode == SimdTbx {
                    old[k]
                } else {
                    0
                };
            }
            a.v[insn.rd as usize] = u128::from_le_bytes(out);
        }

        // ── SIMD ZIP / UZP / TRN ─────────────────────────────────────────
        SimdZip1 | SimdZip2 | SimdUzp1 | SimdUzp2 | SimdTrn1 | SimdTrn2 => {
            let ebytes = 1usize << insn.size;
            let total = if insn.sf { 16usize } else { 8 };
            let elems = total / ebytes;
            let half = elems / 2;
            let n = a.v[insn.rn as usize].to_le_bytes();
            let m = a.v[insn.rm as usize].to_le_bytes();
            let mut out = [0u8; 16];
            for e in 0..elems {
                let (src, idx): (&[u8; 16], usize) = match insn.opcode {
                    SimdZip1 => (if e & 1 == 0 { &n } else { &m }, e / 2),
                    SimdZip2 => (if e & 1 == 0 { &n } else { &m }, half + e / 2),
                    SimdUzp1 | SimdUzp2 => {
                        let odd = usize::from(insn.opcode == SimdUzp2);
                        if e < half {
                            (&n, 2 * e + odd)
                        } else {
                            (&m, 2 * (e - half) + odd)
                        }
                    }
                    SimdTrn1 => (if e & 1 == 0 { &n } else { &m }, e & !1),
                    _ => (if e & 1 == 0 { &n } else { &m }, e | 1),
                };
                out[e * ebytes..(e + 1) * ebytes]
                    .copy_from_slice(&src[idx * ebytes..(idx + 1) * ebytes]);
            }
            a.v[insn.rd as usize] = u128::from_le_bytes(out);
        }

        // ── SIMD INS (insert element from GPR or element) ───────────────
        SimdIns => {
            let imm5 = insn.imm as u32;
            let val = a.read_x(insn.rn);
            let v = &mut a.v[insn.rd as usize];
            if imm5 & 1 != 0 {
                let idx = (imm5 >> 1) & 15;
                let mask = !(0xFFu128 << (idx * 8));
                *v = (*v & mask) | ((val as u128 & 0xFF) << (idx * 8));
            } else if imm5 & 2 != 0 {
                let idx = (imm5 >> 2) & 7;
                let mask = !(0xFFFFu128 << (idx * 16));
                *v = (*v & mask) | ((val as u128 & 0xFFFF) << (idx * 16));
            } else if imm5 & 4 != 0 {
                let idx = (imm5 >> 3) & 3;
                let mask = !(0xFFFF_FFFFu128 << (idx * 32));
                *v = (*v & mask) | ((val as u128 & 0xFFFF_FFFF) << (idx * 32));
            } else if imm5 & 8 != 0 {
                let idx = (imm5 >> 4) & 1;
                let mask = !(0xFFFF_FFFF_FFFF_FFFFu128 << (idx * 64));
                *v = (*v & mask) | ((val as u128) << (idx * 64));
            }
        }

        // ── SIMD MOVI (move immediate to vector) ────────────────────────
        SimdMovi => {
            let cmode = ((insn.raw >> 12) & 0xF) as u32;
            let op = ((insn.raw >> 29) & 1) != 0;
            let imm64 = expand_asimd_modified_imm(insn.imm as u32, cmode, op) as u128;
            let val = if insn.sf {
                imm64 | (imm64 << 64)
            } else {
                imm64
            };
            a.v[insn.rd as usize] = if insn.sf {
                val
            } else {
                val & ((1u128 << 64) - 1)
            };
        }

        // ── SIMD integer lane-wise arithmetic ────────────────────────────
        SimdAdd | SimdSub | SimdMul => {
            let bytes = if insn.sf { 16usize } else { 8 };
            let esize = 1usize << insn.size;
            let ebits = esize * 8;
            let emask = if ebits == 128 {
                u128::MAX
            } else {
                (1u128 << ebits) - 1
            };
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let mut result = 0u128;

            for lane in 0..(bytes / esize) {
                let shift = lane * ebits;
                let lhs = (vn >> shift) & emask;
                let rhs = (vm >> shift) & emask;
                let lane_val = if insn.opcode == SimdAdd {
                    lhs.wrapping_add(rhs) & emask
                } else if insn.opcode == SimdSub {
                    lhs.wrapping_sub(rhs) & emask
                } else {
                    debug_assert_eq!(insn.opcode, SimdMul);
                    lhs.wrapping_mul(rhs) & emask
                };
                result |= lane_val << shift;
            }

            a.v[insn.rd as usize] = result;
        }

        // ── SIMD compare against zero ────────────────────────────────────
        SimdCmgt0 | SimdCmeq0 | SimdCmlt0 | SimdCmge0 | SimdCmle0 => {
            let bytes = if insn.sf { 16usize } else { 8 };
            let esize = 1usize << insn.size;
            let ebits = esize * 8;
            let emask = if ebits == 128 {
                u128::MAX
            } else {
                (1u128 << ebits) - 1
            };
            let src = a.v[insn.rn as usize];
            let mut result = 0u128;

            for lane in 0..(bytes / esize) {
                let shift = lane * ebits;
                let ea = (src >> shift) & emask;
                let sign = ea >> (ebits - 1);
                let lane_val = if insn.opcode == SimdCmgt0 {
                    sign == 0 && ea != 0
                } else if insn.opcode == SimdCmeq0 {
                    ea == 0
                } else if insn.opcode == SimdCmlt0 {
                    sign != 0
                } else if insn.opcode == SimdCmge0 {
                    sign == 0
                } else {
                    debug_assert_eq!(insn.opcode, SimdCmle0);
                    sign != 0 || ea == 0
                };
                if lane_val {
                    result |= emask << shift;
                }
            }

            a.v[insn.rd as usize] = result;
        }

        // ── SIMD CMEQ (lane-wise compare equal) ───────────────────────────
        SimdCmeq => simd_cmp_lanes(insn, a, |n, m, _| n == m)?,

        // ── SIMD UMAXV (unsigned max across lanes) ───────────────────────
        SimdUmaxv => simd_reduce_unsigned(insn, a, true)?,

        // ── SIMD SMAXV (signed max across lanes) ─────────────────────────
        SimdSmaxv => {
            // size 11 and the 2S arrangement (size 10, Q=0) are unallocated.
            if insn.size == 3 || (insn.size == 2 && !insn.sf) {
                return Err(HartException::IllegalInstruction {
                    pc: a.pc,
                    raw: insn.raw,
                });
            }
            let ebits = 8u32 << insn.size;
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = (1u128 << ebits) - 1;
            let src = a.v[insn.rn as usize];
            let sext = |lane: u32| -> i64 {
                let raw = ((src >> (lane * ebits)) & emask) as u64;
                ((raw << (64 - ebits)) as i64) >> (64 - ebits)
            };
            let mut max = sext(0);
            for lane in 1..lanes {
                max = max.max(sext(lane));
            }
            // The scalar result is zero-extended into Vd.
            a.v[insn.rd as usize] = (max as u64 as u128) & emask;
        }

        // ── SIMD UMINV (unsigned min across lanes) ───────────────────────
        SimdUminv => simd_reduce_unsigned(insn, a, false)?,

        // ── SIMD CMGT/CMGE/CMHI/CMHS (lane-wise compare) ────────────────
        SimdCmgt => simd_cmp_lanes(insn, a, |n, m, ebits| {
            sext_lane(n, ebits) > sext_lane(m, ebits)
        })?,
        SimdCmge => simd_cmp_lanes(insn, a, |n, m, ebits| {
            sext_lane(n, ebits) >= sext_lane(m, ebits)
        })?,
        SimdCmhi => simd_cmp_lanes(insn, a, |n, m, _| n > m)?,
        SimdCmhs => simd_cmp_lanes(insn, a, |n, m, _| n >= m)?,

        // ── SIMD AND/ORR/EOR/BIC (bitwise) ──────────────────────────────
        SimdAnd => {
            a.v[insn.rd as usize] = a.v[insn.rn as usize] & a.v[insn.rm as usize];
            if !insn.sf {
                a.v[insn.rd as usize] &= (1u128 << 64) - 1;
            }
        }
        SimdOrr => {
            a.v[insn.rd as usize] = a.v[insn.rn as usize] | a.v[insn.rm as usize];
            if !insn.sf {
                a.v[insn.rd as usize] &= (1u128 << 64) - 1;
            }
        }
        SimdEor => {
            a.v[insn.rd as usize] = a.v[insn.rn as usize] ^ a.v[insn.rm as usize];
            if !insn.sf {
                a.v[insn.rd as usize] &= (1u128 << 64) - 1;
            }
        }
        SimdBic => {
            a.v[insn.rd as usize] = a.v[insn.rn as usize] & !a.v[insn.rm as usize];
            if !insn.sf {
                a.v[insn.rd as usize] &= (1u128 << 64) - 1;
            }
        }
        SimdOrn => {
            a.v[insn.rd as usize] = a.v[insn.rn as usize] | !a.v[insn.rm as usize];
            if !insn.sf {
                a.v[insn.rd as usize] &= (1u128 << 64) - 1;
            }
        }

        // ── SIMD BSL/BIT/BIF (bitwise select / insert) ──────────────────
        // All three are `Vd = (a & mask) | (b & !mask)` with different
        // roles for Vd/Vn/Vm:
        //   BSL: Vd is the mask, selecting between Vn (true) and Vm (false)
        //   BIT: insert Vn into Vd where Vm is set
        //   BIF: insert Vn into Vd where Vm is clear
        // glibc's AArch64 strchr/strrchr family leans on BIT to fold a
        // "match" and a "NUL" comparison into one syndrome vector.
        SimdBsl | SimdBit | SimdBif => {
            let vd = a.v[insn.rd as usize];
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let mut result = match insn.opcode {
                SimdBsl => (vn & vd) | (vm & !vd),
                SimdBit => (vn & vm) | (vd & !vm),
                _ => (vn & !vm) | (vd & vm),
            };
            if !insn.sf {
                result &= (1u128 << 64) - 1;
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD ORR/BIC (vector, immediate) ────────────────────────────
        // Read-modify-write of Vd with the AdvSIMDExpandImm constant. Note
        // that unlike MOVI/MVNI the immediate is *never* inverted by `op`
        // here — `op` already selected ORR vs BIC at decode time — so the
        // expansion is always done with op=false and BIC complements the
        // mask itself.
        SimdOrrImm | SimdBicImm => {
            let cmode = ((insn.raw >> 12) & 0xF) as u32;
            let imm64 = expand_asimd_modified_imm(insn.imm as u32, cmode, false) as u128;
            let imm = imm64 | (imm64 << 64);
            let vd = a.v[insn.rd as usize];
            let mut result = if matches!(insn.opcode, SimdOrrImm) {
                vd | imm
            } else {
                vd & !imm
            };
            if !insn.sf {
                result &= (1u128 << 64) - 1;
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD CMTST (bitwise test, lane-wise) ────────────────────────
        SimdCmtst => {
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let ebits = 8u32 << insn.size;
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = lane_mask(ebits);
            let mut result = 0u128;
            for lane in 0..lanes {
                let shift = lane * ebits;
                if ((vn >> shift) & emask) & ((vm >> shift) & emask) != 0 {
                    result |= emask << shift;
                }
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD ADDP (pairwise add) ────────────────────────────────────
        SimdAddp => {
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let ebits = 8u32 << insn.size;
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = lane_mask(ebits);
            // Concatenate Vm:Vn, then sum adjacent pairs into Vd.
            let mut result = 0u128;
            for lane in 0..lanes {
                let (src, idx) = if lane < lanes / 2 {
                    (vn, lane * 2)
                } else {
                    (vm, (lane - lanes / 2) * 2)
                };
                let lo = (src >> (idx * ebits)) & emask;
                let hi = (src >> ((idx + 1) * ebits)) & emask;
                result |= (lo.wrapping_add(hi) & emask) << (lane * ebits);
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD SSHL/USHL (shift left by signed register amount) ───────
        // The shift amount is the *signed byte* in the low bits of each Vm
        // lane; a negative amount shifts right instead.
        SimdSshl | SimdUshl => {
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let ebits = 8u32 << insn.size;
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = lane_mask(ebits);
            let signed = matches!(insn.opcode, SimdSshl);
            let mut result = 0u128;
            for lane in 0..lanes {
                let shift = lane * ebits;
                let elem = (vn >> shift) & emask;
                let amount = (((vm >> shift) & 0xFF) as u8) as i8;
                let out = if amount >= 0 {
                    let n = amount as u32;
                    if n >= ebits {
                        0
                    } else {
                        (elem << n) & emask
                    }
                } else {
                    let n = (-(amount as i32)) as u32;
                    shift_right_lane(elem, ebits, n, signed)
                };
                result |= (out & emask) << shift;
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD SSHR/USHR/SHL (shift by immediate) ─────────────────────
        SimdSshr | SimdUshr | SimdShl => {
            let vn = a.v[insn.rn as usize];
            let Some((ebits, immhb)) = asimd_shift_esize(insn.imm as u32) else {
                return Err(illegal_instruction(insn));
            };
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = lane_mask(ebits);
            let is_left = matches!(insn.opcode, SimdShl);
            // Left shifts encode `shift = immhb - esize`; right shifts encode
            // `shift = 2 * esize - immhb`.
            let amount = if is_left {
                immhb - ebits
            } else {
                2 * ebits - immhb
            };
            let signed = matches!(insn.opcode, SimdSshr);
            let mut result = 0u128;
            for lane in 0..lanes {
                let shift = lane * ebits;
                let elem = (vn >> shift) & emask;
                let out = if is_left {
                    (elem << amount) & emask
                } else {
                    shift_right_lane(elem, ebits, amount, signed)
                };
                result |= (out & emask) << shift;
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD SLI (shift left and insert) ────────────────────────────
        // Vd lane = (Vn lane << shift) in the bits at and above `shift`; the
        // low `shift` bits of each Vd lane are kept.
        SimdSli => {
            let vn = a.v[insn.rn as usize];
            let vd = a.v[insn.rd as usize];
            let Some((ebits, immhb)) = asimd_shift_esize(insn.imm as u32) else {
                return Err(illegal_instruction(insn));
            };
            if ebits == 64 && !insn.sf {
                return Err(illegal_instruction(insn));
            }
            let amount = immhb - ebits;
            let lanes = (if insn.sf { 128 } else { 64 }) / ebits;
            let emask = lane_mask(ebits);
            let keep = (1u128 << amount) - 1;
            let mut result = 0u128;
            for lane in 0..lanes {
                let sh = lane * ebits;
                let d = (vd >> sh) & emask;
                let n = (vn >> sh) & emask;
                result |= (((n << amount) & emask & !keep) | (d & keep)) << sh;
            }
            a.v[insn.rd as usize] = result;
        }

        // ── SIMD SHRN/SHRN2 (shift right narrow) ────────────────────────
        // Halves each source lane's width after a right shift. glibc packs a
        // 16-byte comparison result into a 4-bit-per-byte syndrome with
        // `shrn Vd.8b, Vn.8h, #4`, so getting this wrong silently corrupts
        // every optimised string routine.
        SimdShrn => {
            let vn = a.v[insn.rn as usize];
            // `immh:immb` here describes the *destination* (narrow) width.
            let Some((dst_bits, immhb)) = asimd_shift_esize(insn.imm as u32) else {
                return Err(illegal_instruction(insn));
            };
            if dst_bits > 32 {
                return Err(illegal_instruction(insn));
            }
            let src_bits = dst_bits * 2;
            let amount = 2 * dst_bits - immhb;
            let lanes = 64 / dst_bits;
            let dst_mask = lane_mask(dst_bits);
            let src_mask = lane_mask(src_bits);
            let mut narrowed = 0u128;
            for lane in 0..lanes {
                let elem = (vn >> (lane * src_bits)) & src_mask;
                narrowed |= ((elem >> amount) & dst_mask) << (lane * dst_bits);
            }
            // Q=0 writes the low half and zeroes the top; Q=1 (SHRN2) keeps
            // the existing low half and writes the upper half.
            a.v[insn.rd as usize] = if insn.sf {
                (a.v[insn.rd as usize] & lane_mask(64)) | (narrowed << 64)
            } else {
                narrowed
            };
        }

        // ── SIMD EXT (vector extract) ───────────────────────────────────
        // EXT Vd.T, Vn.T, Vm.T, #index — concatenate Vm:Vn (Vn low, Vm high)
        // and take `datasize` bytes starting at byte `index`. Widely used by
        // optimised libc string/memcpy routines to realign or fold a vector.
        SimdExt => {
            let index = (insn.imm as u32) & 0xF;
            let bytes = if insn.sf { 16u32 } else { 8 };
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let mask = if insn.sf {
                u128::MAX
            } else {
                (1u128 << 64) - 1
            };
            // `index == 0` is the identity case, and shifting a u128 by 128
            // (or the 64-bit half by 64) would overflow, so take it directly.
            a.v[insn.rd as usize] = if index == 0 {
                vn & mask
            } else {
                let low = (vn & mask) >> (index * 8);
                let high = (vm & mask) << ((bytes - index) * 8);
                (low | high) & mask
            };
        }

        // ── SIMD NOT (bitwise) ──────────────────────────────────────────
        SimdNot => {
            let mask = if insn.sf {
                u128::MAX
            } else {
                (1u128 << 64) - 1
            };
            a.v[insn.rd as usize] = !a.v[insn.rn as usize] & mask;
        }

        // ── SIMD REV64/REV32/REV16 (reverse elements within containers) ──
        SimdRev64 | SimdRev32 | SimdRev16 => {
            let container = match insn.opcode {
                SimdRev64 => 8usize,
                SimdRev32 => 4,
                _ => 2,
            };
            let esize = 1usize << insn.size;
            let bytes = if insn.sf { 16usize } else { 8 };
            let src = a.v[insn.rn as usize].to_le_bytes();
            let mut out = [0u8; 16];
            for base in (0..bytes).step_by(container) {
                let n = container / esize;
                for k in 0..n {
                    let from = base + k * esize;
                    let to = base + (n - 1 - k) * esize;
                    out[to..to + esize].copy_from_slice(&src[from..from + esize]);
                }
            }
            a.v[insn.rd as usize] = u128::from_le_bytes(out);
        }

        // ── SIMD RBIT (reverse bits within each byte) ────────────────────
        SimdRbit => {
            let bytes = if insn.sf { 16usize } else { 8 };
            let mut out = a.v[insn.rn as usize].to_le_bytes();
            for (i, b) in out.iter_mut().enumerate() {
                *b = if i < bytes { b.reverse_bits() } else { 0 };
            }
            a.v[insn.rd as usize] = u128::from_le_bytes(out);
        }

        // ── SIMD signed unary arithmetic ─────────────────────────────────
        SimdAbs | SimdNeg => {
            let bytes = if insn.sf { 16usize } else { 8 };
            let esize = 1usize << insn.size;
            let ebits = esize * 8;
            let emask = if ebits == 128 {
                u128::MAX
            } else {
                (1u128 << ebits) - 1
            };
            let src = a.v[insn.rn as usize];
            let mut result = 0u128;

            for lane in 0..(bytes / esize) {
                let shift = lane * ebits;
                let ea = (src >> shift) & emask;
                let sign = ea >> (ebits - 1);
                let signed = ea as i128 - if sign != 0 { 1i128 << ebits } else { 0 };
                let lane_val = if insn.opcode == SimdAbs {
                    (signed.unsigned_abs() as u128) & emask
                } else {
                    debug_assert_eq!(insn.opcode, SimdNeg);
                    ((-signed) as u128) & emask
                };
                result |= lane_val << shift;
            }

            a.v[insn.rd as usize] = result;
        }

        // ── Pairwise maximum: UMAXP / SMAXP ─────────────────────────────
        SimdUmaxp | SimdSmaxp | SimdUminp | SimdSminp => {
            let bytes = if insn.sf { 16usize } else { 8 };
            let esize = 1usize << insn.size; // element size in bytes
            let ebits = esize * 8;
            let emask: u128 = if ebits == 128 {
                u128::MAX
            } else {
                (1u128 << ebits) - 1
            };
            let pairs_per_src = bytes / esize / 2;
            let vn = a.v[insn.rn as usize];
            let vm = a.v[insn.rm as usize];
            let signed = matches!(insn.opcode, SimdSmaxp | SimdSminp);
            let want_min = matches!(insn.opcode, SimdUminp | SimdSminp);
            let mut result = 0u128;

            // Lower half of result: pairwise reduction of Vn
            // Upper half of result: pairwise reduction of Vm
            for (src, base_lane) in [(vn, 0usize), (vm, pairs_per_src)] {
                for pair in 0..pairs_per_src {
                    let s0 = (src >> ((pair * 2) * ebits)) & emask;
                    let s1 = (src >> ((pair * 2 + 1) * ebits)) & emask;
                    let picked = if signed {
                        // Sign-extend for comparison
                        let sign_bit = 1u128 << (ebits - 1);
                        let a_s = (s0 ^ sign_bit).wrapping_sub(sign_bit);
                        let b_s = (s1 ^ sign_bit).wrapping_sub(sign_bit);
                        if ((a_s as i128) >= (b_s as i128)) != want_min {
                            s0
                        } else {
                            s1
                        }
                    } else if (s0 >= s1) != want_min {
                        s0
                    } else {
                        s1
                    };
                    result |= (picked & emask) << ((base_lane + pair) * ebits);
                }
            }

            a.v[insn.rd as usize] = result;
        }

        // ── XTN / XTN2 (vector narrow) ──────────────────────────────────
        SimdXtn => {
            let src = a.v[insn.rn as usize];
            let dst_esize = 8u32 << insn.size; // destination element bits
            let src_esize = dst_esize * 2; // source element bits
            let lanes = 64 / dst_esize; // number of narrow lanes
            let mut result = 0u128;
            for i in 0..lanes {
                let shift = i * src_esize;
                let mask = if src_esize >= 128 {
                    u128::MAX
                } else {
                    (1u128 << src_esize) - 1
                };
                let elem = (src >> shift) & mask;
                // Truncate to dst_esize bits
                let narrow_mask = (1u128 << dst_esize) - 1;
                let narrowed = elem & narrow_mask;
                result |= narrowed << (i * dst_esize);
            }
            if insn.sf {
                // XTN2: insert into upper 64 bits, preserve lower
                let old_lo = a.v[insn.rd as usize] & ((1u128 << 64) - 1);
                a.v[insn.rd as usize] = old_lo | (result << 64);
            } else {
                // XTN: store in lower 64 bits, clear upper
                a.v[insn.rd as usize] = result;
            }
        }

        // ── LD1/ST1 single structure (element) ──────────────────────────
        // ── LD1/ST1 (multiple structures) ───────────────────────────────
        // A contiguous transfer of 1..4 whole registers — no de-interleaving,
        // so it is just `regs * datasize` bytes in register order. Optimised
        // libc string routines open with `ld1 {v.16b}, [x]`, so a stubbed
        // version here silently feeds them zeroes.
        SimdLd1 | SimdSt1 | SimdLd2 | SimdSt2 | SimdLd3 | SimdSt3 | SimdLd4 | SimdSt4
        | SimdLd1r => exec_simd_struct(insn, a, mem)?,

        // ── Widening ops, SRI and the misc forms added for issue #49 ─────────
        SimdLongDiff => simd_long::exec_long_diff(insn, a)?,
        SimdLongElem => simd_long::exec_long_elem(insn, a)?,
        SimdFpThreeSame => simd_fp3::exec_fp_three_same(insn, a)?,
        SimdFpByElement => simd_fp3::exec_fp_by_element(insn, a)?,
        SimdFpFixedConvert => simd_fp_fixed::exec_fp_fixed_convert_simd(insn, a),
        SimdSxtl | SimdUxtl => simd_long::exec_shll(insn, a)?,
        SimdSri => simd_misc::exec_sri(insn, a)?,
        SimdClz => simd_misc::exec_clz(insn, a)?,
        SimdCnt => simd_misc::exec_cnt(insn, a)?,
        SimdAddv => simd_misc::exec_addv(insn, a)?,
        SimdSmin | SimdUmin | SimdSmax | SimdUmax => simd_misc::exec_minmax(insn, a)?,
        SimdFneg => simd_misc::exec_fneg_vec(insn, a)?,
        ScalarFabd => simd_misc::exec_fabd(insn, a),
        ScalarUqsub => simd_misc::exec_uqsub(insn, a),

        // ── Catch-all SIMD — still unimplemented ─────────────────────────
        SimdOther | FcvtzsVec | FcvtzuVec | SimdMvni | SimdFmov | SimdFadd | SimdFsub
        | SimdFmul | SimdFdiv | SimdFabs | SimdFsqrt | SimdFcmeq | SimdFcmgt | SimdFcmge
        | SimdFcvtzs | SimdFcvtzu | SimdScvtf | SimdUcvtf | SimdFrintm | SimdFrintn
        | SimdFrintp | SimdFrintz => {
            return Err(HartException::IllegalInstruction {
                pc: a.pc,
                raw: insn.raw,
            });
        }
        // ── Scalar ADDP: ADDP Dd, Vn.2D ─────────────────────────────────────
        ScalarAddp => {
            let vn = a.v[insn.rn as usize];
            let lo = vn as u64;
            let hi = (vn >> 64) as u64;
            a.v[insn.rd as usize] = lo.wrapping_add(hi) as u128;
        }

        // ── v8.4 Dot Product (SDOT / UDOT), vector and by element ──────────
        Sdot | Udot | SdotElem | UdotElem => {
            // Each 128-bit (sf=true, 4 lanes) or 64-bit (sf=false, 2 lanes) vector:
            // For each 32-bit accumulator lane i, sum 4 signed/unsigned byte products.
            let vn = a.v[insn.rn as usize];
            let mut vm = a.v[insn.rm as usize];
            // By element: every lane uses the same 32-bit group of Vm, so
            // replicate it and share the vector loop. `vm` is a copy, so an
            // aliased Vd cannot change it part-way.
            if matches!(insn.opcode, SdotElem | UdotElem) {
                let group = (vm >> (insn.imm * 32)) & 0xFFFF_FFFF;
                vm = group * 0x0000_0001_0000_0001_0000_0001_0000_0001;
            }
            let mut vd = a.v[insn.rd as usize];
            let lanes: usize = if insn.sf { 4 } else { 2 };
            let signed = matches!(insn.opcode, Sdot | SdotElem);
            for lane in 0..lanes {
                let bit_off = lane * 32;
                let mut acc = ((vd >> bit_off) & 0xFFFF_FFFF) as u32;
                for b in 0..4usize {
                    let byte_off = bit_off + b * 8;
                    let na = ((vn >> byte_off) & 0xFF) as u32;
                    let ma = ((vm >> byte_off) & 0xFF) as u32;
                    let prod = if signed {
                        ((na as i8 as i32) * (ma as i8 as i32)) as u32
                    } else {
                        na.wrapping_mul(ma)
                    };
                    acc = acc.wrapping_add(prod);
                }
                let clear_mask = !(0xFFFF_FFFFu128 << bit_off);
                vd = (vd & clear_mask) | ((acc as u128) << bit_off);
            }
            // Zero upper 64 bits for 64-bit form
            if !insn.sf {
                vd &= 0xFFFF_FFFF_FFFF_FFFF;
            }
            a.v[insn.rd as usize] = vd;
        }

        // ── FP precision conversion, lane-wise (issue #398) ─────────────────
        SimdFcvtl | SimdFcvtn => super::fp_half::exec_fcvt_vec(insn, a),

        // ── v8.3 FCMA: complex FP add and multiply-accumulate ───────────────
        Fcadd | Fcmla | FcmlaElem => super::simd_fcma::exec_fcma(insn, a)?,

        // ── Crypto stubs: raise IllegalInstruction ───────────────────────────
        Sha3 | Sha512 | Sm3 | Sm4 => {
            return Err(HartException::IllegalInstruction {
                pc: a.pc,
                raw: insn.raw,
            });
        }

        _ => return Err(illegal_instruction(insn)),
    }
    Ok(pc_written)
}
