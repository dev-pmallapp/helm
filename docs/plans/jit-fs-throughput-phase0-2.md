# JIT throughput plan: phases 0-2

**Created:** 2026-12-20
**Goal:** take full-system (FS) AArch64 execution from ~6 MIPS to 250+ MIPS on the
existing dynasm backend, without changing guest-visible behaviour.
**Out of scope:** an IR with register allocation, planned separately in
[phase 3](jit-full-phase3.md). Decide on that only after the phase 2 gate, from
measurements.

This plan is written to be executed over several sessions. Each task is sized to
be finished, tested and committed in one sitting. Start at
[Session protocol](#session-protocol).

## Status

Update this table in the same commit as the work it describes. `committed` means
done and committed, but the GitHub issue still has to be filed.

| Task | What | Depends on | Issue | Status |
|---|---|---|---|---|
| 0.1 | Unlink chained callers when a block is replaced | - | pending | committed |
| 0.2 | Benchmark that really runs the guest, SE and FS | - | pending | committed |
| 0.3 | `jit-stencil` builds alone; CI covers JIT features | - | pending | committed |
| 0.4 | JIT code cache never runs stale code | 0.1 | pending | committed |
| 0.5 | JIT FS memory accesses match the interpreter | - | pending | committed |
| 0.6 | Dynasm is the FS backend | 0.4, 0.5 | pending | committed |
| 0.7 | Phase 0 gate: differential tests and a Linux boot | 0.1-0.6 | pending | committed; speed target missed |
| 0.8 | Dynasm integer, branch and memory code matches the interpreter | - | pending | committed |
| 0.9 | A Linux boot is faster with the JIT than without | 0.8 | pending | committed |
| 1.1 | Inline FS TLB | 0.7 | - | todo |
| 1.2 | Registers stay live between blocks | 0.7 | - | todo |
| 1.3 | Event deadline replaces per-block bookkeeping | 1.2 | - | todo |
| 1.4 | Compile the hottest interpreter-only opcodes | 1.2 | - | todo |
| 1.5 | Phase 1 gate | 1.1-1.4 | - | todo |
| 2.1 | One shared code arena | 1.5 | - | todo |
| 2.2 | Chain every direct branch | 2.1 | - | todo |
| 2.3 | Indirect-branch lookup without leaving JIT code | 2.1, 1.3 | - | todo |
| 2.4 | Chained edges skip the prologue and epilogue | 2.2, 2.3 | - | todo |
| 2.5 | Phase 2 gate and phase 3 decision | 2.1-2.4 | - | todo |

## Baseline (2026-12-20, commit 3f75659)

Integer workload (sort, CRC, memcpy, list walk), CPU time, Ryzen 7 PRO 6850U.
FS and QEMU run with the MMU on.

| | SE | FS |
|---|---|---|
| Interpreter | 23 MIPS | 6 MIPS |
| Tiered JIT (default) | segfault | 6 MIPS |
| Dynasm-only JIT | 194 MIPS | 70 MIPS |
| QEMU 11.1 TCG | not run | ~1000 MIPS |

The workload is small (74 blocks) and has no SIMD. A Linux boot will be slower.

### Where the FS time goes

1. **~97% of instructions are interpreted.** The stencil backend rejects common
   forms (register-offset loads, shifted `ADD`), and every reject interprets up
   to 256 instructions (`interp_fallback_batch_insns`). Stencil blocks also end
   at every load or store.
2. **Dynasm is disabled in FS.** Commit b181e63 did this because the inline TLB
   pointer is null in FS. The emitter now tests for null and calls the helper
   (`dynasm/emit/ldst.rs`, `helper_read`), so that reason no longer holds. Other
   reasons do: see 0.4-0.6.
3. **Every FS block copies the full register file out and back**
   (`commit_aarch64_jit_state` / `rebuild_aarch64_jit_flat_state`, 112 slots),
   then runs `jit_fs_bookkeeping`.
4. **Every FS load and store is a helper call** with a full TLB lookup.
5. **Only taken conditional branches and sequential fall-through chain.** `B`,
   `BL`, `BR`, `BLR` and `RET` always return to the dispatcher, and a block
   compiled after its target is never linked to it.

## Invariants

Every task must keep these true. They outrank speed.

- **The interpreter is the reference.** After the same number of retired
  instructions, guest memory and registers match it.
- **Determinism.** Same inputs, same instruction counts, same interrupt points.
  No wall-clock time, no background compilation thread.
- **Stale code never runs.** A block runs only if the guest PC still translates
  to the physical page it was compiled from, and that page has not been
  invalidated since.
- **Faults are precise.** A faulting access leaves registers and PC as they were
  before that instruction.
- **The JIT stays opt-in.** It bypasses per-instruction timing, probes and
  plugins, so `IntervalTiming` and `AccurateTiming` runs do not get faster.

## Session protocol

**Starting a session**

1. Read the Status table and the last entry of the [Session log](#session-log).
2. `git log --oneline -15` and `git status`. The log beats this document if they
   disagree; fix the document.
3. Run the [checks](#checks). If they are red before you start, that is the first
   thing to resolve.
4. Take the first `todo` task whose dependencies are `done`. Mark it
   `in progress`.

**During a task**

- File the GitHub issue first (CLAUDE.md, hard rule 1), under its Story and Epic.
- Write the failing test, watch it fail for the stated reason, then fix.
- If a task grows past its scope, split it here rather than widening it.

**Ending a session**

- Leave the tree building with the checks green. If a task is unfinished, commit
  only complete steps and describe the rest in the log.
- Update the Status table, and add a Session log entry: what landed, what was
  measured, what is surprising, and the exact next step.

### Checks

```bash
cargo test --workspace
cargo test -p helm-jit --features backend-stencil,backend-dynasm
for f in jit-dynasm jit-stencil jit-tiered; do
  cargo test -p helm-engine --features "$f" || break
done
cargo clippy --workspace --lib --bins -- -D warnings
cargo fmt --all --check
```

`random_sequences_match_the_interpreter` in `helm-jit` runs random instruction
sequences through dynasm and the interpreter. After changing an emitter, also
run it once with other seeds and more rounds: a new opcode or operand pattern
may not occur in the 30,000 rounds of a normal test run.

### Measuring

```bash
cargo bench -p helm-engine --bench jit_mips --features jit-tiered
```

Use it only after 0.2; before that it measures an engine that exits at once.
Compare CPU time, not wall time, when the machine is busy.

## Phase 0: make the existing JIT correct and use it

### 0.1 Unlink chained callers when a block is replaced

- **Defect:** `JitCache::promote()` and the same-PC path of `insert_with_tier()`
  drop the old block while other blocks still hold a `jmp rel32` to it. The
  memory is unmapped and the next chained jump crashes. This is the SE segfault.
- **Change:** call `unlink_block(pc)` before dropping the old block, then
  `link_waiters(pc)` after the new one is in place.
- **Files:** `framework/helm-jit/src/cache.rs`.
- **Test:** chain A to B, promote B, run A; it must execute the new B.

### 0.2 Benchmark that really runs the guest

- **Defect:** `HelmEngine::new` in SE mode has no CPU state until an ELF is
  loaded, so `run()` returns `Unsupported` at once and `jit_mips` reports
  24 billion instructions per second.
- **Change:** run a real guest image in SE and FS, and fail the benchmark when
  the retired count is not the expected one. Report interpreter and JIT rows for
  both modes.
- **Files:** `runtime/helm-engine/benches/`.

### 0.3 `jit-stencil` builds alone; CI covers JIT features

- **Defect:** `--features jit-stencil` does not compile: `jit.rs` uses
  `jit_trace_cache` and `jit_trace_recorder`, which exist only with dynasm. No CI
  job enables a JIT feature, so nothing noticed.
- **Change:** gate the fields on `jit`, add a CI matrix over the three features.
- **Files:** `runtime/helm-engine/src/{lib,jit}.rs`, `.github/workflows/ci.yml`.

### 0.4 JIT code cache never runs stale code

- **Defect:** blocks are keyed by guest virtual PC and nothing ever invalidates
  them. Two processes with code at the same address share translations, and
  modified code keeps running its old translation.
- **Change:**
  - Tag each FS block with its physical page. At dispatch, translate the PC for
    execute and treat a different physical page as a miss. This also makes
    fetch permission faults precise.
  - End FS blocks at a 4 KiB page boundary, so one translation covers the block.
  - In FS, chain only within one page, for the same reason.
  - `IC IVAU` drops the blocks on that physical page; `IC IALLU` and
    `IC IALLUIS` drop everything. `CTR_EL0.DIC` is 0, so guests must issue these.
  - In SE, `mmap`, `munmap`, `mprotect` and `mremap` drop everything.
- **Files:** `helm-jit/src/cache.rs`, `helm-engine/src/{jit,fs,lib}.rs`, and the
  `SYS` handling in `helm-arch`.
- **Tests:** same VA remapped to different code; code patched then `IC IVAU`;
  a patch on another page leaves a block alone.

### 0.5 JIT FS memory accesses match the interpreter

- **Defect:** `jit_fs_mem_read` and `jit_fs_mem_write` skip work that the
  interpreter's `TranslatingMem` does: splitting accesses that cross a page,
  running PCI and virtio work after MMIO writes, dropping decoded instructions on
  the written page, and flushing the TLB after a page-table write.
- **Change:** the engine supplies its own helpers, built on `TranslatingMem`, so
  there is one implementation.
- **Files:** `helm-engine/src/{jit,fs}.rs`, `helm-jit/src/runtime.rs`.
- **Tests:** a store across two pages mapped to non-adjacent frames; a
  page-table store followed by a load through the changed mapping.

### 0.6 Dynasm is the FS backend

- **Change:**
  - In FS, compile with dynasm first. Stencil-only builds keep stencil.
  - In FS, dynasm refuses system and SIMD opcodes. Its versions lack GICv3
    registers, real `AT` walks, `DC ZVA` faults and `CPTR_EL2` traps. They go to
    the interpreter until 1.4.
  - The FS fallback interprets one instruction, not 256, then re-enters the JIT.
  - Rotate vCPUs between blocks. Today only the interpreter schedules them, so a
    guest that stays in the JIT would starve its secondaries.
  - Count the IRQ poll interval in retired instructions, not blocks.
- **Files:** `helm-jit/src/dynasm/mod.rs`, `helm-engine/src/jit.rs`.
- **Tests:** a two-vCPU guest makes progress on both CPUs; system opcodes are
  refused in FS and still compiled in SE.

### 0.7 Phase 0 gate

- FS guest memory and registers match the interpreter at the same instruction
  count.
- Linux boots to the same console output with and without the JIT.
- FS benchmark at least 8x the interpreter (~50 MIPS or more).
- All [checks](#checks) green.

Result, 2026-12-20:

| Criterion | Result |
|---|---|
| Benchmark guest matches the interpreter | yes |
| Linux boot, same console | yes: 186 lines. Both stop where `sha256_ce_transform` uses vector `REV32`, which the interpreter lacks |
| FS benchmark at least 8x the interpreter | **no: 5.2x** (42 against 8.0 MIPS) |
| Linux boot, CPU time | 2.8x (18.5 against 6.5 MIPS) |

The 70 MIPS in the baseline, which the 8x target came from, skipped checks that
0.4-0.6 had to add. Over half of the time now goes to the helper behind each load
and store, which 1.1 replaces. Linux interrupt points differ between the two
runs, so its memory is not compared.

### 0.8 Dynasm integer, branch and memory code matches the interpreter

Found when Linux would not boot under the JIT. The hand-written tests had picked
operands that hid these.

- **Dynasm wrong:** flags of `ANDS`/`BICS` (register); shifted operands of the
  same; `ADCS`/`SBCS` carry; `CSEL` family with a signed condition; `BFM`; `EXTR`
  by 0; `MOVK W`; `ADDS`/`SUBS` immediate from SP; signed loads to a W register;
  `LDPSW`; SIMD store with a register offset; `SDIV` overflow, which killed the
  simulator with `SIGFPE`.
- **Interpreter wrong:** `AND`/`ORR`/`EOR` immediate to SP; `ADDS`/`SUBS`
  immediate from SP; `EXTR` by 0; `LSR`/`ASR`/`BFM` by 0 on X registers;
  `MSUB W` and `REV16 W` upper half; `REV32 X`; `LDTR`/`STTR` decoded with
  writeback; pair accesses that wrap the address space panicked in debug builds.
- **Test:** `random_sequences_match_the_interpreter`, plus a named test per
  defect.

### 0.9 A Linux boot is faster with the JIT than without

The boot first ran slower than the interpreter.

- The block cache held 4096 blocks and, because it was indexed by the low PC
  bits, used about a quarter of them. It compiled 640,000 blocks in 270M
  instructions. It now holds 65,536 behind a mixing hash.
- Insert and evict scanned every entry to fix chained jumps. They now use a map
  from target PC to callers (taken from 2.2).
- `BTI` and the `PACIASP` family, 57% of fallbacks, compile to nothing, as in the
  interpreter.
- Every store scanned a list of all guest page tables, in both engines. A filter
  with one bit per page now goes first; the interpreter gained about 20%.

## Phase 1: remove the per-block and per-access cost

Target: FS at 150-200 MIPS on the benchmark. The same backend reaches 194 in SE,
which has the inline TLB and no per-block state copy, so that is the ceiling.

### 1.1 Inline FS TLB

- A per-vCPU direct-mapped table: `{read_tag, write_tag, host_addend}`, with
  dynasm emitting the compare and the direct access, as `emit_tlb_load` does for
  SE.
- Fill only for RAM. MMIO always takes the helper.
- Leave `write_tag` invalid for pages holding page tables or compiled code, so
  those stores reach the helper and keep 0.4 and 0.5 correct.
- Check alignment so that a page-crossing access misses.
- Flush it wherever `fs.tlb` is flushed, and on any change of EL, `SCTLR`, `TCR`,
  `TTBR` or `HCR`. Put the flush behind one function that does both.
- **Risk:** a missed flush is silent corruption. Add a debug mode that checks
  each hit against a full translation.

### 1.2 Registers stay live between blocks

- Keep one flat register image per vCPU for the whole `run_jit` call. Copy to
  `Aarch64ArchState` only when something reads it: interpreter fallback, IRQ
  delivery, EL change, vCPU switch, return to the caller.
- Skip the SIMD half unless a block touched it.

### 1.3 Event deadline replaces per-block bookkeeping

- Compute the next point at which anything can happen (timer, IRQ poll, vCPU
  quantum, budget) as an instruction count in a flat slot.
- Compiled code subtracts its length and exits at zero. This replaces
  `MAX_CHAIN_BUDGET` and keeps interrupt points deterministic.

### 1.4 Compile the hottest interpreter-only opcodes

- Take the list from the reject histogram of a Linux boot. On 2026-12-20, after
  0.9: `MRS` 58%, `DC ZVA` 20%, `SYS` 6%, exclusives 10%, `MSR` 5%.
- Compile anything with side effects as a call to the interpreter's code, and
  end the block when it can change translation, EL or interrupt masking.

### 1.5 Phase 1 gate

- FS benchmark at 150 MIPS or more; Linux boot still matches.
- Record boot time and MIPS here, with the reject histogram.

## Phase 2: stop returning to the dispatcher

Target: FS at 250-450 MIPS.

### 2.1 One shared code arena

- Replace one mapping per block with a single reserved region, so `jmp rel32`
  always reaches and compiling costs no `mmap`/`mprotect` pair.
- When full, drop everything and restart. Keep W^X.

### 2.2 Chain every direct branch

- Give `B`, `BL` and the not-taken side of conditionals a patch site.
- When a block is inserted, also link *its* exits to targets already compiled.
- Keep the same-page rule from 0.4 in FS.

### 2.3 Indirect-branch lookup without leaving JIT code

- A small direct-mapped `pc -> entry` table probed by `BR`, `BLR`, `RET` and by
  direct branches that cross a page. Flush it with the TLB and the code cache.

### 2.4 Chained edges skip the prologue and epilogue

- Blocks share one register binding, so give each a second entry after the
  prologue and jump there. Spill only on exit to the dispatcher.
- Helper calls must still see spilled state when they can fault.

### 2.5 Phase 2 gate and phase 3 decision

- FS benchmark at 250 MIPS or more; Linux boot still matches.
- Compare with QEMU on the same guest. Start phase 3 only if the remaining gap is
  in the generated code (profile it), not in dispatch or memory access.

## Session log

### 2026-12-20

- Measured the baseline and wrote this plan.
- `gh` had no valid login, so issues could not be filed.
- The kernels pinned in `scripts/resources.json` return 404, because Alpine
  removes old package versions. Validation used the current Alpine netboot image.
- Implemented 0.1-0.6. Linux then would not boot under the JIT, which added 0.8
  and 0.9.
- Speed was measured as CPU time in interleaved runs, because another build was
  using the machine.
- Surprising: the interpreter had wrong instructions of its own (0.8). A
  comparison with QEMU (phase 3, task 3.1) is worth doing early.
- Found and not fixed: vector `REV32` is missing, which stops the Alpine boot
  before userspace; the decoder accepts some unallocated encodings; `LDTR`/`STTR`
  do not check EL0 permissions.

#### Handoff

State: phase 0 is on the local branch `jit/phase0-fs-throughput`, 13 commits and
this one ahead of `origin/main`. Nothing is pushed and there is no PR. All
[checks](#checks) pass (3,914 tests). An independent review found no bug.

**Waiting for the user**

1. `gh` hangs on every call that needs the login, probably on a locked desktop
   keyring. Fix: unlock it, or run `gh auth login -h github.com`.
2. They want commit messages rewritten now that phase 0 is committed, but the map
   for `git filter-repo --replace-message` is gone. Ask which messages, and what
   should change. Rewording this unpushed branch is safe. Rewriting `main` (21
   commits there have a `Co-Authored-By` trailer) needs a force-push, and
   `filter-repo` also removes `origin`: take a backup and get a clear yes first.
3. Whether the 8x speed criterion moves from 0.7 to 1.1. Recommended, since 1.1
   removes the cost that causes the miss.

**Next steps, in order**

1. Once `gh` works, file the issues below under a Story and Epic. The user said
   to keep committing without them, so this is catching up.
2. Put the numbers in the ten messages that say `Issue: pending (plan task 0.x)`,
   in the comments of the new tests, and in the Status table. Set those tasks to
   `done`.
3. Start 1.1. It does not depend on steps 1 and 2.

**Issues to file**

| Defect | Task | State |
|---|---|---|
| Replaced JIT blocks leave dangling chained jumps; tiered SE segfaults | 0.1 | fixed |
| Dynasm-to-stencil chaining loses retired instructions | 0.1 | fixed |
| `jit_mips` never runs the guest | 0.2 | fixed |
| `jit-stencil` does not build alone; no JIT job in CI | 0.3 | fixed |
| JIT cache is keyed by virtual PC and never invalidated | 0.4 | fixed |
| FS JIT memory helpers skip page splits, MMIO, invalidation, exclusives | 0.5 | fixed |
| FS JIT uses stencils only, starves vCPUs, never runs timed events | 0.6 | fixed |
| Interpreter executes several integer and load/store forms wrongly | 0.8 | fixed |
| Dynasm miscompiles several integer and load/store forms | 0.8 | fixed |
| Guest `SDIV` overflow kills the simulator with `SIGFPE` | 0.8 | fixed |
| JIT block cache thrashes on a Linux boot | 0.9 | fixed |
| Every guest store scans all page tables | 0.9 | fixed |
| Vector `REV32` (`0x6e200a10`) is missing; Alpine panics in `sha256_ce_transform` | - | open |
| Decoder accepts unallocated encodings, such as `UBFM W` with `immr` over 31 | - | open |
| `LDTR`/`STTR` do not check EL0 permissions | - | open |
| FP ignores `FPCR`, never sets `FPSR`; `FMAX`/`FMIN` drop a NaN first operand | phase 3, 3.1 | open |
| SE JIT counts the final `BRK` as retired | - | open |
| `scripts/resources.json` pins Alpine kernels that return 404 | - | open |
| RV64 JIT may not invalidate on `FENCE.I` | - | not verified |

**Notes for 1.1**

- In FS, `REG_JIT_SE_TLB` is null, so `emit_tlb_load` and `emit_tlb_store`
  (`dynasm/emit/ldst.rs`) fall through to the helper. SIMD stores always call it.
- Over half of FS time is behind that helper: `jit_fs_mem_read`/`write` to
  `TranslatingMem` to `FlatMem` (`helm-engine/src/fs.rs`).
- Stores must still reach `clear_exclusive_on_store`, the page-table tracker and
  code invalidation. The helper does all three; an inline hit would do none.
- The random test uses the helper path only. Extend it to the inline path before
  trusting that path.
- Only the interpreter runs `TLBI`, `MSR` and `IC`, and chains stay in one page,
  so clearing the inline TLB at the fallback is enough. Keep it that way.

**Local tools** in `tmp/jit-phase0/tools/` (ignored by git, this machine only):
`boot.sh` boots Linux and can profile, `same-console.sh` compares two boots,
`soak.sh` runs the random test with other seeds, `linux/` holds the kernel.

```bash
cargo build --release -p helm-cli --bin helm-system-aarch64 --features haj
tmp/jit-phase0/tools/boot.sh int 300000000
tmp/jit-phase0/tools/boot.sh jit 300000000 --jit
tmp/jit-phase0/tools/same-console.sh int jit
```

The console must be the same up to the SHA-256 panic at about 318M instructions.
One "Unpacking initramfs" line may move, and one heap address differs.
