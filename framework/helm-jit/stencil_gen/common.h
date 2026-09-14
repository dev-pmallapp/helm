/*
 * common.h — Shared macros and hole symbol declarations for stencil functions.
 *
 * Each "hole" is an extern char[] symbol. When the C compiler references it,
 * it generates an R_X86_64_32S relocation in the .o file. The build.rs
 * pipeline maps these symbol names to HoleKind variants and records the
 * relocation offsets.
 *
 * The stencil calling convention matches the JIT block ABI:
 *   rdi = pointer to flat register array [u64; N]
 *   rsi = pointer to FlatMem (passed to memory helpers)
 *   return value in rax = exit code
 */

#ifndef HELM_STENCIL_COMMON_H
#define HELM_STENCIL_COMMON_H

#include <stdint.h>

/* ── Hole symbol declarations ────────────────────────────────────────────── */

/* Register offset holes — patched to byte offset = reg_index * 8 */
extern char HOLE_RD_OFF[];
extern char HOLE_RN_OFF[];
extern char HOLE_RM_OFF[];
extern char HOLE_RA_OFF[];
extern char HOLE_RT_OFF[];
extern char HOLE_RT2_OFF[];

/* ── WARNING: hole values are addresses to the C compiler ────────────────
 *
 * Every HOLE_* is an `extern char[]`, so the compiler treats a use of it as
 * the address of an object and is entitled to assume that address is NOT
 * NULL. Any template that *branches* on a hole value therefore gets that
 * assumption folded into its generated code, and a hole later patched with 0
 * takes the wrong branch.
 *
 * This is not hypothetical: the conditional-select stencils decoded the ARM
 * condition code arithmetically, and on the `cond >> 1 == 0` path the
 * compiler combined that with `cond != 0` to prove `cond == 1`, hard-coding
 * the `cond & 1` inversion. Every `CSEL/CSINC/CSINV/CSNEG ..., EQ` silently
 * became `..., NE`, which broke L4Re FS boot (issue #678).
 *
 * Rule: a hole value may be used in arithmetic freely, but if a template
 * needs to *decide* something from it, pass a pre-computed value that is
 * never zero (see `cond_to_bitmask` in fields/aarch64.rs) or make the value
 * opaque to the optimiser.
 */

/* Immediate holes */
extern char HOLE_IMM[];      /* zero-extended immediate */
extern char HOLE_SIMM[];     /* signed immediate (pre/post-index) */
extern char HOLE_SHAMT[];    /* shift amount */

/* Address holes */
extern char HOLE_TARGET[];   /* branch target (absolute guest PC) */
extern char HOLE_NEXT_PC[];  /* fallthrough PC */

/* Helper function pointer holes (kept for reference; stencils now load
 * function pointers from fixed register-array slots instead to avoid
 * PLT32 reach issues with mmap'd code). */
extern char HOLE_MEM_READ[];
extern char HOLE_MEM_WRITE[];

/* ── Register access macros ──────────────────────────────────────────────
 *
 * These use the hole symbols as byte offsets into the register array.
 * Example: REG_LOAD(HOLE_RN_OFF) loads the register at the patched offset.
 */

#define REG_LOAD(hole)       (*(uint64_t*)((char*)regs + (uintptr_t)(hole)))
#define REG_STORE(hole, val) (*(uint64_t*)((char*)regs + (uintptr_t)(hole)) = (val))

/* ── Exit codes (must match block.rs) ────────────────────────────────────── */

#define EXIT_END_OF_BLOCK 0
#define EXIT_SYSCALL      1
#define EXIT_EXCEPTION    2

/* ── Memory-access status (returned by load/store stencils) ──────────────
 *
 * Every stencil that touches guest memory returns one of these in rax.  The
 * block compiler wraps such a stencil in a trampoline that tests the return
 * value and, on MEM_FAULT, exits the block with EXIT_EXCEPTION and the PC of
 * the faulting instruction so the engine can deliver a data abort.  A stencil
 * that swallows the helper's status instead lets the guest run on past a
 * fault that never reached its handler (issue #698).
 *
 * A faulting access must leave no architectural trace: return MEM_FAULT
 * *before* writing the destination register.  `Stencil::can_fault` in
 * build.rs lists the templates that follow this contract; only those get the
 * return-value check, so a plain `void` stencil's garbage rax is never read
 * as a fault.
 */
#define MEM_OK    0
#define MEM_FAULT 1

/* ── Memory helper types ─────────────────────────────────────────────────── */

typedef uint64_t (*mem_read_fn)(uint8_t* mem, uint64_t addr, uint32_t size, uint64_t* out);
typedef uint64_t (*mem_write_fn)(uint8_t* mem, uint64_t addr, uint64_t val, uint32_t size);

/* PC slot offset (AArch64: slot 32, RISC-V: slot 32) */
#define PC_OFF (32 * 8)

/* NZCV slot offset (AArch64 only: slot 33) */
#define NZCV_OFF (33 * 8)

/* XZR slot offset (AArch64 only: slot 34) */
#define XZR_OFF (34 * 8)

/* ── Helper function pointer slots in the register array ─────────────────
 *
 * The engine populates these slots before entering the JIT loop.
 * Stencil load/store functions read the 64-bit function pointer from
 * the register array and use an indirect call (call *rax). This avoids
 * R_X86_64_PLT32 relocations that have only ±2GB reach.
 */
#define JIT_MEM_READ_OFF  (46 * 8)  /* slot 46 */
#define JIT_MEM_WRITE_OFF (47 * 8)  /* slot 47 */

/* Load helper function pointer from register array */
#define GET_MEM_READ(regs)  ((mem_read_fn)(*(uint64_t*)((char*)(regs) + JIT_MEM_READ_OFF)))
#define GET_MEM_WRITE(regs) ((mem_write_fn)(*(uint64_t*)((char*)(regs) + JIT_MEM_WRITE_OFF)))

/* ── 64-bit hole load (R_X86_64_64 via movabsq) ──────────────────────────
 *
 * Forces the compiler to emit `movabsq $HOLE_X, %reg` (10 bytes, full 64-bit
 * immediate) instead of a 32-bit `mov $HOLE_X, %eax`. The build script picks
 * up the R_X86_64_64 reloc and emits RelocKind::Abs64.
 *
 * Use for branch targets / next-PC values in FS mode where guest PCs live in
 * kernel address space (e.g. `0xFFFF_xxxx_xxxx`) and won't fit signed-32.
 *
 * The expression form keeps it usable inside `? :` and assignments without
 * forcing a separate temporary in the source.
 */
#define LOAD_HOLE_64(hole) __extension__ ({                                 \
    uint64_t _v;                                                            \
    __asm__("movabsq $" #hole ", %0" : "=r"(_v));                          \
    _v;                                                                     \
})

/* ── Preserve rsi (mem pointer) across chained stencils ──────────────────
 *
 * Leaf stencils are chained by stripping their trailing `ret` and
 * concatenating bodies.  The `mem` argument lives in rsi and must survive
 * all bodies so that subsequent load/store stencils can use it.
 *
 * Stencils that do NOT reference `mem` must call PRESERVE_MEM() once (at
 * the end is sufficient) so the compiler keeps rsi live.
 */
#define PRESERVE_MEM() __asm__ volatile("" : : "D"(regs), "S"(mem))

#endif /* HELM_STENCIL_COMMON_H */
