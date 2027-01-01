//! SIMD / FP (op0 = 0111 / 1111).

use super::{bit, bits};
use crate::aarch64::insn::{Instruction, Opcode};

pub(super) fn decode_simd_fp(raw: u32, i: &mut Instruction) {
    i.rd = bits(raw, 4, 0);
    i.rn = bits(raw, 9, 5);
    i.rm = bits(raw, 20, 16);

    let ptype = bits(raw, 23, 22);
    i.ftype = ptype;
    let q = bit(raw, 30);
    let u = bit(raw, 29);
    i.sf = q != 0;
    i.size = bits(raw, 23, 22);

    // Scalar copy (DUP element): 01 0 11110000 imm5 0 0000 1 Rn Rd. Bits 23:22
    // are zero here, so this group never reaches the D-only check below.
    if bits(raw, 31, 21) == 0b010_1111_0000
        && bit(raw, 15) == 0
        && bits(raw, 14, 11) == 0
        && bit(raw, 10) == 1
    {
        let imm5 = bits(raw, 20, 16);
        i.sf = false;
        i.imm = imm5 as i64;
        i.opcode = if imm5 & 0xF == 0 {
            Opcode::SimdOther
        } else {
            Opcode::SimdDupScalar
        };
        return;
    }

    // Scalar AdvSIMD integer encodings share the 0b11110 prefix with scalar FP
    // data processing. Route the D-register forms through the SIMD decoder
    // before falling back to scalar FP decode.
    if decode_scalar_asimd_d(raw, u, ptype, i) {
        return;
    }

    // Scalar FP data processing: bits[28:24] = 0b11110 with bits[30:29] = 00.
    // Bit 30 or 29 set is scalar AdvSIMD / SHA, which `decode_scalar_asimd_d`
    // did not accept: never let it fall into the FP decoder (issue #42).
    if bits(raw, 28, 24) == 0b11110 {
        if bits(raw, 30, 29) != 0 {
            i.opcode = decode_scalar_three_same(raw, i)
                .or_else(|| decode_scalar_three_same_fp16(raw, i))
                .or_else(|| decode_scalar_two_reg_fp16(raw, i))
                .unwrap_or_else(|| decode_scalar_fp_int_convert(raw, i));
        } else {
            decode_fp_data(raw, i);
        }
        return;
    }

    // FP data processing (3 source): FMADD/FMSUB/FNMADD/FNMSUB.
    // bits[31:29] must be 000. ftype 0b11 is half precision (FEAT_FP16, #399);
    // 0b10 is unallocated and stays illegal.
    if bits(raw, 28, 24) == 0b11111 && bits(raw, 31, 29) == 0b000 {
        i.rd = bits(raw, 4, 0);
        i.rn = bits(raw, 9, 5);
        i.ra = bits(raw, 14, 10);
        i.rm = bits(raw, 20, 16);
        i.ftype = bits(raw, 23, 22);
        i.opcode = if i.ftype == 0b10 {
            Opcode::SimdOther
        } else {
            match (bit(raw, 21), bit(raw, 15)) {
                (0, 0) => Opcode::Fmadd,
                (0, 1) => Opcode::Fmsub,
                (1, 0) => Opcode::Fnmadd,
                _ => Opcode::Fnmsub,
            }
        };
        return;
    }

    // Advanced SIMD vector groups. Arm ARM "Data Processing -- Scalar Floating-
    // Point and Advanced SIMD" encoding tables. Every group is matched on all
    // the bits that distinguish it; the order below only matters between
    // groups that genuinely overlap (issue #45).

    // SHA-3 / SHA-512 / SM3 / SM4: bits[31:24] = 0xCE. None are implemented
    // and none are advertised; they must never fall into the vector groups.
    if bit(raw, 31) == 1 {
        i.opcode = if bits(raw, 31, 24) != 0xCE {
            Opcode::SimdOther
        } else {
            match bits(raw, 23, 21) {
                0b000 | 0b001 | 0b100 => Opcode::Sha3,
                0b010 | 0b011 => Opcode::Sha512,
                0b110 | 0b111 => Opcode::Sm3,
                _ => Opcode::Sm4,
            }
        };
        return;
    }

    // Scalar fixed-point conversions (SCVTF/UCVTF/FCVTZS/FCVTZU #fbits), on S
    // and D, so ahead of the D-only shift block below (issue #409).
    if bits(raw, 31, 30) == 0b01
        && bits(raw, 28, 23) == 0b111110
        && bits(raw, 22, 19) != 0
        && matches!(bits(raw, 15, 11), 0b11100 | 0b11111)
        && bit(raw, 10) == 1
    {
        i.sf = false;
        i.imm = bits(raw, 22, 16) as i64;
        i.opcode = fp_fixed_convert(bits(raw, 22, 19), 1);
        return;
    }

    // Scalar shift by immediate (D register only): 01 U 111110 immh immb opcode 1
    // Rn Rd with immh = 1xxx. The scalar group sits at bits[28:23] = 111110, one
    // bit away from the vector one below, so it was never reached (issue #49).
    if bits(raw, 31, 30) == 0b01
        && bits(raw, 28, 23) == 0b111110
        && bit(raw, 22) == 1
        && bit(raw, 10) == 1
    {
        i.sf = false;
        i.imm = bits(raw, 22, 16) as i64;
        i.opcode = match (u, bits(raw, 15, 11)) {
            (0, 0b00000) => Opcode::SimdSshr,
            (1, 0b00000) => Opcode::SimdUshr,
            (0, 0b01010) => Opcode::SimdShl,
            (1, 0b01000) => Opcode::SimdSri,
            _ => Opcode::SimdOther,
        };
        return;
    }

    let is_vec = bits(raw, 28, 24) == 0b01110;

    // SIMD three-same: bits[28:24]=01110, bit21=1, bit10=1
    if is_vec && bit(raw, 21) == 1 && bit(raw, 10) == 1 {
        let opcode5 = bits(raw, 15, 11);
        let size = bits(raw, 23, 22);
        i.opcode = match (u, opcode5) {
            // opcode 0b00011 is the bitwise group: `size` acts as an opcode
            // extension rather than an element width.
            (0, 0b00011) => match size {
                0b00 => Opcode::SimdAnd,
                0b01 => Opcode::SimdBic,
                0b10 => Opcode::SimdOrr,
                _ => Opcode::SimdOrn,
            },
            (1, 0b00011) => match size {
                0b00 => Opcode::SimdEor,
                0b01 => Opcode::SimdBsl,
                0b10 => Opcode::SimdBit,
                _ => Opcode::SimdBif,
            },
            (0, 0b00110) => Opcode::SimdCmgt,
            (1, 0b00110) => Opcode::SimdCmhi,
            (0, 0b00111) => Opcode::SimdCmge,
            (1, 0b00111) => Opcode::SimdCmhs,
            (0, 0b01000) => Opcode::SimdSshl,
            (1, 0b01000) => Opcode::SimdUshl,
            (0, 0b01100) => Opcode::SimdSmax,
            (1, 0b01100) => Opcode::SimdUmax,
            (0, 0b01101) => Opcode::SimdSmin,
            (1, 0b01101) => Opcode::SimdUmin,
            (0, 0b10000) => Opcode::SimdAdd,
            (1, 0b10000) => Opcode::SimdSub,
            (0, 0b10001) => Opcode::SimdCmtst,
            (1, 0b10001) => Opcode::SimdCmeq,
            (0, 0b10011) => Opcode::SimdMul,
            (0, 0b10100) => Opcode::SimdSmaxp,
            (1, 0b10100) => Opcode::SimdUmaxp,
            (0, 0b10101) => Opcode::SimdSminp,
            (1, 0b10101) => Opcode::SimdUminp,
            (0, 0b10111) => Opcode::SimdAddp,
            (_, 0b11000..=0b11111) => fp_three_same(u, opcode5, size, q),
            _ => Opcode::SimdOther,
        };
        return;
    }

    // Three different (SADDL, UMULL, ...): 0 Q U 01110 size 1 Rm opcode 00 Rn Rd.
    // Implemented: ADDL/ADDW/SUBL/SUBW (opcode 0..3) and MLAL/MLSL/MULL (8, 10,
    // 12). The narrowing, absolute-difference, saturating-doubling and
    // polynomial rows stay refused. size 11 is reserved or PMULL (issue #49).
    if is_vec && bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b00 {
        i.opcode = if bits(raw, 23, 22) != 0b11 && matches!(bits(raw, 15, 12), 0..=3 | 8 | 10 | 12)
        {
            Opcode::SimdLongDiff
        } else {
            Opcode::SimdOther
        };
        return;
    }

    // SIMD two-reg misc (bits[20:17] = 0000) and across-lanes (bits[20:17] =
    // 1000). The two groups share (U, opcode) values, so bits[20:17] and, for
    // the REV/NOT/RBIT slots, `size` must be part of the match: ignoring them
    // made RBIT decode as NOT and SMAXV as CMLT #0.
    if is_vec && bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 {
        let opcode5 = bits(raw, 16, 12);
        let size = bits(raw, 23, 22);
        i.opcode = match bits(raw, 20, 17) {
            0b0000 => match (u, opcode5) {
                (0, 0b00000) if size != 0b11 => Opcode::SimdRev64,
                (1, 0b00000) if size <= 0b01 => Opcode::SimdRev32,
                (0, 0b00001) if size == 0b00 => Opcode::SimdRev16,
                (0, 0b00101) if size == 0b00 => Opcode::SimdCnt,
                (1, 0b00101) if size == 0b00 => Opcode::SimdNot,
                (1, 0b00101) if size == 0b01 => Opcode::SimdRbit,
                (1, 0b00100) if size != 0b11 => Opcode::SimdClz,
                // FNEG (vector): size is 1x (S/D); a D lane needs Q=1.
                (1, 0b01111) if size >= 0b10 && (size == 0b10 || q == 1) => Opcode::SimdFneg,
                (0, 0b01000) => Opcode::SimdCmgt0,
                (0, 0b01001) => Opcode::SimdCmeq0,
                (0, 0b01010) => Opcode::SimdCmlt0,
                (1, 0b01000) => Opcode::SimdCmge0,
                (1, 0b01001) => Opcode::SimdCmle0,
                (1, 0b01011) => Opcode::SimdNeg,
                (0, 0b01011) => Opcode::SimdAbs,
                (0, 0b10010) => Opcode::SimdXtn,
                // FCVTN/FCVTL: size<1> is 0, size<0> picks H<->S or S<->D.
                (0, 0b10110) if size < 0b10 => Opcode::SimdFcvtn,
                (0, 0b10111) if size < 0b10 => Opcode::SimdFcvtl,
                _ => Opcode::SimdOther,
            },
            0b1000 => match (u, opcode5) {
                (0, 0b01010) => Opcode::SimdSmaxv,
                (1, 0b01010) => Opcode::SimdUmaxv,
                (1, 0b11010) => Opcode::SimdUminv,
                (0, 0b11011) => Opcode::SimdAddv,
                _ => Opcode::SimdOther,
            },
            _ => Opcode::SimdOther,
        };
        return;
    }

    // SIMD extract (EXT): 0 Q 101110 op2 0 Rm 0 imm4 0 Rn Rd.
    //
    // Told apart from the SIMD copy group by bit10 (0 for EXT, 1 for copy). `imm4` is the byte offset into the
    // Vm:Vn concatenation. With Q=0 only 8 bytes are addressable, so
    // `imm4[3] = 1` is UNDEFINED and is left to the SimdOther path.
    if is_vec
        && u == 1
        && bits(raw, 23, 22) == 0b00
        && bit(raw, 21) == 0
        && bit(raw, 15) == 0
        && bit(raw, 10) == 0
    {
        let imm4 = bits(raw, 14, 11);
        if q == 1 || imm4 < 8 {
            i.imm = imm4 as i64;
            i.opcode = Opcode::SimdExt;
        } else {
            i.opcode = Opcode::SimdOther;
        }
        return;
    }

    // SIMD copy (DUP, INS, UMOV, SMOV): 0 Q op 01110000 imm5 0 imm4 1 Rn Rd.
    if is_vec && bits(raw, 23, 21) == 0 && bit(raw, 15) == 0 && bit(raw, 10) == 1 {
        let imm4 = bits(raw, 14, 11);
        let imm5 = bits(raw, 20, 16);
        i.imm = imm5 as i64;
        i.opcode = if imm5 & 0xF == 0 {
            Opcode::SimdOther
        } else if u == 1 {
            // INS (element): the source index (imm4) rides in imm[8:5].
            if q == 1 {
                i.imm = (imm5 | (imm4 << 5)) as i64;
                Opcode::SimdInsElem
            } else {
                Opcode::SimdOther
            }
        } else {
            match imm4 {
                // DUP (element) of a D lane needs Q=1.
                0b0000 if imm5 & 0xF == 0b1000 && q == 0 => Opcode::SimdOther,
                0b0000 => Opcode::SimdDupElem,
                0b0001 => Opcode::SimdDup,
                0b0011 => Opcode::SimdIns,
                0b0101 => Opcode::SimdSmov,
                0b0111 => Opcode::SimdUmov,
                _ => Opcode::SimdOther,
            }
        };
        return;
    }

    // SIMD table lookup (TBL/TBX): 0 Q 001110 00 0 Rm 0 len op 00 Rn Rd.
    if is_vec && u == 0 && bits(raw, 23, 21) == 0 && bit(raw, 15) == 0 && bits(raw, 11, 10) == 0b00
    {
        i.imm = bits(raw, 14, 13) as i64;
        i.opcode = if bit(raw, 12) == 0 {
            Opcode::SimdTbl
        } else {
            Opcode::SimdTbx
        };
        return;
    }

    // SIMD permute (UZP/TRN/ZIP): 0 Q 001110 size 0 Rm 0 opcode 10 Rn Rd.
    if is_vec && u == 0 && bit(raw, 21) == 0 && bit(raw, 15) == 0 && bits(raw, 11, 10) == 0b10 {
        let size = bits(raw, 23, 22);
        i.opcode = if size == 0b11 && q == 0 {
            Opcode::SimdOther
        } else {
            match bits(raw, 14, 12) {
                0b001 => Opcode::SimdUzp1,
                0b010 => Opcode::SimdTrn1,
                0b011 => Opcode::SimdZip1,
                0b101 => Opcode::SimdUzp2,
                0b110 => Opcode::SimdTrn2,
                0b111 => Opcode::SimdZip2,
                _ => Opcode::SimdOther,
            }
        };
        return;
    }

    // SIMD three-same extra (SDOT/UDOT, FCMLA, FCADD): 0 Q U 01110 size 0 Rm 1 opcode 1 Rn Rd.
    if is_vec && bit(raw, 21) == 0 && bit(raw, 15) == 1 && bit(raw, 10) == 1 {
        let opcode4 = bits(raw, 14, 11);
        i.ra = bits(raw, 14, 10);
        i.opcode = if opcode4 == 0b0010 && bits(raw, 23, 22) == 0b10 {
            if u == 0 {
                Opcode::Sdot
            } else {
                Opcode::Udot
            }
        } else if u == 1
            && (matches!(bits(raw, 23, 22), 0b00 | 0b01) || (q == 0 && bits(raw, 23, 22) == 0b11))
        {
            // FCMLA/FCADD: size 00 is reserved, and D lanes need Q=1. Size 01
            // is half precision, refused until FEAT_FP16 (issue #323).
            Opcode::SimdOther
        } else if u == 1 && opcode4 >> 2 == 0b10 {
            i.imm = bits(raw, 12, 11) as i64;
            Opcode::Fcmla
        } else if u == 1 && opcode4 & 0b1101 == 0b1100 {
            i.imm = bits(raw, 12, 12) as i64;
            Opcode::Fcadd
        } else {
            Opcode::SimdOther
        };
        return;
    }

    // SIMD modified immediate (MOVI/MVNI/ORR/BIC immediate): bits[28:19] must
    // be 0b0111100000. The `bits[23:19] == 0` half of that test is what keeps
    // this group from swallowing SIMD shift-by-immediate below, which shares
    // bits[28:24] = 0b01111 and is told apart by a non-zero `immh`.
    if bits(raw, 31, 24) & 0x9F == 0x0F && bits(raw, 23, 19) == 0 && bit(raw, 10) == 1 {
        if bit(raw, 11) == 1 {
            i.opcode = Opcode::SimdOther;
            return;
        }
        let abc = bits(raw, 18, 16);
        let cmode = bits(raw, 15, 12);
        let defgh = bits(raw, 9, 5);
        let op = bit(raw, 29);
        i.imm = ((abc << 5) | defgh) as i64;
        // cmode[0] == 1 with cmode[3:1] != 0b11x selects the ORR/BIC immediate
        // forms; `op` then picks between them. Everything else is MOVI/MVNI,
        // which `SimdMovi` expands via AdvSIMDExpandImm using `op`.
        i.opcode = if (cmode & 1) == 1 && cmode < 12 {
            if op == 1 {
                Opcode::SimdBicImm
            } else {
                Opcode::SimdOrrImm
            }
        } else {
            Opcode::SimdMovi
        };
        return;
    }

    // SIMD shift by immediate: bits[28:23] = 0b011110 with immh (bits[22:19])
    // non-zero. `imm` carries the raw immh:immb pair; the executor derives the
    // element width and shift amount from it.
    if bit(raw, 31) == 0
        && bits(raw, 28, 23) == 0b011110
        && bits(raw, 22, 19) != 0
        && bit(raw, 10) == 1
    {
        let opcode5 = bits(raw, 15, 11);
        i.imm = bits(raw, 22, 16) as i64;
        i.opcode = match (u, opcode5) {
            (0, 0b00000) => Opcode::SimdSshr,
            (1, 0b00000) => Opcode::SimdUshr,
            (0, 0b01010) => Opcode::SimdShl,
            // SLI: a D lane (immh = 1xxx) needs Q=1.
            (1, 0b01010) if q == 1 || bit(raw, 22) == 0 => Opcode::SimdSli,
            // SRI: same D-lane restriction as SLI.
            (1, 0b01000) if q == 1 || bit(raw, 22) == 0 => Opcode::SimdSri,
            (0, 0b10000) => Opcode::SimdShrn,
            // SSHLL/USHLL (SXTL/UXTL when the shift is 0): immh = 1xxx is reserved.
            (0, 0b10100) if bit(raw, 22) == 0 => Opcode::SimdSxtl,
            (1, 0b10100) if bit(raw, 22) == 0 => Opcode::SimdUxtl,
            // SCVTF/UCVTF and FCVTZS/FCVTZU #fbits (issue #409).
            (_, 0b11100 | 0b11111) => fp_fixed_convert(bits(raw, 22, 19), q),
            _ => Opcode::SimdOther,
        };
        return;
    }

    // Vector by element long multiply (SMLAL, UMLSL, UMULL, ...):
    // 0 Q U 01111 size L M Rm opcode H 0 Rn Rd. Implemented for the 16- and
    // 32-bit element sizes and opcodes 0010 / 0110 / 1010 (issue #49).
    if bits(raw, 28, 24) == 0b01111
        && bit(raw, 31) == 0
        && bit(raw, 10) == 0
        && matches!(bits(raw, 23, 22), 0b01 | 0b10)
        && matches!(bits(raw, 15, 12), 0b0010 | 0b0110 | 0b1010)
    {
        i.opcode = Opcode::SimdLongElem;
        return;
    }

    // SDOT/UDOT by element: 0 Q U 01111 10 L M Rm 1110 H 0 Rn Rd. The index is
    // H:L and Vm is M:Rm, which `rm` (bits[20:16]) already holds. Other sizes
    // are unallocated (issue #322).
    if bits(raw, 28, 24) == 0b01111
        && bit(raw, 31) == 0
        && bit(raw, 10) == 0
        && bits(raw, 15, 12) == 0b1110
    {
        i.imm = ((bit(raw, 11) << 1) | bit(raw, 21)) as i64;
        i.opcode = match (bits(raw, 23, 22), u) {
            (0b10, 0) => Opcode::SdotElem,
            (0b10, _) => Opcode::UdotElem,
            _ => Opcode::Undefined,
        };
        return;
    }

    // FCMLA by element: 0 Q 1 01111 size L M Rm 0 rot 1 H 0 Rn Rd. Only the
    // .4S arrangement exists for S lanes, indexed by H, with Vm = M:Rm in
    // `rm`. `imm` carries index:rot. Size 01 is half precision, refused until
    // FEAT_FP16 (issue #323); sizes 00 and 11 are unallocated (issue #320).
    if bits(raw, 28, 24) == 0b01111
        && bit(raw, 31) == 0
        && u == 1
        && bit(raw, 10) == 0
        && bit(raw, 15) == 0
        && bit(raw, 12) == 1
    {
        i.imm = ((bit(raw, 11) << 2) | bits(raw, 14, 13)) as i64;
        i.opcode = match bits(raw, 23, 22) {
            0b10 if bit(raw, 21) == 0 && q == 1 => Opcode::FcmlaElem,
            0b01 => Opcode::SimdOther,
            _ => Opcode::Undefined,
        };
        return;
    }

    // FP multiply by element, vector (0 Q U 01111) and scalar (01 U 11111):
    // size L M Rm opcode H 0 Rn Rd. Vm is M:Rm, which `rm` already holds;
    // `imm` carries the index, H:L for S lanes and H for D (issue #410).
    let scalar = bits(raw, 28, 24) == 0b11111 && q == 1;
    if bit(raw, 31) == 0
        && bit(raw, 10) == 0
        && (bits(raw, 28, 24) == 0b01111 || scalar)
        // FMLA, FMLS, FMUL, FMULX.
        && matches!((u, bits(raw, 15, 12)), (0, 0b0001 | 0b0101 | 0b1001) | (1, 0b1001))
    {
        let (h, l) = (bit(raw, 11), bit(raw, 21));
        if scalar {
            i.sf = false;
        }
        i.opcode = match bits(raw, 23, 22) {
            // Half precision (FEAT_FP16), which belongs to issue #400.
            0b00 => Opcode::SimdOther,
            0b10 => {
                i.imm = ((h << 1) | l) as i64;
                Opcode::SimdFpByElement
            }
            // A D index is H alone, and a `.1d` arrangement is reserved.
            0b11 if l == 0 && (scalar || q == 1) => {
                i.imm = h as i64;
                Opcode::SimdFpByElement
            }
            _ => Opcode::Undefined,
        };
        return;
    }

    // The other by-element rows (MLA, MUL, SQDMULH, ...: bit10 = 0) are not
    // implemented. It must fault rather than run as a shift (issue #45).
    i.opcode = Opcode::SimdOther;
}

/// The floating-point rows of the vector three-same group on S and D lanes
/// (issue #397): opcode 11xxx, with `size` split into `a` (bit 23) and `sz`
/// (bit 22). The unlisted rows stay refused, among them FEAT_FHM's
/// FMLAL/FMLSL (#401); a `.1d` arrangement is reserved.
fn fp_three_same(u: u32, opcode5: u32, size: u32, q: u32) -> Opcode {
    let (a, sz) = (size >> 1, size & 1);
    let implemented = matches!(
        (u, opcode5, a),
        // FMAXNM/FMINNM, FMLA/FMLS, FADD/FSUB, FMAX/FMIN, FRECPS/FRSQRTS.
        (0, 0b11000 | 0b11001 | 0b11010 | 0b11110 | 0b11111, _)
        // FMULX, FCMEQ.
        | (0, 0b11011 | 0b11100, 0)
        // FMAXNMP/FMINNMP, FADDP/FABD, FCMGE/FCMGT, FACGE/FACGT, FMAXP/FMINP.
        | (1, 0b11000 | 0b11010 | 0b11100 | 0b11101 | 0b11110, _)
        // FMUL, FDIV.
        | (1, 0b11011 | 0b11111, 0)
    );
    match (implemented, sz, q) {
        (false, ..) => Opcode::SimdOther,
        (true, 1, 0) => Opcode::Undefined,
        _ => Opcode::SimdFpThreeSame,
    }
}

/// The AdvSIMD fixed-point conversions by element size, from a non-zero
/// `immh`: S or D lanes. `q` is 1 for the scalar forms.
fn fp_fixed_convert(immh: u32, q: u32) -> Opcode {
    match immh {
        // D lanes: a `.1d` arrangement is reserved.
        0b1000.. if q == 0 => Opcode::Undefined,
        0b0100.. => Opcode::SimdFpFixedConvert,
        // Half precision (FEAT_FP16), which belongs to issue #400.
        0b0010.. => Opcode::SimdOther,
        // There are no byte-sized floating-point lanes.
        _ => Opcode::Undefined,
    }
}

fn decode_fp_data(raw: u32, i: &mut Instruction) {
    let ptype = bits(raw, 23, 22);
    i.sf = bit(raw, 31) != 0;
    i.ftype = ptype;
    i.rd = bits(raw, 4, 0);
    i.rn = bits(raw, 9, 5);
    i.rm = bits(raw, 20, 16);

    // All subgroups below have bits[28:24]=11110 (already checked by caller).
    // bit[21] is always 1 for most scalar FP encodings in this group.

    // FJCVTZS (v8.3 JSCVT): sf=0, ptype=01, rmode:opcode = 11:110,
    // bits[21:16]=111110, bits[15:10]=000000. The pattern used to read
    // 011110, which no FJCVTZS encoding has, so it never decoded (issue #48).
    if !i.sf && ptype == 0b01 && bits(raw, 21, 16) == 0b111110 && bits(raw, 15, 10) == 0b000000 {
        i.opcode = Opcode::Fjcvtzs;
        return;
    }

    // ptype 0b10 is unallocated: UNDEFINED, else the arms below run it as
    // single precision (issue #403). Its one allocated encoding is FMOV
    // between Xn and Vd.D[1]: bits[21:17] = 1:rmode:opcode<2:1> = 1:01:11.
    // ptype 0b11 is half precision (FEAT_FP16, #399; FCVT from half is base
    // Armv8.0, #398) and each arm below decides what it allows.
    let fmov_top_half =
        i.sf && ptype == 0b10 && bits(raw, 21, 17) == 0b10111 && bits(raw, 15, 10) == 0;
    if ptype == 0b10 && !fmov_top_half {
        i.opcode = Opcode::Undefined;
        return;
    }

    // ── FP<->fixed-point conversions: bit[21]=0 ─────────────────────────
    // SCVTF/UCVTF (rmode:opcode = 00:010/011), FCVTZS/FCVTZU (11:000/001).
    // scale = bits[15:10]; fbits = 64 - scale. sf=0 needs scale >= 32.
    if bit(raw, 21) == 0 {
        i.imm = 64 - bits(raw, 15, 10) as i64;
        i.opcode = if ptype == 0b10 || (!i.sf && bit(raw, 15) == 0) {
            Opcode::Undefined
        } else {
            match bits(raw, 20, 16) {
                0b00010 => Opcode::ScvtfFixed,
                0b00011 => Opcode::UcvtfFixed,
                0b11000 => Opcode::FcvtzsFixed,
                0b11001 => Opcode::FcvtzuFixed,
                _ => Opcode::Undefined,
            }
        };
        return;
    }

    // ── FP<->integer conversions: bit[21]=1, bits[15:10]=000000 ─────────
    // Includes SCVTF, UCVTF, FCVTZS, FCVTZU, FCVTNS, FMOV GPR, etc.
    if bit(raw, 21) == 1 && bits(raw, 15, 10) == 0 {
        let rmode = bits(raw, 20, 19);
        let opcode3 = bits(raw, 18, 16);
        i.opcode = match (rmode, opcode3) {
            (0b00, 0b000) => Opcode::FcvtnsGpr,
            (0b00, 0b001) => Opcode::FcvtnuGpr,
            (0b00, 0b010) => Opcode::ScvtfGpr,
            (0b00, 0b011) => Opcode::UcvtfGpr,
            (0b00, 0b100) => Opcode::FcvtasGpr,
            (0b00, 0b101) => Opcode::FcvtauGpr,
            // FMOV pairs Wn with Sn and Xn with Dn; the crossed widths are
            // unallocated (issue #403). Hn pairs with either (#399).
            (0b00, 0b110) | (0b00, 0b111) if ptype == u32::from(i.sf) || ptype == 0b11 => {
                Opcode::FmovGpr
            }
            // FMOV Xd, Vn.D[1] / FMOV Vd.D[1], Xn: sf=1, ftype=10 only.
            (0b01, 0b110) | (0b01, 0b111) if i.sf && ptype == 0b10 => Opcode::FmovGpr,
            (0b01, 0b000) => Opcode::FcvtpsGpr,
            (0b01, 0b001) => Opcode::FcvtpuGpr,
            (0b10, 0b000) => Opcode::FcvtmsGpr,
            (0b10, 0b001) => Opcode::FcvtmuGpr,
            (0b11, 0b000) => Opcode::FcvtzsGpr,
            (0b11, 0b001) => Opcode::FcvtzuGpr,
            _ => Opcode::Undefined,
        };
        return;
    }

    // ── FP data-processing (1 source): bit[21]=1, bits[14:10]=10000 ────
    if bit(raw, 21) == 1 && bits(raw, 14, 10) == 0b10000 {
        let opcode1 = bits(raw, 20, 15);
        i.opcode = match opcode1 {
            0b000000 => Opcode::FmovReg,
            0b000001 => Opcode::Fabs,
            0b000010 => Opcode::Fneg,
            0b000011 => Opcode::Fsqrt,
            // FCVT: ptype is the source and opc = bits[16:15] the destination
            // (00 S, 01 D, 11 H), which must differ. opc 10 is unallocated
            // but for BFCVT (FEAT_BF16, not implemented).
            0b000100 if ptype != 0b00 => Opcode::Fcvt,
            0b000101 if ptype != 0b01 => Opcode::Fcvt,
            0b000111 if ptype <= 1 => Opcode::Fcvt,
            // FRINTN/P/M/Z/A/X/I; 0b001101 is unallocated.
            0b001000..=0b001100 | 0b001110 | 0b001111 if ptype != 0b10 => {
                i.imm = opcode1 as i64 & 7;
                Opcode::Frint
            }
            _ => Opcode::Undefined,
        };
        return;
    }

    // ── FP compare: bit[21]=1, bits[15:10]=001000 ─────────────────────
    // bit[4] = signalling (FCMPE), bit[3] = compare with #0.0 (Rm = 0).
    // bits[13:10] = 1001 is FCCMP with cond = CS, not FCMPE (issue #48).
    if bit(raw, 21) == 1 && bits(raw, 15, 10) == 0b001000 {
        i.imm = bit(raw, 3) as i64;
        i.opcode = if bit(raw, 4) == 0 {
            Opcode::Fcmp
        } else {
            Opcode::Fcmpe
        };
        return;
    }

    // ── FMOV (immediate): bit[21]=1, bits[12:10]=100 ──────────────────
    if bit(raw, 21) == 1 && bits(raw, 12, 10) == 0b100 {
        let imm8 = bits(raw, 20, 13);
        i.imm = imm8 as i64;
        i.opcode = Opcode::FmovImm;
        return;
    }

    // ── FP conditional compare: bit[21]=1, bits[11:10]=01 ─────────────
    if bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b01 {
        i.cond = bits(raw, 15, 12);
        i.nzcv_imm = bits(raw, 3, 0);
        i.opcode = if bit(raw, 4) == 0 {
            Opcode::Fccmp
        } else {
            Opcode::Fccmpe
        };
        return;
    }

    // ── FP conditional select: bit[21]=1, bits[11:10]=11 ──────────────
    if bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b11 {
        i.cond = bits(raw, 15, 12);
        i.opcode = Opcode::Fsel;
        return;
    }

    // ── FP data-processing (2 source): bit[21]=1, bits[11:10]=10 ──────
    if bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 {
        i.fp_rounding = ptype;
        i.opcode = match bits(raw, 15, 12) {
            0b0000 => Opcode::Fmul,
            0b0001 => Opcode::Fdiv,
            0b0010 => Opcode::Fadd,
            0b0011 => Opcode::Fsub,
            0b0100 => Opcode::Fmax,
            0b0101 => Opcode::Fmin,
            0b0110 => Opcode::Fmaxnm,
            0b0111 => Opcode::Fminnm,
            0b1000 => Opcode::Fnmul,
            _ => Opcode::Undefined,
        };
        return;
    }

    // Fallback: unallocated. This used to be `Fcvt`, which executed as a no-op.
    i.opcode = Opcode::Undefined;
}

/// Scalar AdvSIMD two-reg-misc integer<->FP conversions, S and D forms:
/// SCVTF/UCVTF (`01 U 11110 0 sz 10000 11101 10`) and FCVTZS/FCVTZU
/// (`01 U 11110 1 sz 10000 11011 10`). Sets `ftype = sz` (0 = S, 1 = D) and
/// returns `SimdOther` for anything else. Issue #53.
fn decode_scalar_fp_int_convert(raw: u32, i: &mut Instruction) -> Opcode {
    if bits(raw, 31, 30) != 0b01
        || bit(raw, 21) != 1
        || bits(raw, 20, 17) != 0
        || bits(raw, 11, 10) != 0b10
    {
        return Opcode::SimdOther;
    }
    let u = bit(raw, 29);
    let op = match (bit(raw, 23), bits(raw, 16, 12), u) {
        (0, 0b11101, 0) => Opcode::ScalarScvtf,
        (0, 0b11101, _) => Opcode::ScalarUcvtf,
        (1, 0b11011, 0) => Opcode::ScalarFcvtzs,
        (1, 0b11011, _) => Opcode::ScalarFcvtzu,
        _ => return Opcode::SimdOther,
    };
    i.sf = false;
    i.ftype = bit(raw, 22);
    op
}

/// Scalar AdvSIMD three-same rows that are not D-only: FABD (`01 1 11110 1 sz 1
/// Rm 11010 1 Rn Rd`, sets `ftype = sz`) and UQSUB (`01 1 11110 size 1 Rm
/// 00101 1 Rn Rd`, size b/h/s/d). Issue #49.
fn decode_scalar_three_same(raw: u32, i: &mut Instruction) -> Option<Opcode> {
    if bits(raw, 31, 29) != 0b011 || bit(raw, 21) != 1 || bit(raw, 10) != 1 {
        return None;
    }
    match bits(raw, 15, 11) {
        0b11010 if bit(raw, 23) == 1 => {
            i.sf = false;
            i.ftype = bit(raw, 22);
            Some(Opcode::ScalarFabd)
        }
        0b00101 => {
            i.sf = false;
            Some(Opcode::ScalarUqsub)
        }
        _ => None,
    }
}

/// Scalar AdvSIMD three-same FP16 (`01 U 11110 a 10 Rm 00 opc 1 Rn Rd`). Only
/// FABD Hd (U=1, a=1, opc=010) is implemented; `ftype = 3`. Issue #399.
fn decode_scalar_three_same_fp16(raw: u32, i: &mut Instruction) -> Option<Opcode> {
    if bits(raw, 31, 30) != 0b01
        || bits(raw, 22, 21) != 0b10
        || bits(raw, 15, 14) != 0
        || bit(raw, 10) != 1
    {
        return None;
    }
    match (bit(raw, 29), bit(raw, 23), bits(raw, 13, 11)) {
        (1, 1, 0b010) => {
            i.sf = false;
            i.ftype = 3;
            Some(Opcode::ScalarFabd)
        }
        _ => None,
    }
}

/// Scalar AdvSIMD two-reg-misc FP16 (`01 U 11110 a 111100 opcode 10 Rn Rd`):
/// SCVTF/UCVTF Hd, Hn (a=0, opcode 11101) and FCVTZS/FCVTZU Hd, Hn (a=1,
/// opcode 11011); `ftype = 3`. Issue #399.
fn decode_scalar_two_reg_fp16(raw: u32, i: &mut Instruction) -> Option<Opcode> {
    if bits(raw, 31, 30) != 0b01 || bits(raw, 22, 17) != 0b111100 || bits(raw, 11, 10) != 0b10 {
        return None;
    }
    let op = match (bit(raw, 23), bits(raw, 16, 12), bit(raw, 29)) {
        (0, 0b11101, 0) => Opcode::ScalarScvtf,
        (0, 0b11101, _) => Opcode::ScalarUcvtf,
        (1, 0b11011, 0) => Opcode::ScalarFcvtzs,
        (1, 0b11011, _) => Opcode::ScalarFcvtzu,
        _ => return None,
    };
    i.sf = false;
    i.ftype = 3;
    Some(op)
}

fn decode_scalar_asimd_d(raw: u32, u: u32, ptype: u32, i: &mut Instruction) -> bool {
    // These scalar integer AdvSIMD forms are D-register only. GAS rejects S
    // operands for the implemented opcodes in this space, so keep the match
    // scoped to the architectural D-form encoding (ptype=size=0b11).
    if !matches!(bits(raw, 31, 29), 0b010 | 0b011) || bits(raw, 28, 24) != 0b11110 || ptype != 0b11
    {
        return false;
    }

    if bit(raw, 21) == 1 && bit(raw, 10) == 1 {
        let opcode5 = bits(raw, 15, 11);
        i.sf = false;
        i.opcode = match (u, opcode5) {
            (0, 0b10000) => Opcode::SimdAdd,
            (1, 0b10000) => Opcode::SimdSub,
            (0, 0b10011) => Opcode::SimdMul,
            (0, 0b10001) => Opcode::SimdCmtst,
            (1, 0b10001) => Opcode::SimdCmeq,
            (0, 0b00110) => Opcode::SimdCmgt,
            (1, 0b00110) => Opcode::SimdCmhi,
            (0, 0b00111) => Opcode::SimdCmge,
            (1, 0b00111) => Opcode::SimdCmhs,
            _ => Opcode::SimdOther,
        };
        return i.opcode != Opcode::SimdOther;
    }

    // Two-register misc: bits[20:17] must be 0000, or the encoding is another
    // instruction (issue #42).
    if bit(raw, 21) == 1 && bits(raw, 11, 10) == 0b10 && bits(raw, 20, 17) == 0 {
        let opcode5 = bits(raw, 16, 12);
        i.sf = false;
        i.opcode = match (u, opcode5) {
            (0, 0b01000) => Opcode::SimdCmgt0,
            (0, 0b01001) => Opcode::SimdCmeq0,
            (0, 0b01010) => Opcode::SimdCmlt0,
            (1, 0b01000) => Opcode::SimdCmge0,
            (1, 0b01001) => Opcode::SimdCmle0,
            (0, 0b01011) => Opcode::SimdAbs,
            (1, 0b01011) => Opcode::SimdNeg,
            _ => Opcode::SimdOther,
        };
        return i.opcode != Opcode::SimdOther;
    }

    // ADDP Dd, Vn.2D is exactly 0x5ef1b800 under mask 0xfffffc00.
    if raw & 0xffff_fc00 == 0x5ef1_b800 {
        i.sf = false;
        i.opcode = Opcode::ScalarAddp;
        return true;
    }

    false
}
