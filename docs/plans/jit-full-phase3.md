# Full JIT plan: phase 3

**Created:** 2026-12-20
**Goal:** every AArch64 instruction runs as compiled code, through an optimizing
IR, at 500+ MIPS in full-system (FS) mode, with the same guest-visible results as
the interpreter.
**Follows:** [JIT throughput plan, phases 0-2](jit-fs-throughput-phase0-2.md). Its
invariants, session protocol, checks and measuring rules apply here unchanged.

## What "full JIT" means

1. **Coverage.** No instruction is interpreted because the JIT cannot compile it.
   An instruction is compiled in one of two ways:
   - **native**: lowered to host instructions;
   - **call**: the block calls the interpreter's function for that one
     instruction and carries on.
2. **Code quality.** Blocks go through an IR with register allocation, so guest
   registers stay in host registers and unused flags are never computed.

The interpreter stays, as the reference for tests and for cold paths: replaying a
faulting access, delivering an interrupt, idling, and debugging.

Not in scope: running vCPUs on several host threads, background compilation
(both break determinism), hosts other than x86-64, and speeding up
`IntervalTiming` or `AccurateTiming` runs.

## Starting point (2026-12-20)

| | |
|---|---|
| Opcodes the decoder knows | 323 |
| Opcodes the dynasm backend mentions | 121 |
| Missing, largest groups | SIMD, scalar floating point, exclusives and LSE atomics, pointer authentication, CRC and crypto |
| Host registers holding guest state | 10, fixed for every block (`DEFAULT_BINDING` in `regs.rs`) |
| Optimizer | none; a few instruction pairs are fused |
| FS speed target when phase 2 ends | 250-450 MIPS |
| QEMU 11.1 TCG, same workload | ~1000 MIPS |

## Status

Update this table in the same commit as the work it describes.

| Task | What | Depends on | Size (new lines) | Issue | Status |
|---|---|---|---|---|---|
| 3.0 | Entry check | 2.5 | - | pending | todo |
| 3.1 | Floating point in the interpreter follows the architecture | - | ~800 | pending | todo |
| 3.2 | JIT and interpreter share one register image | 1.2 | ~500 | pending | todo |
| 3.3 | Every opcode compiles, by call if not natively | 3.2 | ~400 | pending | todo |
| 3.4 | IR and IR evaluator | 3.0 | ~1200 | pending | todo |
| 3.5 | AArch64 integer front end | 3.4 | ~1500 | pending | todo |
| 3.6 | x86-64 back end with register allocation | 3.4 | ~2000 | pending | todo |
| 3.7 | IR becomes the hot tier for integer code | 3.3, 3.5, 3.6 | ~400 | pending | todo |
| 3.8 | Optimization passes | 3.7 | ~600 | pending | todo |
| 3.9 | Native SIMD and floating point | 3.1, 3.7 | ~2000 | pending | todo |
| 3.10 | Native atomics and system registers | 3.7 | ~500 | pending | todo |
| 3.11 | Superblocks | 3.8 | ~600 | pending | todo |
| 3.12 | Phase 3 gate | all above | - | pending | todo |
| 3.13 | Remove the replaced back ends | 3.12 | deletes | pending | todo |

Sizes are estimates. 3.1, 3.2 and 3.3 are worth doing even if 3.0 says no to the
IR: they improve correctness and coverage on the existing backend.

## Design

```
guest words -> decoder -> front end -> IR -> passes -> allocator -> x86-64 -> code arena
                                        |
                                        +-> IR evaluator (tests only)
```

### IR

- One linear list of operations per block. Each value is assigned once. Types:
  `i32`, `i64`, `v128`.
- Guest registers are read and written with `get`/`set` operations, so the passes
  can see which reads and writes are redundant.
- Flags are one value made by an operation such as `flags_sub64(a, b)` and used
  by `cond(flags, cc)`. The back end computes NZCV only if something reads it.
- A memory operation carries size, sign extension and ordering. It becomes the
  inline TLB check of task 1.1, with the slow path placed after the block.
- `call_insn(n)` runs guest instruction `n` through the interpreter's function.
  It lets a front end start complete and become native one opcode at a time.

### Precise faults

Operations that can leave the block (memory access, `call_insn`, budget check)
carry a **snapshot**: the guest PC, the number of instructions retired, and where
each changed guest register lives. Only the exit path writes those registers
back, so the fast path pays nothing.

### Translation context

Some state changes what an instruction means: exception level, stack pointer
bank, SIMD and floating-point traps, and floating-point rounding mode. Put it in
one context word and make it part of the block key, next to the physical page from
task 0.4. An instruction that changes the context ends its block.

### Block edges

All blocks keep the phase 2 register binding at entry and exit. IR blocks and
dynasm blocks can then jump to each other while both exist. Inside a block the
allocator is free to use every register.

### Code locations

| Part | Path in `framework/helm-jit/src/` |
|---|---|
| IR types, builder, evaluator, passes | `ir/` |
| AArch64 front end | `front/aarch64/` |
| Allocator and x86-64 emitter | `x64/` |

`dynasm-rs` stays as the assembler; it accepts host registers chosen at run time.

## Tasks

### 3.0 Entry check

- Profile the phase 2 build on a Linux boot and on the benchmark. Split time into
  generated code, memory slow path, dispatcher, calls into the interpreter, and
  compilation.
- **Continue with 3.4** if generated code is the largest part. Otherwise fix the
  largest part first and record the profile here.

### 3.1 Floating point in the interpreter follows the architecture

- **Defect:** the interpreter is the reference, but its floating point is not
  architectural. `FPCR` and `FPSR` are only stored and returned by `MRS`/`MSR`, so
  rounding mode, flush-to-zero, default NaN and the exception flags have no
  effect. `FMAX` returns the number when only the first operand is NaN, because
  it is written as `if rn >= rm { rn } else { rm }`; `FMIN` does the same.
- **Change:** fix the interpreter first. A JIT that copies these results would
  have to be changed twice.
- **Files:** `runtime/helm-arch/src/aarch64/execute/`.
- **Tests:** NaN, signed zero, subnormal and rounding cases per operation, with
  expected values from the Arm pseudocode or QEMU, not from Helm.

### 3.2 JIT and interpreter share one register image

- Today state is copied between `Aarch64ArchState` and a flat array. Compiled
  code should address `Aarch64ArchState` directly, with field offsets taken from
  `offset_of!`. JIT-only slots (retired count, helper pointers) move to a separate
  struct.
- A call into the interpreter then costs a register spill, not a copy of the whole
  state. That is what makes 3.3 affordable.
- The stack pointer bank comes from the translation context.
- If task 1.2 has not started when you read this, do it this way there instead.

### 3.3 Every opcode compiles

- For an opcode with no native form, emit: spill, set PC, call the interpreter's
  FS or SE step for that instruction, reload.
- End the block afterwards if the instruction can change PC, the translation
  context, address translation, interrupt masking or code. Everything else
  continues in the block.
- **Test:** a table over all opcodes, so that a new one added to the decoder
  fails the test until someone classifies it.
- **Accept:** the reject histogram of a Linux boot is empty.

### 3.4 IR and IR evaluator

- Build the types, a builder, a text dump, a checker (each value defined once and
  before use, types agree) and an evaluator that runs a block in plain Rust.
- The evaluator is what separates front-end bugs from back-end bugs.

### 3.5 AArch64 integer front end

- Start with `call_insn` for everything. Then convert in this order: moves and
  arithmetic, logic and shifts, branches and conditionals, loads and stores,
  multiply and divide, bit-field operations.
- **Test per opcode:** random operands and register numbers, including `XZR`, `SP`
  and equal source and destination, in both W and X forms. Interpreter and
  evaluator must agree. Use a fixed seed and print it on failure.

### 3.6 x86-64 back end

- Linear-scan allocation over one block. Hints for the fixed registers at block
  edges, for `rcx` in shifts and for `rax`/`rdx` in multiply and divide.
- Spill to the guest register's own field where possible, so a spill is also the
  write-back.
- Slow paths and fault exits go after the block body.
- **Test:** the 3.5 corpus as evaluator against host code, plus blocks with more
  live values than host registers.

### 3.7 IR becomes the hot tier for integer code

- Compile with dynasm first, and recompile through the IR after a fixed number of
  executions. This replaces the stencil-to-dynasm promotion.
- Count executions in guest instructions, never in time, so tier changes happen at
  the same point in every run.
- Keep a switch that forces each tier, for comparison and bisecting.
- **Accept:** the 0.7 differential tests and the Linux boot pass with the IR tier
  forced on for every block.

### 3.8 Optimization passes

In this order, each behind a switch and measured on its own:

1. drop `set` operations that are overwritten before any exit can see them;
2. reuse earlier `get` results;
3. fold constants, including addresses built by `ADRP` + `ADD`;
4. drop unused values, flags above all;
5. fold address arithmetic into x86 addressing modes.

Never remove, merge or reorder guest memory accesses: they can fault or reach a
device.

### 3.9 Native SIMD and floating point

- Order by how often each opcode appears in the call histogram of a Linux boot and
  a user-space workload. Expect `LDP`/`STP`/`LDR`/`STR` of Q registers, `MOVI`,
  `DUP`, `CMEQ`, `AND`, `ORR`, `UMAXV` first: they carry `memcpy` and `strlen`.
- Use host floating point only when results are sure to match: round-to-nearest,
  no flush-to-zero, no NaN operand or result. Otherwise call.
- Check for AVX2 at start-up and fall back to calls without it.
- Rare opcodes (SM3, SM4, SHA-3, complex arithmetic) can stay as calls for good.

### 3.10 Native atomics and system registers

- `LDXR`/`STXR` and LSE atomics: vCPUs take turns on one host thread, so plain
  loads and stores are enough. Keep the exclusive monitor exact.
- Native reads of `TPIDR_*`, `SP_EL0`, `CurrentEL`, `NZCV`, `DAIF`.
- `CNTVCT_EL0` must be exact inside a block: compute it from the counter at entry
  plus the instructions retired so far.

### 3.11 Superblocks

- Join hot blocks along the usual path into one unit with side exits, on one guest
  page in FS. Most of the gain is in loops: their registers stay allocated across
  iterations.
- This replaces the trace recorder and compiler in `trace/`, which are off in FS.

### 3.12 Phase 3 gate

- FS benchmark at 500 MIPS or more.
- Linux boot: same console output as the interpreter, no instruction rejected, and
  at least 95% of retired instructions native.
- A long differential run: compare registers and memory with the interpreter at
  fixed instruction counts across the whole boot.
- Boot time no worse than at the end of phase 2. If it is, compilation costs more
  than it saves: raise the promotion threshold.
- All checks green.

### 3.13 Remove the replaced back ends

- Remove the AArch64 stencil backend and the trace compiler. Keep dynasm as the
  quick first tier only if removing it makes the Linux boot slower.
- The RISC-V backends stay until a RISC-V front end for the IR exists.

## Finding miscompiles

This is the main risk of phase 3. Every layer can be checked on its own:

| Compare | Catches |
|---|---|
| interpreter and IR evaluator | front-end bugs |
| evaluator before and after a pass | pass bugs |
| evaluator and host code | allocator and emitter bugs |
| whole guest, at fixed instruction counts | chaining, invalidation and interrupt bugs |

When a whole-guest comparison fails, bisect by block number: compile the first N
blocks through the IR and the rest with dynasm. Determinism makes this reliable.
Add a unit test for the guilty operation before fixing it.

## Decisions needed

| Decision | Recommendation | Why |
|---|---|---|
| Own back end or Cranelift | Own | Chained jumps that get patched, fault snapshots, the fixed registers at block edges and the instruction budget all need control that a general compiler makes difficult. Cranelift would save much of 3.6 but adds a large dependency. Its compile time here has not been measured. |
| Run the IR work at all | Decide at 3.0 | Phase 2 may already be fast enough for Helm's use. |

## Risks

- **Compile time.** A boot runs a lot of code a few times. The promotion threshold
  decides whether the IR pays off.
- **Two register images during 3.2.** Convert dynasm and stencil in one change, or
  the old copy and the new offsets will disagree.
- **Floating-point corner cases.** Without 3.1 the differential tests will agree on
  wrong answers.
- **Code size.** Superblocks duplicate code; watch how often the arena is flushed.

## Session log

### 2026-12-20

- Wrote this plan. Nothing is started; phase 0 is in progress.
