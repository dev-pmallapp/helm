// Entry: x0 = number of rounds (0 = forever). Spins at `done` when finished, so
// that a run of any longer length ends in the same state.
    .globl _start
    .section .text.start, "ax"
_start:
    mov     x20, x0
#ifdef FS
    // Identity-map the first 2 GiB with 1 GiB blocks, 39-bit VA, 4 KiB granule.
    adrp    x0, l1_table
    mov     x1, #0x401              // block, AF
    str     x1, [x0]
    ldr     x1, =0x40000401
    str     x1, [x0, #8]
    msr     ttbr0_el1, x0
    mov     x1, #0xff               // attr 0: normal, write-back
    msr     mair_el1, x1
    ldr     x1, =0x200803519        // T0SZ=25, EPD1, 40-bit PA
    msr     tcr_el1, x1
    isb
    mrs     x1, sctlr_el1
    orr     x1, x1, #1              // M
    msr     sctlr_el1, x1
    isb
#endif
    adrp    x0, stack_top
    mov     sp, x0
    mov     x0, x20
    bl      guest_main
done:
    b       done

    .bss
    .balign 4096
l1_table:
    .skip   4096
    .skip   0x8000
stack_top:
