/*
 * aarch64.c — AArch64 guest stencil functions.
 *
 * Each function is a stencil template: it reads registers via hole-based
 * offsets, performs the operation, and writes the result back. Relocations
 * are generated for each use of a HOLE_* symbol.
 *
 * Calling convention: rdi=regs, rsi=mem. Non-terminators fall through;
 * terminators return an exit code in rax.
 */

#include "common.h"

/* ═══════════════════════════════════════════════════════════════════════════
 * Data Processing — Immediate
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_add_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t result = rn + imm;
    REG_STORE(HOLE_RD_OFF, result);
    PRESERVE_MEM();
}


void stencil_sub_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t result = rn - imm;
    REG_STORE(HOLE_RD_OFF, result);
    PRESERVE_MEM();
}


void stencil_adds_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t result = rn + imm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, result);

    /* Capture NZCV flags via inline asm after the add */
    uint32_t nzcv;
    __asm__ volatile(
        "addq %[imm_val], %[rn_val]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        /* Build NZCV: N=bit31(result), Z=ZF, C=CF, V=OF */
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"          /* SF → N */
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1:\n\t"
        "bt $6, %%eax\n\t"          /* ZF → Z */
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2:\n\t"
        "bt $0, %%eax\n\t"          /* CF → C */
        "jnc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3:\n\t"
        "bt $11, %%eax\n\t"         /* OF → V */
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv)
        : [rn_val] "r"(rn), [imm_val] "r"(imm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_subs_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t result = rn - imm;
    /* Skip write when rd is XZR (CMP alias): XZR must remain zero so that
       MOV Xd,Xm (= ORR Xd, XZR, Xm) in subsequent chained stencils works. */
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF)
        REG_STORE(HOLE_RD_OFF, result);

    /* Capture NZCV flags — note ARM C = !x86 CF for subtraction */
    uint32_t nzcv;
    __asm__ volatile(
        "subq %[imm_val], %[rn_val]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1:\n\t"
        "bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2:\n\t"
        "bt $0, %%eax\n\t"          /* CF → invert for ARM C */
        "jc 3f\n\t"                 /* CF=1 means borrow → ARM C=0 */
        "orl $0x20000000, %[nzcv]\n\t"
        "3:\n\t"
        "bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv)
        : [rn_val] "r"(rn), [imm_val] "r"(imm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_and_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = LOAD_HOLE_64(HOLE_IMM); /* 64-bit bitmask immediate */
    REG_STORE(HOLE_RD_OFF, rn & imm);
    PRESERVE_MEM();
}


void stencil_orr_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = LOAD_HOLE_64(HOLE_IMM); /* 64-bit bitmask immediate */
    REG_STORE(HOLE_RD_OFF, rn | imm);
    PRESERVE_MEM();
}


void stencil_eor_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = LOAD_HOLE_64(HOLE_IMM); /* 64-bit bitmask immediate */
    REG_STORE(HOLE_RD_OFF, rn ^ imm);
    PRESERVE_MEM();
}


void stencil_ands_imm(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = LOAD_HOLE_64(HOLE_IMM); /* 64-bit bitmask immediate */
    uint64_t result = rn & imm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, result);

    /* Logical ops: N from bit63, Z from result==0, C=0, V=0 */
    uint32_t nzcv = 0;
    if (result & (1ULL << 63)) nzcv |= 0x80000000;
    if (result == 0) nzcv |= 0x40000000;
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * MOV variants
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_movz(uint64_t* regs, uint8_t* mem) {
    /* Decoder pre-computes final value in imm (shifted, not inverted) */
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    REG_STORE(HOLE_RD_OFF, imm);
    PRESERVE_MEM();
}


void stencil_movn(uint64_t* regs, uint8_t* mem) {
    /* Decoder pre-computes final value (~(imm16 << hw)) in imm */
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    REG_STORE(HOLE_RD_OFF, imm);
    PRESERVE_MEM();
}


void stencil_movk(uint64_t* regs, uint8_t* mem) {
    /* MOVK keeps other bits; IMM=raw imm16, SHAMT=hw*16 */
    uint64_t rd = REG_LOAD(HOLE_RD_OFF);
    uint64_t imm16 = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t shift = (uint64_t)(uintptr_t)HOLE_SHAMT;
    uint64_t mask = ~(0xFFFFULL << shift);
    rd = (rd & mask) | (imm16 << shift);
    REG_STORE(HOLE_RD_OFF, rd);
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Data Processing — Register
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_add_reg(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    REG_STORE(HOLE_RD_OFF, rn + rm);
    PRESERVE_MEM();
}


void stencil_sub_reg(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    REG_STORE(HOLE_RD_OFF, rn - rm);
    PRESERVE_MEM();
}


void stencil_adds_reg(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint64_t result = rn + rm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, result);

    uint32_t nzcv;
    __asm__ volatile(
        "addq %[rm_val], %[rn_val]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1: bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2: bt $0, %%eax\n\t"
        "jnc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3: bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv)
        : [rn_val] "r"(rn), [rm_val] "r"(rm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_subs_reg(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint64_t result = rn - rm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, result);

    uint32_t nzcv;
    __asm__ volatile(
        "subq %[rm_val], %[rn_val]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1: bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2: bt $0, %%eax\n\t"
        "jc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3: bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv)
        : [rn_val] "r"(rn), [rm_val] "r"(rm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Logical — Register
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_and_reg(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, REG_LOAD(HOLE_RN_OFF) & REG_LOAD(HOLE_RM_OFF));
    PRESERVE_MEM();
}


void stencil_orr_reg(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, REG_LOAD(HOLE_RN_OFF) | REG_LOAD(HOLE_RM_OFF));
    PRESERVE_MEM();
}


void stencil_eor_reg(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, REG_LOAD(HOLE_RN_OFF) ^ REG_LOAD(HOLE_RM_OFF));
    PRESERVE_MEM();
}


void stencil_orn_reg(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, REG_LOAD(HOLE_RN_OFF) | ~REG_LOAD(HOLE_RM_OFF));
    PRESERVE_MEM();
}


void stencil_bic_reg(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, REG_LOAD(HOLE_RN_OFF) & ~REG_LOAD(HOLE_RM_OFF));
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Bitfield (SBFM/UBFM) — decoder pre-computes result in imm for common aliases
 * For general case: immr in IMM, imms in SHAMT
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_sbfm_ext(uint64_t* regs, uint8_t* mem) {
    /* Sign-extending extraction (ASR, SXTB, SBFX, etc.): imms >= immr */
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    unsigned immr = (unsigned)(uintptr_t)HOLE_IMM & 63;
    unsigned imms = (unsigned)(uintptr_t)HOLE_SHAMT & 63;
    unsigned lsl = 63 - imms;
    int64_t result = (int64_t)(rn << lsl) >> (lsl + immr);
    REG_STORE(HOLE_RD_OFF, (uint64_t)result);
    PRESERVE_MEM();
}


void stencil_sbfm_ins(uint64_t* regs, uint8_t* mem) {
    /* Sign-extending insertion (SBFIZ): imms < immr */
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    unsigned immr = (unsigned)(uintptr_t)HOLE_IMM & 63;
    unsigned imms = (unsigned)(uintptr_t)HOLE_SHAMT & 63;
    int64_t result = (int64_t)(rn << (63 - imms)) >> (immr - imms - 1);
    REG_STORE(HOLE_RD_OFF, (uint64_t)result);
    PRESERVE_MEM();
}


void stencil_ubfm_ext(uint64_t* regs, uint8_t* mem) {
    /* Zero-extending extraction (LSR, UBFX, UXTB, etc.): imms >= immr */
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t immr = (uint64_t)(uintptr_t)HOLE_IMM & 63;
    uint64_t imms = (uint64_t)(uintptr_t)HOLE_SHAMT & 63;
    uint64_t width = imms - immr + 1;
    uint64_t result = rn >> immr;
    /* Mask to extraction width; when width==64 (immr==0) mask is all-ones */
    uint64_t mask = (width >= 64) ? ~0ULL : (1ULL << width) - 1;
    REG_STORE(HOLE_RD_OFF, result & mask);
    PRESERVE_MEM();
}


void stencil_ubfm_ins(uint64_t* regs, uint8_t* mem) {
    /* Zero-extending insertion (LSL, UBFIZ): imms < immr */
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t immr = (uint64_t)(uintptr_t)HOLE_IMM & 63;
    uint64_t imms = (uint64_t)(uintptr_t)HOLE_SHAMT & 63;
    uint64_t result = (rn & ((1ULL << (imms + 1)) - 1)) << (64 - immr);
    REG_STORE(HOLE_RD_OFF, result);
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * PC-relative addressing
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_adr(uint64_t* regs, uint8_t* mem) {
    /* IMM = pre-computed pc + offset */
    REG_STORE(HOLE_RD_OFF, (uint64_t)(uintptr_t)HOLE_IMM);
    PRESERVE_MEM();
}


void stencil_adrp(uint64_t* regs, uint8_t* mem) {
    /* IMM = pre-computed (pc & ~0xFFF) + (imm << 12) */
    REG_STORE(HOLE_RD_OFF, (uint64_t)(uintptr_t)HOLE_IMM);
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Conditional select
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_csel(uint64_t* regs, uint8_t* mem) {
    /* Condition evaluated at runtime from NZCV + IMM (cond code) */
    uint32_t nzcv = *(uint32_t*)((char*)regs + NZCV_OFF);
    /* HOLE_IMM carries a 16-bit taken-mask, not the raw condition code --
     * see the aliasing warning in common.h. Decoding `cond` arithmetically
     * here is miscompiled for EQ: the compiler knows `&HOLE_IMM != NULL`, so
     * on the `cond >> 1 == 0` path it can prove `cond == 1` and fold the
     * `cond & 1` inversion to always-taken, turning EQ into NE. Every
     * condition's mask is non-zero, so the same assumption is harmless here.
     * Same lookup as stencil_bcond. */
    uint64_t cond_mask = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint32_t nzcv_idx = (nzcv >> 28) & 0xF;
    int taken = (int)((cond_mask >> nzcv_idx) & 1);
    REG_STORE(HOLE_RD_OFF, taken ? rn : rm);
    PRESERVE_MEM();
}


void stencil_csinc(uint64_t* regs, uint8_t* mem) {
    uint32_t nzcv = *(uint32_t*)((char*)regs + NZCV_OFF);
    /* HOLE_IMM carries a 16-bit taken-mask, not the raw condition code --
     * see the aliasing warning in common.h. Decoding `cond` arithmetically
     * here is miscompiled for EQ: the compiler knows `&HOLE_IMM != NULL`, so
     * on the `cond >> 1 == 0` path it can prove `cond == 1` and fold the
     * `cond & 1` inversion to always-taken, turning EQ into NE. Every
     * condition's mask is non-zero, so the same assumption is harmless here.
     * Same lookup as stencil_bcond. */
    uint64_t cond_mask = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint32_t nzcv_idx = (nzcv >> 28) & 0xF;
    int taken = (int)((cond_mask >> nzcv_idx) & 1);
    REG_STORE(HOLE_RD_OFF, taken ? rn : rm + 1);
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Multiply/Divide
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_madd(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint64_t ra = REG_LOAD(HOLE_RA_OFF);
    REG_STORE(HOLE_RD_OFF, ra + rn * rm);
    PRESERVE_MEM();
}


void stencil_msub(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint64_t ra = REG_LOAD(HOLE_RA_OFF);
    REG_STORE(HOLE_RD_OFF, ra - rn * rm);
    PRESERVE_MEM();
}


void stencil_sdiv(uint64_t* regs, uint8_t* mem) {
    int64_t rn = (int64_t)REG_LOAD(HOLE_RN_OFF);
    int64_t rm = (int64_t)REG_LOAD(HOLE_RM_OFF);
    if (rm == 0) {
        REG_STORE(HOLE_RD_OFF, 0);
    } else if (rn == (int64_t)0x8000000000000000LL && rm == -1) {
        REG_STORE(HOLE_RD_OFF, (uint64_t)rn);
    } else {
        REG_STORE(HOLE_RD_OFF, (uint64_t)(rn / rm));
    }
    PRESERVE_MEM();
}


void stencil_udiv(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    REG_STORE(HOLE_RD_OFF, rm == 0 ? 0 : rn / rm);
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Miscellaneous DP
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_extr(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint64_t lsb = (uint64_t)(uintptr_t)HOLE_SHAMT & 63;
    uint64_t result = (rm >> lsb) | (rn << (64 - lsb));
    if (lsb == 0) result = rm; /* EXTR with lsb=0 is MOV */
    REG_STORE(HOLE_RD_OFF, result);
    PRESERVE_MEM();
}


void stencil_clz(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    REG_STORE(HOLE_RD_OFF, rn == 0 ? 64 : (uint64_t)__builtin_clzll(rn));
    PRESERVE_MEM();
}


void stencil_rev(uint64_t* regs, uint8_t* mem) {
    REG_STORE(HOLE_RD_OFF, __builtin_bswap64(REG_LOAD(HOLE_RN_OFF)));
    PRESERVE_MEM();
}


void stencil_rev_w(uint64_t* regs, uint8_t* mem) {
    /* REV Wd, Wn: byte-swap the low 32 bits, zero-extending into Xd.
     *
     * Not expressible as the 64-bit template plus the compiler's W-rezero
     * epilogue: bswap64 moves the low four bytes to the *top* of the register,
     * so re-zeroing the upper half erases them and leaves the reversed high
     * half behind. Hence a template of its own (#712).
     *
     * Storing the full u64 leaves the upper 32 bits clear, so the W-rezero
     * epilogue the compiler appends for every sf=0 write is a harmless no-op
     * here rather than something this template has to opt out of. */
    REG_STORE(HOLE_RD_OFF, (uint64_t)__builtin_bswap32((uint32_t)REG_LOAD(HOLE_RN_OFF)));
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Loads (via helper function pointer)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_ldr64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    /* Return before the register write so an aborting load leaves Rd alone;
       the engine re-runs this instruction through the interpreter, which
       raises the data abort with the right FAR_EL1/ESR_EL1. */
    if (mr(mem, addr, 8, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val);
    return MEM_OK;
}

uint64_t stencil_ldr32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 4, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val & 0xFFFFFFFF);
    return MEM_OK;
}

uint64_t stencil_ldr16(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 2, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val & 0xFFFF);
    return MEM_OK;
}

uint64_t stencil_ldr8(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 1, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val & 0xFF);
    return MEM_OK;
}

uint64_t stencil_ldrsw(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 4, &val) != 0) return MEM_FAULT;
    /* Sign-extend from 32 bits */
    int64_t sval = (int64_t)(int32_t)(uint32_t)val;
    REG_STORE(HOLE_RD_OFF, (uint64_t)sval);
    return MEM_OK;
}

uint64_t stencil_ldrsh(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 2, &val) != 0) return MEM_FAULT;
    int64_t sval = (int64_t)(int16_t)(uint16_t)val;
    REG_STORE(HOLE_RD_OFF, (uint64_t)sval);
    return MEM_OK;
}

uint64_t stencil_ldrsb(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 1, &val) != 0) return MEM_FAULT;
    int64_t sval = (int64_t)(int8_t)(uint8_t)val;
    REG_STORE(HOLE_RD_OFF, (uint64_t)sval);
    return MEM_OK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * Stores (via helper function pointer)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_str64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt, 8) != 0 ? MEM_FAULT : MEM_OK;
}

uint64_t stencil_str32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt & 0xFFFFFFFF, 4) != 0 ? MEM_FAULT : MEM_OK;
}

uint64_t stencil_str16(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt & 0xFFFF, 2) != 0 ? MEM_FAULT : MEM_OK;
}

uint64_t stencil_str8(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt & 0xFF, 1) != 0 ? MEM_FAULT : MEM_OK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * Conditional select — additional variants
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_csinv(uint64_t* regs, uint8_t* mem) {
    uint32_t nzcv = *(uint32_t*)((char*)regs + NZCV_OFF);
    /* HOLE_IMM carries a 16-bit taken-mask, not the raw condition code --
     * see the aliasing warning in common.h. Decoding `cond` arithmetically
     * here is miscompiled for EQ: the compiler knows `&HOLE_IMM != NULL`, so
     * on the `cond >> 1 == 0` path it can prove `cond == 1` and fold the
     * `cond & 1` inversion to always-taken, turning EQ into NE. Every
     * condition's mask is non-zero, so the same assumption is harmless here.
     * Same lookup as stencil_bcond. */
    uint64_t cond_mask = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint32_t nzcv_idx = (nzcv >> 28) & 0xF;
    int taken = (int)((cond_mask >> nzcv_idx) & 1);
    REG_STORE(HOLE_RD_OFF, taken ? rn : ~rm);
    PRESERVE_MEM();
}


void stencil_csneg(uint64_t* regs, uint8_t* mem) {
    uint32_t nzcv = *(uint32_t*)((char*)regs + NZCV_OFF);
    /* HOLE_IMM carries a 16-bit taken-mask, not the raw condition code --
     * see the aliasing warning in common.h. Decoding `cond` arithmetically
     * here is miscompiled for EQ: the compiler knows `&HOLE_IMM != NULL`, so
     * on the `cond >> 1 == 0` path it can prove `cond == 1` and fold the
     * `cond & 1` inversion to always-taken, turning EQ into NE. Every
     * condition's mask is non-zero, so the same assumption is harmless here.
     * Same lookup as stencil_bcond. */
    uint64_t cond_mask = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rm = REG_LOAD(HOLE_RM_OFF);
    uint32_t nzcv_idx = (nzcv >> 28) & 0xF;
    int taken = (int)((cond_mask >> nzcv_idx) & 1);
    REG_STORE(HOLE_RD_OFF, taken ? rn : (uint64_t)(-(int64_t)rm));
    PRESERVE_MEM();
}


/* ═══════════════════════════════════════════════════════════════════════════
 * Unscaled loads/stores (LDUR/STUR)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_ldur64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    int64_t imm = (int64_t)(intptr_t)HOLE_IMM;
    uint64_t addr = rn + (uint64_t)imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 8, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val);
    return MEM_OK;
}

uint64_t stencil_ldur32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    int64_t imm = (int64_t)(intptr_t)HOLE_IMM;
    uint64_t addr = rn + (uint64_t)imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t val;
    if (mr(mem, addr, 4, &val) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RD_OFF, val & 0xFFFFFFFF);
    return MEM_OK;
}

uint64_t stencil_stur64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    int64_t imm = (int64_t)(intptr_t)HOLE_IMM;
    uint64_t addr = rn + (uint64_t)imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt, 8) != 0 ? MEM_FAULT : MEM_OK;
}

uint64_t stencil_stur32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    int64_t imm = (int64_t)(intptr_t)HOLE_IMM;
    uint64_t addr = rn + (uint64_t)imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    return mw(mem, addr, rt & 0xFFFFFFFF, 4) != 0 ? MEM_FAULT : MEM_OK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * TBZ/TBNZ (test bit and branch)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_tbz(uint64_t* regs, uint8_t* mem) {
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t bit = (uint64_t)(uintptr_t)HOLE_SHAMT;
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    *(uint64_t*)((char*)regs + PC_OFF) = ((rt >> bit) & 1) == 0 ? target : next_pc;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_tbnz(uint64_t* regs, uint8_t* mem) {
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t bit = (uint64_t)(uintptr_t)HOLE_SHAMT;
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    *(uint64_t*)((char*)regs + PC_OFF) = ((rt >> bit) & 1) != 0 ? target : next_pc;
    return EXIT_END_OF_BLOCK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * SVC (supervisor call — exits block with EXIT_SYSCALL)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_svc(uint64_t* regs, uint8_t* mem) {
    return EXIT_SYSCALL;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * Load/Store Pair (LDP/STP) — via helper function pointers
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_ldp64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t v1, v2;
    /* Both halves are read before either register is written, so a fault on
       the second word leaves Rt untouched -- the same all-or-nothing shape
       the interpreter has in execute/ldst.rs. */
    if (mr(mem, addr, 8, &v1) != 0) return MEM_FAULT;
    if (mr(mem, addr + 8, 8, &v2) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RT_OFF, v1);
    REG_STORE(HOLE_RT2_OFF, v2);
    return MEM_OK;
}

uint64_t stencil_ldp32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t v1, v2;
    if (mr(mem, addr, 4, &v1) != 0) return MEM_FAULT;
    if (mr(mem, addr + 4, 4, &v2) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RT_OFF, v1 & 0xFFFFFFFF);
    REG_STORE(HOLE_RT2_OFF, v2 & 0xFFFFFFFF);
    return MEM_OK;
}

/* LDPSW — load pair of signed words. Each 32-bit word is sign-extended to
 * 64 bits, unlike stencil_ldp32 which zero-extends. The decoder folds LDPSW
 * into Opcode::Ldp with sf=0 and records the signedness in `signed_load`, so
 * dispatching on sf alone silently picks the zero-extending template
 * (issue #678). */
uint64_t stencil_ldpsw(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_read_fn mr = GET_MEM_READ(regs);
    uint64_t v1, v2;
    if (mr(mem, addr, 4, &v1) != 0) return MEM_FAULT;
    if (mr(mem, addr + 4, 4, &v2) != 0) return MEM_FAULT;
    REG_STORE(HOLE_RT_OFF, (uint64_t)(int64_t)(int32_t)(uint32_t)v1);
    REG_STORE(HOLE_RT2_OFF, (uint64_t)(int64_t)(int32_t)(uint32_t)v2);
    return MEM_OK;
}

/* STP — a fault on the second word leaves the first already committed, which
 * is what the interpreter does too. The engine replays the instruction, so a
 * store pair that straddles a mapping boundary writes its first word twice;
 * harmless for RAM, and the interpreter has the same exposure for MMIO. */
uint64_t stencil_stp64(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt1 = REG_LOAD(HOLE_RT_OFF);
    uint64_t rt2 = REG_LOAD(HOLE_RT2_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    if (mw(mem, addr, rt1, 8) != 0) return MEM_FAULT;
    return mw(mem, addr + 8, rt2, 8) != 0 ? MEM_FAULT : MEM_OK;
}

uint64_t stencil_stp32(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t rt1 = REG_LOAD(HOLE_RT_OFF);
    uint64_t rt2 = REG_LOAD(HOLE_RT2_OFF);
    uint64_t imm = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t addr = rn + imm;
    mem_write_fn mw = GET_MEM_WRITE(regs);
    if (mw(mem, addr, rt1 & 0xFFFFFFFF, 4) != 0) return MEM_FAULT;
    return mw(mem, addr + 4, rt2 & 0xFFFFFFFF, 4) != 0 ? MEM_FAULT : MEM_OK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * Branches (terminators — return exit code)
 * ═══════════════════════════════════════════════════════════════════════════ */

uint64_t stencil_b(uint64_t* regs, uint8_t* mem) {
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    *(uint64_t*)((char*)regs + PC_OFF) = target;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_bl(uint64_t* regs, uint8_t* mem) {
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    /* X30 = return address */
    *(uint64_t*)((char*)regs + 30 * 8) = next_pc;
    *(uint64_t*)((char*)regs + PC_OFF) = target;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_br(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    *(uint64_t*)((char*)regs + PC_OFF) = rn;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_blr(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    *(uint64_t*)((char*)regs + 30 * 8) = next_pc;
    *(uint64_t*)((char*)regs + PC_OFF) = rn;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_ret(uint64_t* regs, uint8_t* mem) {
    uint64_t rn = REG_LOAD(HOLE_RN_OFF);
    *(uint64_t*)((char*)regs + PC_OFF) = rn;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_cbz(uint64_t* regs, uint8_t* mem) {
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    *(uint64_t*)((char*)regs + PC_OFF) = (rt == 0) ? target : next_pc;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_cbnz(uint64_t* regs, uint8_t* mem) {
    uint64_t rt = REG_LOAD(HOLE_RT_OFF);
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);
    *(uint64_t*)((char*)regs + PC_OFF) = (rt != 0) ? target : next_pc;
    return EXIT_END_OF_BLOCK;
}

uint64_t stencil_bcond(uint64_t* regs, uint8_t* mem) {
    /*
     * Simplified BCond: the field extraction pre-evaluates the condition
     * and passes the result as HOLE_IMM (1=taken, 0=not-taken).
     *
     * WAIT — we can't pre-evaluate because NZCV is a runtime value!
     * Instead, we use a bitmask approach: pack the 4 NZCV bits into a
     * 4-bit index and use a 16-bit bitmask per condition to look up
     * taken/not-taken. The bitmask is passed as HOLE_IMM.
     *
     * For condition code `cc`, the bitmask has bit[nzcv_4bit] set if
     * that NZCV combination means "taken" for this condition.
     */
    uint32_t nzcv = *(uint32_t*)((char*)regs + NZCV_OFF);
    uint64_t cond_mask = (uint64_t)(uintptr_t)HOLE_IMM;
    uint64_t target = LOAD_HOLE_64(HOLE_TARGET);
    uint64_t next_pc = LOAD_HOLE_64(HOLE_NEXT_PC);

    /* Extract NZCV as a 4-bit index: N=bit3, Z=bit2, C=bit1, V=bit0 */
    uint32_t nzcv_idx = (nzcv >> 28) & 0xF;

    /* Lookup: is bit `nzcv_idx` set in the condition mask? */
    int taken = (cond_mask >> nzcv_idx) & 1;

    *(uint64_t*)((char*)regs + PC_OFF) = taken ? target : next_pc;
    return EXIT_END_OF_BLOCK;
}

/* ═══════════════════════════════════════════════════════════════════════════
 * System — NOP (passthrough)
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_nop(uint64_t* regs, uint8_t* mem) {
    /* intentionally empty */
    PRESERVE_MEM();
}



/* ═══════════════════════════════════════════════════════════════════════════
 * Flag-setting — W forms
 *
 * ADDS/SUBS/ANDS with sf=0 compute every flag over 32 bits: N is bit 31, Z is
 * "the low 32 bits are zero", and C/V come from a 32-bit add or subtract. The
 * X templates above capture the host flags of a 64-bit `addq`/`subq`, which is
 * a different question, so the lookup rejected every sf=0 form as `w-register`
 * rather than miscompile it — 625 of 2935 JIT fallbacks on an L4Re boot (#714).
 *
 * The templates below are the X ones with the width changed: `addl`/`subl` on
 * 32-bit operands put SF at bit 31, set ZF from the 32-bit result, and produce
 * CF/OF for the 32-bit operation — exactly ARM's W-form NZCV.
 *
 * Each stores a zero-extended u32, so the compiler's W-rezero epilogue
 * (`needs_w_rezero`, compiler.rs) stays a harmless no-op, and each keeps the
 * X templates' `Rd != XZR` guard so `CMP`/`TST` leave XZR at zero.
 *
 * The destroyed operand is `"+r"` rather than the X templates' input-only
 * `"r"`: the asm clobbers it, and telling the compiler so costs nothing here.
 * ═══════════════════════════════════════════════════════════════════════════ */

void stencil_adds_imm_w(uint64_t* regs, uint8_t* mem) {
    uint32_t rn = (uint32_t)REG_LOAD(HOLE_RN_OFF);
    uint32_t imm = (uint32_t)(uint64_t)(uintptr_t)HOLE_IMM;
    uint32_t result = rn + imm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, (uint64_t)result);

    uint32_t nzcv;
    uint32_t scratch = rn;
    __asm__ volatile(
        "addl %[imm_val], %[scratch]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        /* Build NZCV: N=bit31(result), Z=ZF, C=CF, V=OF */
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"          /* SF → N */
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1:\n\t"
        "bt $6, %%eax\n\t"          /* ZF → Z */
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2:\n\t"
        "bt $0, %%eax\n\t"          /* CF → C */
        "jnc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3:\n\t"
        "bt $11, %%eax\n\t"         /* OF → V */
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv), [scratch] "+r"(scratch)
        : [imm_val] "r"(imm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_subs_imm_w(uint64_t* regs, uint8_t* mem) {
    uint32_t rn = (uint32_t)REG_LOAD(HOLE_RN_OFF);
    uint32_t imm = (uint32_t)(uint64_t)(uintptr_t)HOLE_IMM;
    uint32_t result = rn - imm;
    /* Skip the write when Rd is XZR (the CMP alias) — see stencil_subs_imm. */
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, (uint64_t)result);

    uint32_t nzcv;
    uint32_t scratch = rn;
    __asm__ volatile(
        "subl %[imm_val], %[scratch]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1:\n\t"
        "bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2:\n\t"
        "bt $0, %%eax\n\t"          /* CF → invert for ARM C */
        "jc 3f\n\t"                 /* CF=1 means borrow → ARM C=0 */
        "orl $0x20000000, %[nzcv]\n\t"
        "3:\n\t"
        "bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv), [scratch] "+r"(scratch)
        : [imm_val] "r"(imm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_adds_reg_w(uint64_t* regs, uint8_t* mem) {
    uint32_t rn = (uint32_t)REG_LOAD(HOLE_RN_OFF);
    uint32_t rm = (uint32_t)REG_LOAD(HOLE_RM_OFF);
    uint32_t result = rn + rm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, (uint64_t)result);

    uint32_t nzcv;
    uint32_t scratch = rn;
    __asm__ volatile(
        "addl %[rm_val], %[scratch]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1: bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2: bt $0, %%eax\n\t"
        "jnc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3: bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv), [scratch] "+r"(scratch)
        : [rm_val] "r"(rm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_subs_reg_w(uint64_t* regs, uint8_t* mem) {
    uint32_t rn = (uint32_t)REG_LOAD(HOLE_RN_OFF);
    uint32_t rm = (uint32_t)REG_LOAD(HOLE_RM_OFF);
    uint32_t result = rn - rm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, (uint64_t)result);

    uint32_t nzcv;
    uint32_t scratch = rn;
    __asm__ volatile(
        "subl %[rm_val], %[scratch]\n\t"
        "pushfq\n\t"
        "popq %%rax\n\t"
        "xorl %[nzcv], %[nzcv]\n\t"
        "bt $7, %%eax\n\t"
        "jnc 1f\n\t"
        "orl $0x80000000, %[nzcv]\n\t"
        "1: bt $6, %%eax\n\t"
        "jnc 2f\n\t"
        "orl $0x40000000, %[nzcv]\n\t"
        "2: bt $0, %%eax\n\t"
        "jc 3f\n\t"
        "orl $0x20000000, %[nzcv]\n\t"
        "3: bt $11, %%eax\n\t"
        "jnc 4f\n\t"
        "orl $0x10000000, %[nzcv]\n\t"
        "4:\n\t"
        : [nzcv] "=&r"(nzcv), [scratch] "+r"(scratch)
        : [rm_val] "r"(rm)
        : "rax", "cc", "memory"
    );
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}


void stencil_ands_imm_w(uint64_t* regs, uint8_t* mem) {
    /* ANDS Wd, Wn, #imm: C and V are always zero, so only N and Z separate
     * this from the X template — and only N actually differs, since the W-form
     * bitmask immediate has a clear upper half that zeroes it in the result
     * either way. N is bit 31 here, not bit 63. */
    uint32_t rn = (uint32_t)REG_LOAD(HOLE_RN_OFF);
    uint32_t imm = (uint32_t)LOAD_HOLE_64(HOLE_IMM);
    uint32_t result = rn & imm;
    if ((uintptr_t)HOLE_RD_OFF != XZR_OFF) REG_STORE(HOLE_RD_OFF, (uint64_t)result);

    uint32_t nzcv = 0;
    if (result & (1U << 31)) nzcv |= 0x80000000;
    if (result == 0) nzcv |= 0x40000000;
    *(uint32_t*)((char*)regs + NZCV_OFF) = nzcv;
    PRESERVE_MEM();
}
