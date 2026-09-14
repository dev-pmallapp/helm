# helm-ng

**HELM** — **H**eterogeneous **E**xecution and **L**atency **M**odel.
The `-ng` suffix is "next generation".

The name states the two axes the simulator is built around. *Heterogeneous
execution*: multiple ISAs and multiple execution modes coexisting in one
machine, which is why ISA and mode are enum-dispatched once per Python call
rather than baked into the type. *Latency model*: timing fidelity is a
first-class, selectable dimension — `HelmEngine<T: TimingModel>` monomorphizes
on it, and it is the sole generic parameter in the engine.

Heterogeneous *machines* — a single system owning runtimes of different kinds —
are a design direction rather than a shipped capability today. The runtime
container is deliberately shaped as a `Vec<Runtime>`-backed owner so that path
stays open, but it holds one runtime class at a time. The design note for that
work lives in the archived docs tree:
`git show docs-archive-20260914:docs/design/PERFORMANCE-SAFE-API-ENHANCEMENT.md`.

**Next-generation, research-grade hardware simulator.** Rust core,
Python-first interface, multi-ISA, multi-mode, multi-timing.

helm-ng targets the same problem space as gem5, QEMU, and Simics but is
designed from first principles for clarity, correctness, and
composability. It runs AArch64 and RISC-V binaries in syscall emulation
(SE) or full-system (FS) mode, with selectable timing fidelity from
functional (IPC=1) through interval to cycle-accurate.

The intended user model is:

- Python is the first-class feature-rich interface for configure / start /
  stop / query / debug.
- Rust crates implement the simulator, debug, and observability behavior.
- Helm does not require a separate QEMU-monitor-style shell by default,
  because the Python API is the programmatic control plane.

For interval timing, plain `timing="interval"` or `--timing interval`
selects the default two-level L1D/L2 estimator. Use the Python
`interval:...` string or the example launchers' explicit `--l1d-*` /
`--l2-*` flags when you need to override the cache hierarchy.

## At a Glance

| Dimension | Value |
|-----------|-------|
| Language | Rust (implementation) + Python (configuration and control) |
| ISAs | AArch64, RISC-V RV64GC, AArch32 (planned) |
| Execution modes | FE (functional), SE (syscall emulation), FS (full system) |
| Timing models | VirtualTiming, IntervalTiming, AccurateTiming |
| Device model | `Device` trait + bus tree, DLD dynamic loading |
| Config layer | gem5-style Python via PyO3 |
| Workspace | 27 Rust crates across `framework/`, `runtime/`, `hw/`, `debug/` |

## Design Principles

1. **Monomorphize timing only** — `HelmEngine<T: TimingModel>` is the
   sole generic parameter; timing is inlined, not vtable-dispatched.
2. **ISA/mode are enum-dispatched** — one `match` per Python call, zero
   per instruction.
3. **No dark state** — every persistent field is a registered attribute.
4. **Device knows no base address or IRQ** — platform wires placement.
5. **Determinism by default** — no wall-clock, no background threads in
   the hot loop.
6. **Python is first-class; Rust implements** — Python is the user-facing
   control plane, but simulator logic, debug logic, and observability
   logic belong in Rust.

## Quick Links

- [System Architecture](ARCHITECTURE.md) — type hierarchy, crate map,
  execution pipeline, memory and device models
- [SimObject Model](object-model.md) — lifecycle, wiring rules,
  checkpoint protocol
- [Trait Reference](traits.md) — `ExecContext`, `SimObject`, `Device`,
  `TimingModel` and the rest
- [API Reference](api.md) — Rust and Python
- [Testing Strategy](testing.md)
- [Open Work Items](TODO.md), and the live plans under
  [`plans/`](plans/cursor-plan-00-roadmap.md)

The per-topic architecture notes that used to be listed here were archived
along with the rest of the stale documentation tree; recover one with
`git show docs-archive-20260914:docs/architecture/crate-map.md`.

## Building the Docs

```bash
cd docs && mdbook build      # output in docs/book/
mdbook serve                 # local preview at http://localhost:3000
```

## Building the Simulator

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --all --all-targets -- -D warnings
```
