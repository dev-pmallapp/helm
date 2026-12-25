//! Load/Store (op0 = 0x00, 0x10, 0x11, 0x01).

use super::{bit, bits, sext};
use crate::aarch64::insn::{Instruction, Opcode};

pub(super) fn decode_ldst(raw: u32, i: &mut Instruction) {
    let size = bits(raw, 31, 30);
    let v = bit(raw, 26); // FP/SIMD?
    let opc = bits(raw, 23, 22);
    i.size = size;
    i.rd = bits(raw, 4, 0); // Rt
    i.rn = bits(raw, 9, 5); // Rn (base)

    // ── Load literal (PC-relative): bits[29:27]=011, bit24=0 ──────────────
    if bits(raw, 29, 27) == 0b011 && bit(raw, 24) == 0 {
        let imm19 = bits(raw, 23, 5);
        i.imm = sext((imm19 << 2) as u64, 21);
        i.sf = size == 1; // 0b01 → 64-bit Xt
        if v == 1 {
            // LDR (literal, SIMD&FP): opc 00=S, 01=D, 10=Q; 11 is unallocated.
            i.opcode = if size == 0b11 {
                Opcode::Undefined
            } else {
                Opcode::LdrSimd
            };
            i.ftype = size; // 0=S,1=D,2=Q
        } else {
            i.opcode = match size {
                0b00 | 0b01 => Opcode::LdrLit, // LDR Wt/Xt, label
                0b10 => Opcode::LdrswLit,      // LDRSW Xt, label
                0b11 => Opcode::Prfm,          // PRFM literal
                _ => Opcode::Undefined,
            };
        }
        return;
    }

    // ── RCPC2 (v8.4): LDAPUR* / STLUR* — unscaled imm9, split on opc ─────
    // Must precede the PRFM test below, which would otherwise claim
    // size=11 opc=10 (unallocated here) as a prefetch. Issue #358.
    if bits(raw, 29, 24) == 0b011001 && bit(raw, 21) == 0 && bits(raw, 11, 10) == 0b00 {
        i.imm = sext(bits(raw, 20, 12) as u64, 9);
        // sf selects the 64-bit register form (Xt) for plain and
        // sign-extending-to-64 variants.
        let (op, sf) = match (size, opc) {
            (0, 0b00) => (Opcode::StlurB, false),
            (0, 0b01) => (Opcode::LdapurB, false),
            (0, 0b10) => (Opcode::LdapursB, true),
            (0, 0b11) => (Opcode::LdapursB, false),
            (1, 0b00) => (Opcode::StlurH, false),
            (1, 0b01) => (Opcode::LdapurH, false),
            (1, 0b10) => (Opcode::LdapursH, true),
            (1, 0b11) => (Opcode::LdapursH, false),
            (2, 0b00) => (Opcode::Stlur, false),
            (2, 0b01) => (Opcode::Ldapur, false),
            (2, 0b10) => (Opcode::LdapursW, true),
            (3, 0b00) => (Opcode::Stlur, true),
            (3, 0b01) => (Opcode::Ldapur, true),
            _ => (Opcode::Undefined, false),
        };
        i.opcode = op;
        i.sf = sf;
        return;
    }

    // ── PRFM (prefetch memory): size=11, V=0, opc=10, unsigned-offset ─────
    if size == 0b11 && v == 0 && opc == 0b10 && bit(raw, 24) == 1 {
        i.opcode = Opcode::Prfm;
        return;
    }

    // ── LDP / STP: bits[29:27] = 101 ──────────────────────────────────────
    if bits(raw, 29, 27) == 0b101 {
        decode_ldst_pair(raw, i, v);
        return;
    }

    // ── Exclusive / ordered: bits[29:24] = 0b001000 ──────────────────────
    if bits(raw, 29, 24) == 0b001000 {
        decode_ldst_exclusive(raw, i);
        return;
    }

    // ── LSE atomics: bits[29:24]=111000, bit21=1, bits[11:10]=00 ──────────
    if bits(raw, 29, 24) == 0b111000 && bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b00 {
        decode_ldst_atomic(raw, i);
        return;
    }

    // ── SIMD/FP load/store (V=1) ──────────────────────────────────────────
    if v == 1 {
        // bit[29]=0 with V=1 → AdvSIMD structure ld/st (LD1/ST1 etc.)
        // bit[29]=1 with V=1 → scalar FP/SIMD ld/st (LDR/STR Bn/Hn/Sn/Dn/Qn)
        if bit(raw, 29) == 0 {
            decode_ldst_simd_struct(raw, i);
        } else {
            decode_ldst_simd(raw, i);
        }
        return;
    }

    // ── LDRAA/LDRAB: size=11, V=0, bits[25:24]=00, bit21=1, bit10=1 ────────
    // M (bit 23) picks the data key, S:imm9 is a scaled signed offset and W
    // (bit 11) is pre-index writeback. Before #295 LDRAB with S=0 fell into the
    // PRFM space below and ran as a prefetch.
    if raw & 0xFF20_0400 == 0xF820_0400 {
        let s_imm9 = (bit(raw, 22) << 9) | bits(raw, 20, 12);
        i.imm = sext((s_imm9 << 3) as u64, 13);
        i.sf = true;
        i.opcode = Opcode::Ldra;
        return;
    }

    // ── PRFM (prefetch memory): unscaled / register-offset forms ───────────
    // Only PRFUM (bit21=0, bits[11:10]=00) and the register-offset PRFM
    // (bit21=1, bits[11:10]=10, option<1>=1) exist. The pre/post-index and
    // unprivileged forms (bit21=0, bits[11:10] != 00) are unallocated, and so
    // are register-offset forms with option<1>=0. bit21=1 with bits[11:10]
    // odd is the PAC-load space (LDRAA/LDRAB), decoded above. Issue #179.
    if size == 0b11 && v == 0 && opc == 0b10 && bit(raw, 24) == 0 {
        let unallocated = (bit(raw, 21) == 0 && bits(raw, 11, 10) != 0b00)
            || (bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 && bit(raw, 14) == 0);
        i.opcode = if unallocated {
            Opcode::Undefined
        } else {
            Opcode::Prfm
        };
        return;
    }

    // ── Register offset: bits[24] = 0, bit[21] = 1, bits[11:10]=10 ───────
    if bit(raw, 24) == 0 && bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 {
        decode_ldst_reg_offset(raw, i);
        return;
    }

    // ── Unscaled immediate: bit24=0, bit21=0, no writeback ────────────────
    // bits[11:10]: 00 = LDUR/STUR, 10 = LDTR/STTR. The unprivileged forms
    // execute as LDUR/STUR but are marked, so the access is checked with EL0
    // permissions where the architecture says so (issue #38).
    if bit(raw, 24) == 0 && bit(raw, 21) == 0 && bit(raw, 10) == 0 {
        let imm9 = bits(raw, 20, 12);
        i.imm = sext(imm9 as u64, 9);
        i.unprivileged = bit(raw, 11) != 0;
        let store = opc & 1 == 0;
        let signed = opc & 2 != 0;
        i.signed_load = signed;
        decode_ldst_size_opcode(size, store, signed, true, i);
        set_ldst_sf(i, size, opc, signed);
        return;
    }

    // ── Pre/post-index: bits[24] = 0 ──────────────────────────────────────
    if bit(raw, 24) == 0 {
        let imm9 = bits(raw, 20, 12);
        i.imm = sext(imm9 as u64, 9);
        i.post_index = bit(raw, 11) == 0;
        i.pre_index = bit(raw, 11) != 0;
        let store = opc & 1 == 0;
        let signed = opc & 2 != 0;
        i.signed_load = signed;
        decode_ldst_size_opcode(size, store, signed, false, i);
        set_ldst_sf(i, size, opc, signed);
        return;
    }

    // ── Unsigned offset (most common): bits[24] = 1 ───────────────────────
    let imm12 = bits(raw, 21, 10) as u64;
    i.imm = (imm12 << size) as i64; // scaled by access size
    let store = bit(raw, 22) == 0;
    let signed = bit(raw, 23) != 0;
    i.signed_load = signed;
    decode_ldst_size_opcode(size, store, signed, false, i);
    set_ldst_sf(i, size, opc, signed);
}

/// Set `insn.sf` for load/store based on access size and opc.
fn set_ldst_sf(i: &mut Instruction, size: u32, opc: u32, signed: bool) {
    if signed {
        i.sf = (opc & 1) == 0;
    } else {
        i.sf = size == 3;
    }
}

fn decode_ldst_size_opcode(
    size: u32,
    store: bool,
    signed: bool,
    unscaled: bool,
    i: &mut Instruction,
) {
    i.opcode = match (size, store, signed, unscaled) {
        // Byte
        (0, true, false, false) => Opcode::Strb,
        (0, true, false, true) => Opcode::Sturb,
        (0, false, false, false) => Opcode::Ldrb,
        (0, false, false, true) => Opcode::Ldurb,
        (0, false, true, false) => Opcode::Ldrsb,
        (0, false, true, true) => Opcode::Ldursb,
        (0, true, true, _) => Opcode::Ldrsb,
        // Halfword
        (1, true, false, false) => Opcode::Strh,
        (1, true, false, true) => Opcode::Sturh,
        (1, false, false, false) => Opcode::Ldrh,
        (1, false, false, true) => Opcode::Ldurh,
        (1, false, true, false) => Opcode::Ldrsh,
        (1, false, true, true) => Opcode::Ldursh,
        (1, true, true, _) => Opcode::Ldrsh,
        // Word
        (2, true, false, false) => Opcode::Str,
        (2, true, false, true) => Opcode::Stur,
        (2, false, false, false) => Opcode::Ldr,
        (2, false, false, true) => Opcode::Ldur,
        // opc=10 is LDRSW (store=true, signed=true here); opc=11 is
        // unallocated for a word access. Issue #179.
        (2, true, true, _) => Opcode::Ldrsw,
        (2, false, true, _) => Opcode::Undefined,
        // Doubleword: opc=1x is unallocated (PRFM, the only opc=10 form, is
        // decoded before this is reached). Issue #179.
        (3, _, true, _) => Opcode::Undefined,
        (3, true, _, _) => {
            if unscaled {
                Opcode::Stur
            } else {
                Opcode::Str
            }
        }
        (3, false, _, _) => {
            if unscaled {
                Opcode::Ldur
            } else {
                Opcode::Ldr
            }
        }
        _ => Opcode::Undefined,
    };
}

fn decode_ldst_reg_offset(raw: u32, i: &mut Instruction) {
    let size = bits(raw, 31, 30);
    let opc = bits(raw, 23, 22);
    let rm = bits(raw, 20, 16);
    let option = bits(raw, 15, 13);
    let s = bit(raw, 12);
    i.rm = rm;
    i.extend_type = option;
    i.extend_amt = if s != 0 { size } else { 0 };
    i.size = size;
    let store = opc & 1 == 0;
    let signed = opc & 2 != 0;
    decode_ldst_size_opcode(size, store, signed, false, i);
    set_ldst_sf(i, size, opc, signed);
    // option<1> = 0 (UXTB/UXTH/reserved) is unallocated. Issue #179.
    if option & 0b010 == 0 {
        i.opcode = Opcode::Undefined;
    }
}

fn decode_ldst_pair(raw: u32, i: &mut Instruction, v: u32) {
    let opc = bits(raw, 31, 30);
    let l = bit(raw, 22);
    let imm7 = bits(raw, 21, 15);
    let rt2 = bits(raw, 14, 10);
    let rn = bits(raw, 9, 5);
    let rt = bits(raw, 4, 0);

    i.rd = rt;
    i.pair_second = rt2;
    i.rn = rn;

    // opc=11 is unallocated, and there is no store form of LDPSW
    // (opc=01, L=0, V=0). Issue #179.
    if opc == 0b11 || (v == 0 && opc == 0b01 && l == 0) {
        i.opcode = Opcode::Undefined;
        return;
    }

    if v == 1 {
        let scale = match opc {
            0b00 => 2u32,
            0b01 => 3,
            0b10 => 4,
            _ => 2,
        };
        i.imm = sext(imm7 as u64, 7) << scale;
        i.ftype = opc;
        i.sf = opc >= 1;
    } else {
        let scale = if opc == 0b10 { 3u32 } else { 2u32 };
        i.imm = sext(imm7 as u64, 7) << scale;
        i.sf = opc == 0b10;
        i.signed_load = opc == 0b01;
    }

    let pre = bits(raw, 24, 23) == 0b11;
    let post = bits(raw, 24, 23) == 0b01;
    i.pre_index = pre;
    i.post_index = post;

    if v == 1 {
        i.opcode = if l != 0 {
            Opcode::LdpSimd
        } else {
            Opcode::StpSimd
        };
    } else {
        i.opcode = if l != 0 { Opcode::Ldp } else { Opcode::Stp };
    }
}

/// AdvSIMD load/store multiple/single structures (LD1-LD4, ST1-ST4, LDnR).
///
/// One `imm` layout serves every form (Issue #47):
///   bits 3:0   lane index (single-structure only)
///   bits 7:4   esize_log2 (0=B, 1=H, 2=S, 3=D)
///   bits 11:8  selem, the structures per element (1..4)
///   bits 15:12 rpt, the multiple-structure repeat count (1 for single forms)
///   bit 16     multiple-structure form
///   bit 17     post-index
///   bit 18     replicate (LDnR)
/// `sf` carries Q, `rd` is Rt, `rn` the base and `rm` the post-index register.
fn decode_ldst_simd_struct(raw: u32, i: &mut Instruction) {
    let q = bit(raw, 30);
    let l = bit(raw, 22) != 0; // 0 = store, 1 = load
    let post_index = bit(raw, 23) != 0;
    let sz = bits(raw, 11, 10);

    i.sf = q != 0;
    i.rn = bits(raw, 9, 5);
    i.rd = bits(raw, 4, 0);
    i.rm = bits(raw, 20, 16);

    // Without post-index the Rm field must be zero.
    if !post_index && i.rm != 0 {
        i.opcode = Opcode::SimdOther;
        return;
    }

    let (esize_log2, selem, rpt, index, multiple, replicate);
    if bit(raw, 24) == 0 {
        // Multiple structures: bits[15:12] pick the structure kind and, for
        // LD1/ST1, how many consecutive registers are transferred.
        let (sel, r) = match bits(raw, 15, 12) {
            0b0000 => (4, 1),
            0b0010 => (1, 4),
            0b0100 => (3, 1),
            0b0110 => (1, 3),
            0b0111 => (1, 1),
            0b1000 => (2, 1),
            0b1010 => (1, 2),
            _ => {
                i.opcode = Opcode::SimdOther;
                return;
            }
        };
        // 1D arrangement is reserved for LD2-LD4/ST2-ST4.
        if sz == 0b11 && q == 0 && sel > 1 {
            i.opcode = Opcode::SimdOther;
            return;
        }
        esize_log2 = sz;
        selem = sel;
        rpt = r;
        index = 0;
        multiple = true;
        replicate = false;
    } else {
        let opcode3 = bits(raw, 15, 13);
        let s = bit(raw, 12);
        selem = (((opcode3 & 1) << 1) | bit(raw, 21)) + 1;
        rpt = 1;
        multiple = false;
        match opcode3 >> 1 {
            0 => {
                esize_log2 = 0;
                index = (q << 3) | (s << 2) | sz;
                replicate = false;
            }
            1 if sz & 1 == 0 => {
                esize_log2 = 1;
                index = (q << 2) | (s << 1) | (sz >> 1);
                replicate = false;
            }
            2 if sz == 0b00 => {
                esize_log2 = 2;
                index = (q << 1) | s;
                replicate = false;
            }
            2 if sz == 0b01 && s == 0 => {
                esize_log2 = 3;
                index = q;
                replicate = false;
            }
            3 if l && s == 0 => {
                esize_log2 = sz;
                index = 0;
                replicate = true;
            }
            _ => {
                i.opcode = Opcode::SimdOther;
                return;
            }
        }
    }

    i.imm = (index as i64)
        | ((esize_log2 as i64) << 4)
        | ((selem as i64) << 8)
        | ((rpt as i64) << 12)
        | (i64::from(multiple) << 16)
        | (i64::from(post_index) << 17)
        | (i64::from(replicate) << 18);
    i.opcode = if replicate {
        Opcode::SimdLd1r
    } else {
        match (l, selem) {
            (true, 1) => Opcode::SimdLd1,
            (true, 2) => Opcode::SimdLd2,
            (true, 3) => Opcode::SimdLd3,
            (true, _) => Opcode::SimdLd4,
            (false, 1) => Opcode::SimdSt1,
            (false, 2) => Opcode::SimdSt2,
            (false, 3) => Opcode::SimdSt3,
            (false, _) => Opcode::SimdSt4,
        }
    };
}

fn decode_ldst_simd(raw: u32, i: &mut Instruction) {
    let size = bits(raw, 31, 30);
    let opc = bits(raw, 23, 22);
    i.rd = bits(raw, 4, 0);
    i.rn = bits(raw, 9, 5);
    let is_128 = size == 0b00 && (opc & 0b10) != 0;
    i.ftype = if is_128 { 4 } else { size };

    // Only the 128-bit access uses opc=1x; for B/H/S/D it is unallocated.
    // Issue #179.
    if bits(raw, 29, 27) == 0b111 && size != 0b00 && (opc & 0b10) != 0 {
        i.opcode = Opcode::Undefined;
        return;
    }

    let is_load = (opc & 1) != 0;

    if bit(raw, 24) == 1 {
        let imm12 = bits(raw, 21, 10) as u64;
        let scale = if is_128 { 4u32 } else { size };
        i.imm = (imm12 << scale) as i64;
        i.opcode = if is_load {
            Opcode::LdrSimd
        } else {
            Opcode::StrSimd
        };
        return;
    }

    if bit(raw, 24) == 0 && bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 {
        i.rm = bits(raw, 20, 16);
        let option = bits(raw, 15, 13);
        let s_bit = bit(raw, 12);
        // option<1> = 0 is unallocated for register offset. Issue #179.
        if option & 0b010 == 0 {
            i.opcode = Opcode::Undefined;
            return;
        }
        i.extend_type = option;
        i.extend_amt = if s_bit != 0 {
            if is_128 {
                4
            } else {
                size
            }
        } else {
            0
        };
        i.opcode = if is_load {
            Opcode::LdrSimd
        } else {
            Opcode::StrSimd
        };
        i.imm = i64::MIN;
        return;
    }

    if bits(raw, 11, 10) == 0b00 && bit(raw, 21) == 0 {
        let imm9 = bits(raw, 20, 12);
        i.imm = sext(imm9 as u64, 9);
        i.opcode = if is_load {
            Opcode::LdurSimd
        } else {
            Opcode::SturSimd
        };
        return;
    }

    if bit(raw, 24) == 0 {
        let imm9 = bits(raw, 20, 12);
        i.imm = sext(imm9 as u64, 9);
        i.pre_index = bit(raw, 11) != 0;
        i.post_index = bit(raw, 11) == 0;
        i.opcode = if is_load {
            Opcode::LdrSimd
        } else {
            Opcode::StrSimd
        };
        return;
    }

    i.opcode = if is_load {
        Opcode::LdrSimd
    } else {
        Opcode::StrSimd
    };
}

fn decode_ldst_atomic(raw: u32, i: &mut Instruction) {
    let size = bits(raw, 31, 30);
    let a = bit(raw, 23);
    let r = bit(raw, 22);
    let rs = bits(raw, 20, 16);
    let o3 = bit(raw, 15);
    let opc = bits(raw, 14, 12);
    let rn = bits(raw, 9, 5);
    let rt = bits(raw, 4, 0);

    i.rd = rt;
    i.rn = rn;
    i.rm = rs;
    i.size = size;
    i.sf = size == 3;
    i.acquire = a != 0;
    i.release = r != 0;

    if o3 == 1 {
        // o3=1: SWP (opc=000) and LDAPR{,B,H} (opc=100, A=1, R=0, Rs=XZR).
        // Everything else (FEAT_LS64 ST64B/LD64B, unallocated) is undefined.
        i.opcode = if opc == 0b000 {
            Opcode::Swp
        } else if opc == 0b100 && a == 1 && r == 0 && rs == 31 {
            match size {
                0 => Opcode::Ldaprb,
                1 => Opcode::Ldaprh,
                _ => Opcode::Ldapr,
            }
        } else {
            Opcode::Undefined
        };
        return;
    }

    i.opcode = match opc {
        0b000 => Opcode::Ldadd,
        0b001 => Opcode::Ldclr,
        0b010 => Opcode::Ldeor,
        0b011 => Opcode::Ldset,
        0b100 => Opcode::LdSmax,
        0b101 => Opcode::LdSmin,
        0b110 => Opcode::LdUmax,
        0b111 => Opcode::LdUmin,
        _ => Opcode::Undefined,
    };
}

fn decode_ldst_exclusive(raw: u32, i: &mut Instruction) {
    let o2 = bit(raw, 23);
    let l = bit(raw, 22);
    let o1 = bit(raw, 21);
    let rs = bits(raw, 20, 16);
    let o0 = bit(raw, 15);
    let rt2 = bits(raw, 14, 10);
    let rn = bits(raw, 9, 5);
    let rt = bits(raw, 4, 0);
    i.rd = rt;
    i.rn = rn;
    i.rm = rs;
    i.pair_second = rt2;
    i.sf = bit(raw, 30) != 0;
    i.size = bits(raw, 31, 30);

    // o2=1, o1=0: LDAR/STLR (o0=1) and LDLAR/STLLR (o0=0). Rs and Rt2 are
    // should-be-one fields and are ignored. LDLAR/STLLR reuse Ldar/Stlr: an
    // acquire load / release store is stronger than LORegion ordering, and the
    // LOR registers are not modelled (ID_AA64MMFR1.LO stays 0). See #316.
    if o2 == 1 && o1 == 0 {
        // Clear the SBO fields: the JIT reads a nonzero `rm` as a
        // register-offset address.
        i.rm = 0;
        i.pair_second = 0;
        i.acquire = l == 1;
        i.release = l == 0;
        i.opcode = if l == 1 { Opcode::Ldar } else { Opcode::Stlr };
        return;
    }

    // o2=1, o1=1: CAS/CASA/CASL/CASAL.
    if o2 == 1 {
        i.acquire = o1 != 0;
        i.release = o0 != 0;
        if rt2 == 31 {
            i.opcode = Opcode::Cas;
        } else {
            // Rt2 must be 31 for CAS; the old Casp fallback here was not a
            // real CASP encoding (CASP is o2=0, o1=1, size=0x).
            i.opcode = Opcode::Undefined;
        }
        return;
    }

    if raw & 0xFFFFF0FF == 0xD503305F {
        i.opcode = Opcode::Clrex;
        return;
    }

    // o2=0, o1=1, bit31=0: CASP/CASPA/CASPL/CASPAL (#367). Bit 31 is what
    // separates the pair-CAS from LDXP/STXP, which always have size=1x.
    // Rs and Rt name even-numbered register pairs; Rt2 is a should-be-one
    // field that must be 31 here.
    if o1 == 1 && bit(raw, 31) == 0 {
        i.acquire = l != 0;
        i.release = o0 != 0;
        i.size = bit(raw, 30);
        i.pair_second = 0;
        i.opcode = if rt2 == 31 && rs & 1 == 0 && rt & 1 == 0 {
            Opcode::Casp
        } else {
            Opcode::Undefined
        };
        return;
    }

    i.acquire = o0 != 0;
    i.release = o0 != 0;
    i.opcode = match (o1, l, o0) {
        (0, 0, 0) => Opcode::Stxr,
        (0, 0, 1) => Opcode::Stlxr,
        (0, 1, 0) => Opcode::Ldxr,
        (0, 1, 1) => Opcode::Ldaxr,
        (1, 0, 0) => Opcode::Stxp,
        (1, 0, 1) => Opcode::Stlxp,
        (1, 1, 0) => Opcode::Ldxp,
        (1, 1, 1) => Opcode::Ldaxp,
        _ => unreachable!(),
    };
}
