# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Hard Rules (non-negotiable)

These four govern *how* work enters and leaves the repo, and who does it. The
design rules further down govern what the code may look like; these govern the
process, and they are not subject to "it was only a one-liner".

### 1. Every defect goes through GitHub — issue, branch, TDD, PR, merge

A problem that is worth fixing is worth a number. The moment a defect is
identified — whether you were sent to fix it, tripped over it while fixing
something else, or a test surfaced it — it gets a GitHub issue **before** the
fix is committed. "I found it and fixed it in the same session" is not an
exemption; it is the most common way a defect ends up with no record of why the
code looks the way it does.

```bash
gh issue create --title "helm-jit: <symptom>" --body-file <file> \
    --label type:refactor --label area:framework \
    --label phase:3 --label priority:p1 --milestone "M4 - JIT FS parity"
```

- **Exactly one label from each axis**: `type:*`, `area:*`, `phase:*`,
  `priority:*`. An issue missing an axis is not filed correctly.
- **A milestone is mandatory** (`M0`..`M5`).
- **Title**: `<crate>: <symptom>`, stated as the observable failure, not the
  suspected cause. Quantify when you can — `… — w-register is 45.6% of all JIT
  fallbacks` beats `… — some fallbacks`.
- **Body sections**, in this order: `## Summary`, `## Mechanism` (the specific
  `file:line` and the code that is wrong), `## Evidence` (real output — a
  `jit-verify` line, a `jit_rejects` histogram, a failing test), `## What a fix
  needs`, `## Acceptance` (a command and the output that means "done").
- **Commits reference the issue** in the trailer: `Closes #699.` when the commit
  satisfies the acceptance, `Refs #700.` when it only moves it along.
- **Close only when `## Acceptance` passes** — not when the diff lands. If you
  fixed the mechanism but the acceptance run still fails, you have two honest
  options: leave it open, or close it *and* hand the unmet criterion to a named
  successor issue, spelled out in a closing comment. Never close on "the code is
  right now"; the criterion has to live somewhere.
- If the fix turns out to need a decision that is not yours (a design choice, a
  workaround versus a real fix), put the options on the issue rather than
  picking one silently.

#### The delivery workflow — every step, every time

Work does not land on `main` directly. One issue, one branch, one PR:

```bash
# 1. issue first — filed and labelled before any code (see above)
gh issue create --title "…" --body-file <file> --label … --milestone …

# 2. branch off main, named for the issue
git switch -c fix/701-shifted-reg-add-sub-reads-sp     # feat/… for type:feature

# 3. TDD — the failing test is its own commit, so the defect is in the history
#    (see rule 2; do not skip to step 4 with the test unwritten)

# 4. the fix, then the local gates CI will run anyway
cargo fmt --all --check && cargo clippy --workspace --lib --bins -- -D warnings
cargo test --workspace

# 5. push the branch, never main
git push -u origin fix/701-shifted-reg-add-sub-reads-sp

# 6. PR, with the issue in the body so it links
gh pr create --fill --body "…Closes #701."

# 7. merge once CI is green, with a merge commit, and delete the branch
gh pr checks --watch
gh pr merge --merge --delete-branch
```

- **`git push` to `main` is not part of any workflow here.** If you have
  commits sitting on `main`, move them to a branch before pushing.
- **Branch name carries the issue number** — `fix/<n>-<slug>` for a defect,
  `feat/<n>-<slug>` for a feature. One issue per branch; if the work splits,
  the issues split first.
- **Merge with a merge commit, not a squash.** The branch's commits stay on
  `main`, so the failing test and its fix remain separate commits in the history.
  Each commit message, and the PR body, must say what changed and why, not just
  "fixes the thing".
- **Do not merge on red CI.** If CI fails for a reason that predates your
  branch, say so in the PR and on the issue rather than merging past it.
- **Close the issue through the PR** (`Closes #<n>.` in the body) when the
  acceptance passes. When it does not, use `Refs #<n>.` and close by hand with
  the explanation rule 1 requires.

### 2. A fix without a regression test is not a fix — write the test first

Follow TDD, in this order, and do not collapse the steps:

1. **Reproduce it as a failing test** before touching the fix. The test must
   fail for the *reason in the issue* — run it and read the failure. A test that
   passes before your change proves nothing.
2. **Fix it.**
3. **Watch the test go green**, then run `cargo test --workspace`.

Rules for the test itself:

- It asserts on the **defect**, not on the implementation that happened to fix
  it. `faulting_load_leaves_the_destination_register_untouched` survives a
  rewrite of the trampoline; `trampoline_emits_35_bytes` does not.
- It names the defect. A future reader must be able to tell what breaks if it
  goes red, from the test name alone.
- Its comment says **why the defect was possible**, with the issue number. See
  `framework/helm-jit/src/stencil/tests.rs` for the house style.
- Put it at the narrowest level that can catch it — a unit test beats a
  full-boot run every time. Reach for an integration or boot-level gate only
  when the defect cannot be reproduced below one.
- A miscompile gets **both** directions: the case that was wrong *and* the
  neighbouring case that was right, so the fix cannot over-correct. (`STR W0`
  must not truncate its source; `LDR W0` must still zero-extend its
  destination.)

If a defect genuinely cannot be tested, that is a finding for the issue —
write down why, and what would have to change to make it testable.

### 3. Issues live under a category umbrella — create the category first

No orphan issues. Every issue hangs off a **Story**, and every Story hangs off
an **Epic**:

```
[Epic] <outcome, in user-visible terms>          ← e.g. #697
  └── [Story] <capability that serves it>        ← e.g. #693
        └── <defect / task>                      ← e.g. #698
```

- Before filing, find the Story it belongs to. If none fits, **create the
  category first** — a new `[Story]`, and a new `[Epic]` if that is missing too
  — then file the leaf under it. Filing the leaf and "sorting it later" is how
  the backlog stops meaning anything.
- Linkage is **markdown checklists in the parent's body**, not GitHub's native
  sub-issue field. Add the new number to its Story's list, and mirror it in the
  Epic's Stories section, in the same style already there.
- Keep the parent honest: when a leaf closes, strike it in the parent
  (`~~#678~~ **done**`) and update the Epic's Definition-of-done table in the
  same commit's worth of work. A parent that still lists a closed issue as
  blocking is a lie the next session will act on.
- An Epic carries the acceptance for the whole outcome; a Story carries the
  acceptance for its slice. A leaf that does not move some parent's acceptance
  closer probably belongs in a different category.

### 4. The model is chosen by the cost of being wrong — delegate accordingly

Work in this repo is not uniform. Scraping a `jit_rejects` histogram and
diagnosing a stencil miscompile do not deserve the same model, and spending the
strongest model on the former is as wrong as spending the weakest on the latter.

**A task in the table below MUST be delegated** via the `Agent` tool with that
`model` override. Handling one inline instead is allowed only if you say why in
your reply — "it was faster to just do it" is a reason; silently absorbing it is
not.

| Model | Task class |
|---|---|
| `haiku` | Bulk greps and file inventory; scraping logs, histograms and benchmark output; running long sweeps or boot runs and summarising the result; mechanical renames across many files |
| `sonnet` | Implementing a fix whose shape is already decided; writing tests to a stated spec; doc and comment passes; filing a GitHub issue from findings already in hand |
| `opus` | Debugging — especially miscompiles and JIT/interpreter divergence; design decisions; reviewing a fix for correctness; anything touching the inviolable design rules below |

```
Agent({ subagent_type: "Explore", model: "haiku",
        description: "scrape reject histogram",
        prompt: "Run <cmd>, report the jit_rejects table and nothing else." })
```

- **`haiku` work must come back as a conclusion, not a transcript.** Say exactly
  what to report. A bulk search that returns forty file dumps has cost more
  context than doing it inline would have.
- **`sonnet` work must arrive pre-decided.** If the delegated task still needs a
  judgement call — which of two fixes, whether a workaround is acceptable — that
  is `opus` work, or it comes back to you. A subagent guessing at a design
  decision is how the wrong fix lands with a confident commit message.
- **`opus` work does not get delegated away from a session already on Opus.**
  The table routes work *down* from the session model, never sideways; spawning
  an Opus subagent from an Opus session buys a cold context and nothing else.
  The exception is `subagent_type: "fork"`, which inherits this conversation —
  use it when the work needs everything established here and you want its tool
  output kept out of your own context.
- **The mandate does not transfer the judgement.** Whatever a subagent reports,
  the conclusions you act on and state are yours: verify a claim before building
  on it, and never relay a subagent's finding as established without checking it.
  This is doubly true for `haiku` results, which are the cheapest to get wrong.

## Project State

Active implementation. AArch64 SE+FS pipeline working. RISC-V RV64I+Zicsr decode/execute implemented. **`LinuxRiscv64SyscallHandler` and `helm-riscv64` are in tree** (`runtime/helm-engine/src/se/linux_riscv64.rs`, `runtime/helm-cli/src/bin/helm_riscv64.rs`). **Current focus:** Extend RISC-V syscall coverage, M/A/F/D, and `riscv-tests` gate — see `docs/plans/cursor-plan-00-roadmap.md` (§ RISC-V SE).

Read `AGENT.md` (400 lines) for the authoritative agent onboarding guide before working on this project.

## Control Plane Model

Helm does **not** need a separate QEMU-monitor analogue by default.

- Python is the first-class user interface for configure / start / stop / query / debug.
- `HelmSystem` / `HelmSpy` together act as the programmatic control and observation surface.
- All durable implementation belongs in Rust crates (`helm-engine`, `helm-debug`, `helm-spy`, `helm-report`, etc.).

In practice:

- prefer adding capabilities as Python-facing methods backed by Rust implementation
- do not move core control logic into Python scripts
- do not introduce a separate monitor shell or protocol unless there is a concrete external-tooling need that Python cannot satisfy

## Key Documentation

- `AGENT.md` — Agent onboarding: crate map, design rules, execution modes, object model
- `docs/ARCHITECTURE.md` — Full system architecture and type hierarchy
- `docs/object-model.md` — SimObject lifecycle, wiring rules, checkpoint protocol
- `docs/traits.md` — All trait definitions (ExecContext, SimObject, Device, TimingModel, etc.)
- `docs/api.md` — Rust and Python API reference
- `docs/testing.md` — Testing strategy
- `docs/TODO.md` — Open work items
- `docs/plans/cursor-plan-00-roadmap.md` — Cursor execution hub (includes RISC-V SE status)

The per-crate design tree (`docs/design/`), the architecture notes
(`docs/architecture/`), the author guides (`docs/api/`) and the research notes
(`docs/research/`) were removed as stale — they had not been touched since
April/May 2026 while the code moved on, so they described a system that no
longer existed. Source comments still cite them by path (`// Dual-impl per
docs/design/helm-report/HLD.md § 13`); read those as historical rationale, and
recover the file itself from the archive tag if you need it:

```bash
git show docs-archive-20260914:docs/design/helm-report/HLD.md
git checkout docs-archive-20260914 -- docs/design   # the whole tree
```

Do not treat a recovered document as current. If one turns out to still be
worth having, bring it back deliberately as its own change rather than
restoring the tree wholesale.

## Build Commands

```bash
cargo build --workspace
cargo test --workspace
cargo test --package helm-arch          # ISA tests only
cargo test --lib --workspace            # Unit tests only
cargo clippy --all --all-targets -- -D warnings
cargo fmt --check
cargo doc --no-deps --open

# Live performance counters (jit_*, mmu_*, cpu.*) are OFF by default --
# `helm-stats` is zero-cost unless asked, so a stock binary reports
# `sim.stats()["stats_available"] == False` and every counter reads 0.
cargo build --release -p helm-cli --features stats
```

## Debugging Discipline

**Never** add `eprintln!` / `println!` / ad-hoc `dbg!` to the simulator hot path. The repo has a coherent observability stack and adding scratch prints either silently regresses other workflows (the engine emits structured diagnostics that consumers parse) or gets reverted in review. Use the layered tools below in the order they appear.

### Layer 1: structured diagnostics (`helm-diag`)

`sim_stub!()`, `sim_warn!()`, and `sim_info!()` carry simulation time and instruction count. Every guest-visible warning (low-address abort, stub instruction, GIC illegal write, ...) goes through these. To turn the diagnostic stream on for a run, route the engine's `DiagMonitor` to stderr or a file (the `helm-aarch64` binary does this when `--diag` / similar flags are set; Python users get it via `HelmSpy`). New code that wants to emit a one-shot architectural warning belongs here, not behind `eprintln!`.

### Layer 2: probes (`helm-probe`)

`Probe<T>` is the primary low-overhead observation point. `CpuProbes` carries `pre_step`, `post_step`, `fault`, `mem`, `mmu`, `branch`; `JitProbes` carries block/trace compile + execute + cache + guard-exit; `GicProbes` carries IRQ assert/deassert/EOI. `CpuProbes::any_active()` returns `false` when no listener is registered, so subscribing only when actually needed costs nothing on the hot loop. Reach for a new probe (and a matching event struct in `framework/helm-probe/src/events.rs`) when you need a typed signal at a fixed point in the engine.

### Layer 3: built-in plugins (callback compatibility)

`helm-plugin` is the legacy callback layer; new long-term observation work should prefer probes + `helm-spy`. The built-in plugins are still the right tool for short-lived investigation because they install in one line from Python:

```python
sim.add_plugin("hvc-trace", "kind=both,max=128")        # HVC + SMC entries with x0..x7
sim.add_plugin("pc-trace", "pc=0x4eac0c,regs=full,dump=both")
sim.add_plugin("trace-window-fault", "before=64,after=8")
sim.add_plugin("fault-detect", "history=64")
sim.add_plugin("watchpoint", "addr=0x4000_0000,size=8,kind=write")
sim.add_plugin("stub-tracer")
sim.add_plugin("register-dump", "vcpu=0")
sim.add_plugin("execlog")        # per-instruction execution log
sim.add_plugin("syscall-trace")  # SE-mode SVC trace
sim.add_plugin("branch-trace")
sim.add_plugin("hotblocks")      # hottest PC ranges
sim.add_plugin("howvec")         # opcode mix
sim.add_plugin("insn-count")
sim.add_plugin("mem-trace")
sim.add_plugin("cache")          # cache-sim model
sim.add_plugin("jit-execlog")
```

The catalogue is wired in [system.rs](/home/pmallapp/proj/personal/helm-ng/runtime/helm-python/src/system.rs) (`HelmSystem::add_plugin`); each plugin lives under [framework/helm-plugin/src/builtins/](/home/pmallapp/proj/personal/helm-ng/framework/helm-plugin/src/builtins/) and ships its own `args` schema (`key=value,...`). Most emit through `sim_info!` so output appears on the diag stream — there's no separate sink to wire up.

Notable plugins worth knowing:

- `hvc-trace` (debug): HVC/SMC trap entries with imm16 + x0..x7 + ELR + EL transition. Lives on the new `on_exception` hook so it has zero per-instruction cost. Use this before debugging anything in EL2-bound payloads (PSCI, L4 IPC, KVM hypercalls) — `kind=both` for SMC + HVC.
- `pc-trace` (debug): repeated executions at a specific PC plus the memory accesses that instruction generated; supports range mode (`pc_start`/`pc_end`) and dumps on fault or atexit.
- `trace-window-fault` (debug): retains the last N instructions before any fault and dumps a window around the failing PC. The first thing to install when chasing an unknown fault.
- `watchpoint` (debug): traps on read/write/either at a memory address.
- `fault-detect` (debug): rolling history of recent instructions + syscalls; surfaces them when a fault fires.
- `stub-tracer` (debug): records every silently-skipped unimplemented stub instruction with PC and opcode name. Run this when guest progress stalls without an obvious abort.
- `register-dump` (debug): periodic full register snapshot for a chosen vCPU.
- `execlog` / `syscall-trace` / `branch-trace` (trace): per-event logs for guest execution, SE-mode SVC, and branches.

### Layer 4: spy + report (`helm-spy` + `helm-report`)

For analyses that span more than a single run or need durable output, `HelmSpy` consumes probes/events and `helm-report` formats them (JSON, CSV). This is the Python-first path the [helm-observability-debug-roadmap](/home/pmallapp/proj/personal/helm-ng/docs/plans/helm-observability-debug-roadmap.md) is converging on. New analysis work should land here rather than as a new built-in plugin.

### Layer 5: `helm-debug` (control plane)

`helm-debug` owns the synchronous debug-control surface: `GdbServer` (RSP stub), `WatchpointEngine` (the same machinery the `watchpoint` plugin uses), `CheckpointManager`, replay anchors, and trace-window deferred logging. Reach for these when you need *interactive* control rather than passive observation.

### When to instrument vs. when to print

| Symptom | Reach for |
|---|---|
| Need to know what a specific PC is doing repeatedly | `pc-trace` |
| Guest stuck without an abort | `stub-tracer`, then `trace-window-fault` |
| Unknown fault — need context before it | `trace-window-fault`, `fault-detect` |
| EL2 payload misbehaving (PSCI / L4 IPC / KVM HVC) | `hvc-trace` |
| Bad memory write to a known address | `watchpoint`, `mem-trace` |
| Guest emits surprising syscalls | `syscall-trace`, `fault-detect` (it logs syscalls in the rolling history) |
| Hot-loop perf regression | `hotblocks`, `howvec`, `insn-count` |
| New typed signal at a fixed engine point | new `Probe<T>` event + `helm-spy` consumer |
| One-shot guest-visible warning from the engine | `sim_warn!` / `sim_stub!` |

If none of those fit, prefer adding a new event to `helm-probe` over inserting a stray print.

## Workspace Layout (domain-based)

**`framework/`** — stable APIs and shared primitives

| Crate | Key Types | Notes |
|---|---|---|
| `helm-core` | `ArchState`, `ExecContext`, `ThreadContext`, `MemInterface` | Zero helm-* deps |
| `helm-memory` | `FlatMem`, `HelmAddressSpace`, `SharedDmaPort`, experimental `MemoryMap` | `FlatMem` + `HelmAddressSpace` are the live runtime surfaces |
| `helm-timing` | `VirtualTiming`, `IntervalTiming`, `AccurateTiming`, `TimingModel` | Three timing models |
| `helm-event` | `EventQueue`, `EventClass`, `PendingEvent` | BinaryHeap, discrete-event |
| `helm-devices` | `Device` trait, `InterruptPin`, `HelmEventBus`, `DeviceRegistry` | SDK only; bus controllers here |
| `helm-stats` | `PerfCounter`, `PerfHistogram`, `StatsRegistry` | Dot-path namespaced |
| `helm-plugin` | `HelmPluginRegistry`, `PluginDescriptor` | Legacy callback-compatibility layer |
| `helm-decode` | `DecodeTree`, `Pattern`, `Field` | QEMU-style .decode parser + codegen |
| `helm-jit` | `JitBackend` trait, cache, dynasm/stencil backends | `jit-tiered` feature: stencil baseline + dynasm hot-tier |

**`runtime/`** — execution engine and frontends

| Crate | Key Types | Notes |
|---|---|---|
| `helm-arch` | `RiscvArchState`, `Aarch64ArchState`, `Instruction` | ISA decode+execute only |
| `helm-engine` | `HelmEngine<T>`, `HelmSim`, `ExecMode`, `FlatMem` | `se/` = syscall handlers; `fs.rs` = FS-mode step loop |
| `helm-platform` | `ArmVirtPlatform` | ARM virt machine builder, loads kernel/DTB/initrd |
| `helm-debug` | `GdbServer`, `TraceLogger`, `CheckpointManager` | GDB RSP stub |
| `helm-python` | PyO3 → `_helm_ng` module | `python/helm/` package; SimObject, System, CPU, RAM |
| `helm-cli` | `helm-aarch64` binary | CLI launcher with embedded Python |

**`hw/`** — concrete hardware implementations

| Crate | Devices |
|---|---|
| `helm-hw-char` | PL011 UART |
| `helm-hw-timer` | SP804 dual timer |
| `helm-hw-rtc` | PL031 RTC |
| `helm-hw-dma` | DMA engine |
| `helm-hw-intc` | GICv2 (distributor + CPU interface) |
| `helm-hw-pci` | PCI ECAM host bridge |
| `helm-hw-virtio` | VirtIO MMIO transport |

**`debug/`** — analysis and delivery

| Crate | Purpose |
|---|---|
| `helm-spy` | Analysis models, `HelmSpy` |
| `helm-report` | Output sinks (JSON, CSV) |

## Critical Design Rules (inviolable)

1. **Monomorphize timing only** — `HelmEngine<T: TimingModel>` is the sole generic parameter; ISA/mode dispatch via enum
2. **ISA/mode are enum-dispatched** — one `match` per Python call, zero per instruction
3. **No dark state** — every persistent field must be a registered `AttrDescriptor`; unregistered = lost on restore
4. **Device knows no base address** — the live address-space owner (`HelmAddressSpace` today) owns placement; the device sees only `offset`
5. **Device knows no IRQ number** — `InterruptPin::assert()` fires the signal; platform owns routing
6. **No dynamic lookup in the hot loop** — store all cross-component `Arc` refs during `elaborate()`
7. **Python describes; Rust simulates** — config frozen after `build_simulator()`; no mutation during sim
8. **Determinism by default** — no wall-clock, no background threads in the hot loop
9. **`HelmEventBus` is synchronous** — not checkpointed; subscribers re-register in `init()` on every load
10. **`init()` is self-contained** — no cross-component access; that happens in `elaborate(system)`

## SimObject Lifecycle

```
CONSTRUCT → init() → elaborate(system) → startup() → RUN → reset() / checkpoint_save/restore
```

- `init()`: internal state only, no cross-component
- `elaborate(system)`: register MMIO, store `Arc` refs, wire interrupts
- `startup()`: schedule initial events, assert initial signals
- `reset()`: return to post-startup state, idempotent
- `checkpoint_save/restore`: architectural state only — no perf counters

## Irreducible Core

Every execution path reduces to:
1. **ArchState** — register file + PC
2. **Decoder** — bytes → Instruction
3. **Executor** — (ArchState, Insn, MemInterface) → ΔArchState
4. **MemInterface** — read/write(addr, size) ↔ bytes

## Two Distinct Event Systems

- **EventQueue** (`helm-event`): schedule callbacks at future tick T — **asynchronous/deferred**
- **HelmEventBus** (`helm-devices/bus`): observable named events — **synchronous/inline, not checkpointed**

## `HelmSim` — PyO3 Boundary

```rust
pub enum HelmSim {
    VirtualTiming(HelmEngine<VirtualTiming>),    // >100 MIPS
    IntervalTiming(HelmEngine<IntervalTiming>),  // Sniper-style, <15% MAPE, >10 MIPS
    AccurateTiming(HelmEngine<AccurateTiming>),  // cycle-accurate, <10% IPC err, >200 KIPS
    Hardware(HardwareEngine),                    // KVM/HVMX — real hardware timing
}
```

`HelmSim` is the sole object exposed to Python. All Python calls enter here; ISA and mode dispatched once per call, not per instruction.

## Primary Device Modeling Primitive

`register_bank!` macro — replaces manual MMIO switch statements:

```rust
register_bank! {
    UartRegs for Uart16550 at offset 0x0 {
        reg RHR @ 0x00 is read_only  { field DATA [7:0] }
        reg THR @ 0x00 is write_only { field DATA [7:0] }
        reg LSR @ 0x14 is read_only  { field THRE [5]; field DR [0] }
    }
}
// Generates: MmioHandler impl, serde checkpoint, AttrDescriptors, Python introspection
```

## Quick Reference

| Need to... | Look at |
|---|---|
| Add a new ISA | `helm-arch/src/{new_isa}/` + implement `Hart` trait from `helm-core` |
| Add a new device | Implement `Device` trait from `helm-devices`, use `register_bank!` |
| Add a new timing model | Implement `TimingModel` from `helm-timing`, add variant to `HelmSim` |
| Add a RISC-V syscall | `helm-engine/src/se/linux_riscv64.rs` |
| Add an AArch64 syscall | `helm-engine/src/se/linux_aarch64.rs` |
| Add a GDB packet | `helm-debug/src/gdb_server.rs` |
| Change Python API | `helm-python/src/` + `python/helm/` |
| Debug a checkpoint | All persistent state must be in `AttrStore` with `AttrKind::Required` |

## Python-First Rule

When adding simulator control or observability features:

1. Python should expose the feature first-class.
2. Rust should implement the feature.
3. Python should orchestrate, not contain the simulator logic.

Examples:

- good: `HelmSystem.breakpoint()` backed by `helm-debug`
- good: `HelmSpy.write_report()` backed by `helm-report`
- bad: a Python-only monitor workflow that cannot be reproduced through Rust APIs

## Naming Reference (use these exact names)

| Correct Name | Location |
|---|---|
| `HelmEngine<T>` | helm-engine |
| `HelmSim` | helm-engine |
| `VirtualTiming` / `IntervalTiming` / `AccurateTiming` | helm-timing |
| `ExecMode::Functional` / `::Syscall` / `::System` / `::Hardware` | helm-engine |
| `HardwareEngine` | helm-engine/src/kvm/ |
| `HelmAddressSpace` | helm-memory/src/address_space.rs |
| `HelmSpy` | helm-spy |
| `DiagContext` | helm-diag |
| `DeviceContext` | helm-devices |
| `HelmPluginRegistry` | helm-plugin |
| `TimingInsnInfo` | helm-timing |
| `HelmSystem` (Rust) / `"System"` (Python) | helm-python |

## Phased Build Plan

| Phase | Deliverables | Status |
|---|---|---|
| **0 — MVP** | RISC-V SE simulator, riscv-tests pass | In progress — RV64I+Zicsr done; handler + `helm-riscv64` in tree |
| **1** | AArch64 SE+FS, GDB stub, ARM virt platform, timing | Largely done |
| **2** | RISC-V SE completion, riscv-tests gate | **Current** |
| **3** | Boot Linux RISC-V, OoO pipeline, AArch32, JIT | Future |

## Testing Strategy

- **ISA correctness**: official riscv-tests vectors + AArch64 torture tests
- **Differential testing**: QEMU/Spike traces vs. helm-ng execution
- **Property-based**: `proptest` for memory layouts and instruction sequences
- **Benchmarks**: `criterion` for IPC accuracy regressions

See `docs/testing.md` for the full strategy and planned test locations per crate.
