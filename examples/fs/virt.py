#!/usr/bin/env python3
"""Boot an AArch64 Linux kernel on helm-ng's ARM virt platform.

Usage:
    helm-system-aarch64 --kernel Image [--dtb virt.dtb] [--initrd initrd] [--append "..."]
    helm-system-aarch64 examples/fs/virt.py --kernel Image ...

If --dtb is omitted a minimal arm-virt DTB is generated automatically using dtc.
--append overrides /chosen/bootargs (highest precedence).
"""
import argparse
import atexit
import os
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

def _require_helm_launcher() -> None:
    if getattr(sys, "_helm_launcher", None) not in {"helm-aarch64", "helm-system-aarch64"}:
        raise SystemExit(
            "This example must be run via helm-aarch64 or helm-system-aarch64, not directly via python."
        )

_require_helm_launcher()

def _root() -> Path:
    if "__file__" in globals():
        return Path(__file__).resolve().parents[2]
    argv0 = Path(sys.argv[0])
    if argv0.is_absolute():
        return argv0.parents[2]
    return (Path.cwd() / argv0).resolve().parents[2]


def _preferred_build(root: Path) -> str | None:
    try:
        exe = Path(sys.executable).resolve()
    except OSError:
        return None

    try:
        rel = exe.relative_to(root)
    except ValueError:
        return None

    parts = rel.parts
    if len(parts) >= 2 and parts[0] == "target" and parts[1] in {"debug", "release"}:
        return parts[1]
    return None


def _build_candidates(root: Path) -> tuple[str | None, list[Path]]:
    preferred = _preferred_build(root)
    builds: list[str] = []
    if preferred is not None:
        builds.append(preferred)
    for build in ("release", "debug"):
        if build not in builds:
            builds.append(build)
    return preferred, [root / "target" / build / "lib_helm_ng.so" for build in builds]


def _import_helm_ng():
    root = _root()
    try:
        import _helm_ng as module
        return module
    except ImportError:
        pass

    preferred, candidates = _build_candidates(root)
    for path in candidates:
        if path.is_file():
            import importlib.util

            build = path.parent.name
            if preferred is not None and build != preferred:
                build_cmd = "cargo build --release -p helm-python" if preferred == "release" else "cargo build -p helm-python"
                print(
                    f"[helm] warning: launcher from target/{preferred} is loading "
                    f"target/{build}/lib_helm_ng.so; rebuild the matching extension with: {build_cmd}",
                    file=sys.stderr,
                )
            spec = importlib.util.spec_from_file_location("_helm_ng", path)
            if spec and spec.loader:
                module = importlib.util.module_from_spec(spec)
                spec.loader.exec_module(module)
                return module

    import _helm_ng as module
    return module


_helm_ng = _import_helm_ng()

sys.stdout.reconfigure(line_buffering=True)

# ── ARM virt address map (must match helm-engine/src/platform/arm_virt.rs) ──
RAM_BASE   = 0x4000_0000
UART_BASE  = 0x0900_0000
GICD_BASE  = 0x0800_0000
GICC_BASE  = 0x0801_0000
GICR_BASE  = 0x080A_0000

DEFAULT_APPEND = "earlycon=pl011,0x09000000 console=ttyAMA0 loglevel=8 printk.prefer_direct=1"

L4RE_IMAGE_MIN_CPUS = {
    "l4re_vm-multi_arm_virt.elf": (
        3,
        "its packaged multi-VM setup only boots reliably with three vCPUs",
    ),
    "l4re_vm-multi-p2p_arm_virt.elf": (
        3,
        "its packaged multi-VM setup only boots reliably with three vCPUs",
    ),
}

# ── Resource management (gem5-style obtain_resource) ─────────────────────────
sys.path.insert(0, str(_root() / "python"))
from helm.resources import obtain_resource


def _default_kernel() -> str | None:
    try:
        return obtain_resource("linux-rpi-kernel", download=False).path("vmlinuz-rpi")
    except (FileNotFoundError, Exception):
        pass
    try:
        return obtain_resource("linux-lts-kernel", download=False).path("vmlinuz-lts")
    except (FileNotFoundError, Exception):
        return None


def _default_initrd() -> str | None:
    try:
        return obtain_resource("linux-rpi-kernel", download=False).path("initramfs-rpi")
    except (FileNotFoundError, Exception):
        pass
    try:
        return obtain_resource("linux-lts-kernel", download=False).path("initramfs-lts")
    except (FileNotFoundError, Exception):
        return None


def _print_cpu_help():
    """Print available CPU models and exit."""
    print("Available CPU models:")
    print()
    for name, desc in _helm_ng.list_cpu_models():
        print(f"  {name:<16} {desc}")
    print()
    print("Usage: --cpu <model>")


def _print_machine_help():
    """Print available machine/platform types and exit."""
    print("Available machines/platforms:")
    print()
    for name, desc, isa in _helm_ng.list_platforms():
        print(f"  {name:<16} {desc} [{isa}]")


def _validate_kernel_cpu_topology(kernel_path: str, num_cpus: int) -> None:
    image_name = Path(kernel_path).name
    requirement = L4RE_IMAGE_MIN_CPUS.get(image_name)
    if requirement is None:
        return

    min_cpus, reason = requirement
    if num_cpus >= min_cpus:
        return

    raise SystemExit(
        f"{image_name} requires --smp >= {min_cpus}: {reason}. "
        f"Requested --smp {num_cpus} causes the packaged Ned config to fault during startup."
    )


def parse_args():
    p = argparse.ArgumentParser(description="helm-ng FS — boot AArch64 Linux kernel")
    p.add_argument("--kernel", "-k",
                   default=_default_kernel(),
                   help="Path to ARM64 kernel Image (default: obtain_resource)")
    p.add_argument("--dtb",
                   default=None,
                   help="Path to DTB file (auto-generated if omitted)")
    p.add_argument("--initrd",
                   default=_default_initrd(),
                   help="Path to initramfs image (optional)")
    p.add_argument("--virtfs",
                   default=None,
                   metavar="PATH[,mount_tag=TAG][,readonly]",
                   help="Share host directory PATH with the guest over virtio-9p "
                        "(like QEMU -virtfs; default tag host0). Boots with the "
                        "Rust-generated DTB, which describes the PCI host and its "
                        "MSI frame; cannot be combined with --dtb")
    p.add_argument("--append",
                   default=None,
                   help="Override kernel cmdline (highest precedence over DTB bootargs)")
    p.add_argument("--max-insns", "-n", type=int, default=10_000_000_000,
                   help="Max guest instructions (default 10B)")
    p.add_argument("--mem-mib", type=int, default=1024,
                   help="RAM size in MiB (default 1024)")
    p.add_argument("--smp", type=int, default=1,
                   help="Number of vCPUs / CPU nodes to expose (default 1)")
    p.add_argument("--gic-version", choices=("v2", "v3"), default="v3",
                   help="Interrupt controller model to expose")
    p.add_argument("--boot-el", type=int, choices=(1, 2, 3), default=None,
                   help="Override direct kernel entry EL (1, 2, or 3)")
    p.add_argument("--virtualization", action="store_true",
                   help="QEMU-like arm-virt override: start the direct kernel payload at EL2")
    p.add_argument("--secure", action="store_true",
                   help="QEMU-like arm-virt override: start the direct kernel payload at EL3")
    p.add_argument("--cpu", default="neoverse-v1",
                   help="ARM core model (use --cpu help to list). Default: neoverse-v1")
    p.add_argument("--arch-version", default=None, metavar="VER",
                   help="Arm architecture version for the CPU model, v8.0 .. v9.5 "
                        "(default: the model's own). Pointer authentication is "
                        "advertised from v8.3, PAuth2+FPAC+FPACCOMBINE from v8.6")
    p.add_argument("--pauth", default=None, choices=("qarma5", "qarma3"),
                   help="pointer-authentication algorithm when the version has "
                        "it (default qarma5; qarma3 needs v8.3+)")
    p.add_argument("--machine", default="arm-virt",
                   help="Machine/platform type (use --machine help to list). Default: arm-virt")
    p.add_argument("--timing", default="virtual",
                   choices=["virtual", "interval", "accurate"],
                   help="Timing model (selects simulation accuracy)")
    p.add_argument("--interval-len", type=int, default=None,
                   help="Interval timing instruction window length")
    p.add_argument("--l1d-size", default=None,
                   help="Interval timing L1D size, e.g. 32KiB")
    p.add_argument("--l1d-assoc", type=int, default=None,
                   help="Interval timing L1D associativity")
    p.add_argument("--l1d-line", type=int, default=None,
                   help="Interval timing L1D line size in bytes")
    p.add_argument("--l2-size", default=None,
                   help="Interval timing L2 size, e.g. 256KiB")
    p.add_argument("--l2-assoc", type=int, default=None,
                   help="Interval timing L2 associativity")
    p.add_argument("--l2-line", type=int, default=None,
                   help="Interval timing L2 line size in bytes")
    p.add_argument("--tick-scale", type=int, default=1,
                   help="Virtual-time scale factor (default 1). Higher values speed up delay loops.")
    p.add_argument("--plugin", action="append", default=[],
                   help="Install a built-in plugin as NAME or NAME:arg=val,... (repeatable)")
    p.add_argument("--jit", action="store_true",
                   help="Enable HAJ (Helm Adaptive JIT: stencil baseline, dynasm hot-tier promotion, interpreter fallback)")
    p.add_argument("--jit-split-wx", action="store_true",
                   help="Map JIT code twice (RW + RX views of one memfd) so no page is writable and executable at once, like QEMU's -accel tcg,split-wx=on; needs memfd exec (vm.memfd_noexec < 2). Implies --jit.")
    p.add_argument("--jit-interp", default=None,
                   help="Force interpreter for PC range START-END (hex), e.g. 0x4100f000-0x4100f800")
    p.add_argument("--jit-only", default=None,
                   help="Use JIT ONLY for PC range START-END; everything else uses interpreter")
    p.add_argument("--jit-verify", action="store_true", default=False,
                   help="Verify JIT blocks against interpreter (slow, for debugging)")
    args = p.parse_args()
    if args.jit_split_wx:
        args.jit = True
    return args


def _resolve_boot_el(args) -> int | None:
    explicit = args.boot_el
    if args.secure:
        requested = 3
    elif args.virtualization:
        requested = 2
    else:
        requested = None

    if explicit is None:
        return requested
    if requested is not None and requested != explicit:
        raise SystemExit(
            f"--boot-el {explicit} conflicts with the requested machine mode "
            f"({'secure' if args.secure else 'virtualization'})"
        )
    return explicit


CPU_TIMING = {
    "atomic":  "virtual",
    "timing":  "interval",
    "minor":   "interval",
    "o3":      "accurate",
    "big":     "accurate",
}


def _parse_virtfs(spec: str) -> dict:
    """Parse ``PATH[,mount_tag=TAG][,readonly]`` for ``--virtfs``."""
    parts = spec.split(",")
    out = {"path": os.path.abspath(parts[0]), "mount_tag": "host0", "readonly": False}
    for opt in parts[1:]:
        if opt == "readonly":
            out["readonly"] = True
        elif opt.startswith("mount_tag="):
            out["mount_tag"] = opt.split("=", 1)[1]
        else:
            raise SystemExit(f"[fs] unknown --virtfs option: {opt}")
    if not os.path.isdir(out["path"]):
        raise SystemExit(f"[fs] --virtfs path is not a directory: {out['path']}")
    return out


def _build_timing_string(base_timing, args):
    overrides = [
        ("interval_len", args.interval_len),
        ("l1d_size", args.l1d_size),
        ("l1d_assoc", args.l1d_assoc),
        ("l1d_line", args.l1d_line),
        ("l2_size", args.l2_size),
        ("l2_assoc", args.l2_assoc),
        ("l2_line", args.l2_line),
    ]
    active = [(key, value) for key, value in overrides if value is not None]
    if base_timing != "interval":
        if active:
            raise SystemExit(
                "interval timing overrides require --timing interval "
                "(or a CPU model that maps to interval timing)"
            )
        return base_timing
    if not active:
        return base_timing
    return "interval:" + ",".join(f"{key}={value}" for key, value in active)


def _temp_file(suffix: str, content: str) -> Path:
    tmp_root = Path(os.environ.get("TMPDIR", "tmp"))
    tmp_root.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(
        "w",
        suffix=suffix,
        delete=False,
        encoding="utf-8",
        dir=tmp_root,
    ) as f:
        f.write(content)
        path = Path(f.name)
    atexit.register(lambda p=path: p.unlink(missing_ok=True))
    return path


def generate_virt_dtb(
    mem_mib: int,
    initrd_path: str | None,
    bootargs: str,
    num_cpus: int = 1,
    gic_version: str = "v3",
) -> Path:
    """Generate a minimal arm-virt DTB via dtc. Returns path to the .dtb file."""
    initrd_props = ""
    if initrd_path and os.path.isfile(initrd_path):
        size = os.path.getsize(initrd_path)
        start = RAM_BASE + 0x0400_0000
        end   = start + size
        initrd_props = (
            f"        linux,initrd-start = <0x0 0x{start:08x}>;\n"
            f"        linux,initrd-end   = <0x0 0x{end:08x}>;\n"
        )

    cpu_nodes = []
    for cpu_idx in range(max(1, num_cpus)):
        cpu_nodes.append(
            f"""        cpu@{cpu_idx:x} {{
            device_type = "cpu";
            compatible = "arm,cortex-a53";
            reg = <0x0 0x{cpu_idx:x}>;
            enable-method = "psci";
        }};"""
        )

    # QEMU's GICv2 virt DT uses bits[15:8] as a PPI CPU mask.
    timer_irq_flags = 4 | ((1 << min(max(1, num_cpus), 8)) - 1) << 8

    if gic_version == "v2":
        gic_node = f"""    gic: interrupt-controller@{GICD_BASE:x} {{
        compatible = "arm,cortex-a15-gic";
        #interrupt-cells = <3>;
        interrupt-controller;
        reg = <0x0 0x{GICD_BASE:08x} 0x0 0x1000>,
              <0x0 0x{GICC_BASE:08x} 0x0 0x2000>;
    }};"""
    else:
        gic_node = f"""    gic: interrupt-controller@{GICD_BASE:x} {{
        compatible = "arm,gic-v3";
        #interrupt-cells = <3>;
        interrupt-controller;
        #address-cells = <2>;
        #size-cells = <2>;
        ranges;
        reg = <0x0 0x{GICD_BASE:08x} 0x0 0x10000>,
              <0x0 0x{GICR_BASE:08x} 0x0 0x{max(1, num_cpus) * 0x20000:08x}>;
    }};"""

    dts = f"""/dts-v1/;
/ {{
    compatible = "linux,dummy-virt";
    #address-cells = <2>;
    #size-cells = <2>;
    interrupt-parent = <&gic>;

    chosen {{
        stdout-path = "/pl011@{UART_BASE:x}";
        bootargs = "{bootargs}";
{initrd_props}    }};

    aliases {{ serial0 = &uart; }};

    cpus {{
        #address-cells = <2>;
        #size-cells = <0>;
{chr(10).join(cpu_nodes)}
    }};

    memory@{RAM_BASE:x} {{
        device_type = "memory";
        reg = <0x0 0x{RAM_BASE:08x} 0x0 0x{mem_mib * 1024 * 1024:08x}>;
    }};

    psci {{
        compatible = "arm,psci-0.2";
        method = "smc";
    }};

    timer {{
        compatible = "arm,armv8-timer";
        interrupts = <1 13 0x{timer_irq_flags:x}>, <1 14 0x{timer_irq_flags:x}>,
                     <1 11 0x{timer_irq_flags:x}>, <1 10 0x{timer_irq_flags:x}>;
        always-on;
    }};

    apb_pclk: apb-pclk {{
        compatible = "fixed-clock";
        #clock-cells = <0>;
        clock-frequency = <24000000>;
        clock-output-names = "clk24mhz";
    }};

{gic_node}

    uart: pl011@{UART_BASE:x} {{
        compatible = "arm,pl011", "arm,primecell";
        reg = <0x0 0x{UART_BASE:08x} 0x0 0x1000>;
        interrupts = <0 1 4>;
        clocks = <&apb_pclk>, <&apb_pclk>;
        clock-names = "uartclk", "apb_pclk";
    }};
}};
"""
    dts_path = _temp_file(".dts", dts)
    dtb_path = dts_path.with_suffix(".dtb")
    atexit.register(lambda p=dtb_path: p.unlink(missing_ok=True))
    try:
        subprocess.run(
            ["dtc", "-I", "dts", "-O", "dtb", "-o", str(dtb_path), str(dts_path)],
            check=True, capture_output=True,
        )
    except FileNotFoundError:
        print("[fs] 'dtc' not found — install device-tree-compiler or pass --dtb", file=sys.stderr)
        sys.exit(1)
    except subprocess.CalledProcessError as e:
        print(f"[fs] dtc failed: {e.stderr.decode()}", file=sys.stderr)
        sys.exit(1)
    return dtb_path


def _stat(prefix: str, name: str, value, unit: str = "", stream=sys.stderr) -> None:
    print(f"[{prefix}] {name:<30}{value:>14} {unit}", file=stream)


def _print_sim_stats(sim, wall: float, jit_args=None, stream=sys.stderr) -> None:
    stats = sim.stats()
    insns = int(stats.get("insn_count", sim.insn_count))
    ticks = int(stats.get("tick_count", stats.get("virtual_cycles", 0)))
    freq = int(stats.get("sim_freq", 1_000_000_000))
    ipc = float(stats.get("ipc", (insns / ticks) if ticks else 0.0))
    sim_seconds = ticks / freq if freq > 0 else 0.0
    host_mips = insns / wall / 1e6 if wall > 0.001 else 0.0

    print("---------- Begin Simulation Statistics ----------", file=stream)
    _stat("sim", "insns", insns, "insns", stream)
    _stat("sim", "ticks", ticks, "ticks", stream)
    # Guest time comes from the generic counter the guest reads (CNTVCT_EL0)
    # at the frequency it is told (CNTFRQ_EL0) -- not ticks / 1 GHz (#113).
    if "guest_seconds" in stats:
        gfreq = int(stats["guest_counter_freq"])
        _stat("sim", "guest_counter", int(stats["guest_counter_ticks"]),
              f"ticks @ {gfreq / 1e6:g} MHz (CNTFRQ_EL0)", stream)
        _stat("sim", "guest_seconds", f"{float(stats['guest_seconds']):.6f}", "s", stream)
    else:
        _stat("sim", "seconds", f"{sim_seconds:.6f}", "s (ticks at 1 GHz)", stream)
    _stat("cpu", "ipc", f"{ipc:.6f}", "insn/tick", stream)
    _stat("host", "seconds", f"{wall:.6f}", "s", stream)
    _stat("host", "mips", f"{host_mips:.3f}", "MIPS", stream)
    _stat("cpu", "final_pc", f"{sim.pc:#018x}", "", stream)

    if jit_args:
        jc = int(stats.get("jit_blocks_compiled", 0))
        je = int(stats.get("jit_blocks_executed", 0))
        jf = int(stats.get("jit_fallback_count", 0))
        _stat("jit", "blocks_compiled", jc, "blocks", stream)
        _stat("jit", "blocks_executed", je, "dispatches", stream)
        _stat("jit", "fallbacks", jf, "", stream)
        # Times the code arena filled and everything was flushed (#105).
        _stat("jit", "arena_flushes", int(stats.get("jit_arena_flushes", 0)), "", stream)
        rejects = stats.get("jit_reject_reasons", {})
        if rejects:
            total = sum(rejects.values())
            for reason, count in sorted(rejects.items(), key=lambda x: -x[1]):
                pct = count / total * 100 if total > 0 else 0
                _stat("jit", f"reject.{reason}", count, f"({pct:.1f}%)", stream)

        # Per-(reason, opcode) cross-tab — surfaces which opcodes dominate each
        # reject reason, so the next stencil to add is obvious. Top entries only
        # to keep output bounded; full map is in `stats["jit_reject_breakdown"]`.
        breakdown = stats.get("jit_reject_breakdown", {})
        if breakdown:
            top_n = 12
            entries = sorted(breakdown.items(), key=lambda x: -x[1])
            shown = entries[:top_n]
            other_count = sum(c for _, c in entries[top_n:])
            total = sum(breakdown.values())
            for key, count in shown:
                pct = count / total * 100 if total > 0 else 0
                # Key format is "reason:opcode" — render as one stat line each.
                _stat("jit", f"reject_top.{key}", count, f"({pct:.1f}%)", stream)
            if other_count > 0:
                pct = other_count / total * 100 if total > 0 else 0
                _stat("jit", f"reject_top.<other:{len(entries) - top_n} entries>",
                      other_count, f"({pct:.1f}%)", stream)

        # Per-opcode flat histogram (across all reasons) — useful when you want
        # to know "which opcode trips JIT compile most often" regardless of why.
        unsup_ops = stats.get("jit_unsupported_opcodes", {})
        if unsup_ops:
            top_n = 10
            entries = sorted(unsup_ops.items(), key=lambda x: -x[1])
            total = sum(unsup_ops.values())
            for opcode, count in entries[:top_n]:
                pct = count / total * 100 if total > 0 else 0
                _stat("jit", f"unsupported_op.{opcode}", count, f"({pct:.1f}%)", stream)

    print("----------  End Simulation Statistics  ----------", file=stream)


class _SigintFlag:
    def __init__(self) -> None:
        self.triggered = False

    def handler(self, _signum, _frame) -> None:
        self.triggered = True


def _stop_outcome(stop_reason: str, exit_code: int) -> tuple[str, int | None]:
    """What a run's stop reason means: (kind, process exit status).

    kind is "exit" (the guest exited or powered off), "interrupt" (Ctrl-C),
    "stopped" (any other stop) or "limit" (the instruction budget ran out,
    stop reason "quantum"). The status is None when the script should return
    normally.
    """
    # run()/run_jit() report a guest exit as "exit:<code>" (#199).
    if stop_reason == "exit" or stop_reason.startswith("exit:"):
        return "exit", exit_code
    if stop_reason == "interrupt":
        return "interrupt", 130
    if stop_reason != "quantum":
        return "stopped", 1
    return "limit", None


def main():
    args = parse_args()

    # Handle help requests for --cpu and --machine
    if args.cpu in ("help", "?", "list"):
        _print_cpu_help()
        return
    if args.machine in ("help", "?", "list"):
        _print_machine_help()
        return

    if not os.path.isfile(args.kernel):
        print(f"[fs] kernel not found: {args.kernel}", file=sys.stderr)
        sys.exit(1)

    _validate_kernel_cpu_topology(args.kernel, args.smp)

    if args.dtb and not os.path.isfile(args.dtb):
        print(f"[fs] DTB not found: {args.dtb}", file=sys.stderr)
        sys.exit(1)

    # When --append is given it will override DTB bootargs in Rust.
    # When no DTB is given, bake --append (or default) into the generated DTB.
    virtfs = _parse_virtfs(args.virtfs) if args.virtfs else None
    if virtfs and args.dtb:
        print("[fs] --virtfs needs the generated DTB; drop --dtb", file=sys.stderr)
        sys.exit(1)

    dtb_path = args.dtb
    if virtfs:
        # The Rust DTB carries the PCI host and GICv2m nodes the 9p function
        # needs; the dtc template below has neither (#192).
        dtb_path = "(generated by helm)"
        append_override = args.append or DEFAULT_APPEND
        dtb_bytes = None
        dtb_arg = None
    elif not dtb_path:
        baked_cmdline = args.append or DEFAULT_APPEND
        dtb_path = str(
            generate_virt_dtb(
                args.mem_mib,
                args.initrd,
                baked_cmdline,
                args.smp,
                args.gic_version,
            )
        )
        # Bootargs already baked in; don't double-apply via Rust patcher.
        append_override = None
        dtb_bytes = Path(dtb_path).read_bytes()
        dtb_arg = None
    else:
        append_override = args.append or None
        dtb_bytes = None
        dtb_arg = dtb_path

    timing = _build_timing_string(args.timing, args)
    boot_el = _resolve_boot_el(args)
    print(f"[fs] kernel={args.kernel}  dtb={dtb_path}  "
          f"initrd={args.initrd or '(none)'}  cpu={args.cpu}  timing={timing}  smp={args.smp}")
    if boot_el is not None:
        print(f"[fs] boot-el={boot_el}")

    sim = _helm_ng.build_simulation(
        isa="aarch64",
        mode="fs",
        timing=timing,
        mem_mib=args.mem_mib,
    )

    # Apply ARM core model (ID registers, MIDR, feature bits)
    sim.load_kernel(
        kernel=args.kernel,
        dtb=dtb_arg,
        dtb_bytes=dtb_bytes,
        initrd=args.initrd or None,
        append=append_override,
        num_cpus=args.smp,
        gic_version=args.gic_version,
        boot_el=boot_el,
    )

    if virtfs:
        sim.add_virtio_9p(virtfs["path"], mount_tag=virtfs["mount_tag"],
                          readonly=virtfs["readonly"])
        print(f"[fs] virtfs={virtfs['path']} tag={virtfs['mount_tag']}"
              f"{' readonly' if virtfs['readonly'] else ''}")

    # Apply ARM core model AFTER load_kernel so a64_state exists.
    try:
        sim.set_cpu_model(args.cpu, arch_version=args.arch_version, pauth=args.pauth)
        print(f"[fs] cpu={args.cpu}"
              + (f" arch={args.arch_version}" if args.arch_version else "")
              + (f" pauth={args.pauth}" if args.pauth else ""))
    except Exception as e:
        if args.arch_version or args.pauth:
            # An explicit version or algorithm the model cannot take is a
            # configuration error, not something to boot past.
            sys.exit(f"[fs] error: {e}")
        print(f"[fs] Warning: could not set cpu model '{args.cpu}': {e}", file=sys.stderr)

    if args.tick_scale > 1:
        sim.set_tick_scale(args.tick_scale)
        print(f"[fs] tick-scale={args.tick_scale}")

    for spec in args.plugin:
        name, plugin_args = spec.split(":", 1) if ":" in spec else (spec, "")
        sim.add_plugin(name, plugin_args)
        if plugin_args:
            print(f"[fs] plugin={name} args={plugin_args}")
        else:
            print(f"[fs] plugin={name}")

    if args.jit:
        sim.set_jit(True, split_wx=args.jit_split_wx)
        print("[fs] jit=on")

    if args.jit_interp:
        parts = args.jit_interp.split("-")
        if len(parts) == 2:
            start = int(parts[0], 16)
            end = int(parts[1], 16)
            sim.set_jit_interp_range(start, end)
            print(f"[fs] jit-interp={start:#x}-{end:#x}")

    if getattr(args, 'jit_verify', False):
        sim.set_jit_verify(True)
        print("[fs] jit-verify=on")

    if args.jit_only:
        parts = args.jit_only.split("-")
        if len(parts) == 2:
            start = int(parts[0], 16)
            end = int(parts[1], 16)
            sim.set_jit_only_range(start, end)
            print(f"[fs] jit-only={start:#x}-{end:#x}")

    t0 = time.monotonic()
    chunk = 10_000_000
    remaining = args.max_insns
    stop_reason = "quantum"
    wall = 0.0
    last_progress = 0.0  # wall-clock time of last progress print
    last_insns = 0  # instruction count at the last progress print
    interrupted = False
    sigint = _SigintFlag()
    old_sigint = signal.getsignal(signal.SIGINT)
    signal.signal(signal.SIGINT, sigint.handler)

    try:
        while remaining > 0:
            if sigint.triggered:
                interrupted = True
                stop_reason = "interrupt"
                print(f"\n[fs] interrupted after {sim.insn_count:,} instructions", file=sys.stderr)
                break
            n = min(chunk, remaining)
            before = sim.insn_count
            stop_reason = sim.run_jit(n) if args.jit else sim.run(n)
            # Count what retired, not what was asked for (#119); a chunk
            # that retired nothing still counts in full, so the loop ends.
            retired = sim.insn_count - before
            remaining -= retired if retired else n
            wall = time.monotonic() - t0
            if stop_reason != "quantum":
                break
            if wall > 2.0 and wall - last_progress >= 5.0:
                # The running average hides a phase change (boot -> idle);
                # show the last interval's rate next to it (#113).
                insns_now = sim.insn_count
                mips = insns_now / wall / 1e6
                mips_last = (insns_now - last_insns) / (wall - last_progress) / 1e6
                last_progress, last_insns = wall, insns_now
                # getattr: a binary older than #113 has no such property.
                guest = getattr(sim, "guest_seconds", None)
                guest_txt = f"  guest {guest:.1f}s" if guest is not None else ""
                print(f"\r[fs] {insns_now/1e6:.0f}M insns  {wall:.0f}s  {mips:.0f} MIPS avg"
                      f"  {mips_last:.0f} MIPS last{guest_txt}  PC={sim.pc:#x}   ",
                      end="", file=sys.stderr, flush=True)
    except KeyboardInterrupt:
        interrupted = True
        stop_reason = "interrupt"
        wall = time.monotonic() - t0
        if wall > 2.0:
            print(file=sys.stderr)
        print("\n[fs] interrupted by Ctrl+C", file=sys.stderr)
    finally:
        signal.signal(signal.SIGINT, old_sigint)
        wall = time.monotonic() - t0
        sim.finish()

    if wall > 2.0 and not interrupted:
        print(file=sys.stderr)

    wall = time.monotonic() - t0
    mips = sim.insn_count / wall / 1e6 if wall > 0.001 else 0

    kind, status = _stop_outcome(stop_reason, sim.exit_code)
    if kind == "exit":
        print(f"[fs] exited with code {sim.exit_code}")
    elif kind == "interrupt":
        print(f"[fs] interrupted at PC={sim.pc:#x}", file=sys.stderr)
    elif kind == "stopped":
        print(f"[fs] stopped: {stop_reason} at PC={sim.pc:#x}", file=sys.stderr)
    else:
        print(f"[fs] hit instruction limit at PC={sim.pc:#x}")

    print(f"[fs] {sim.insn_count:,} insns  {wall:.2f}s  {mips:.0f} MIPS")
    _print_sim_stats(sim, wall, jit_args=args.jit, stream=sys.stderr)

    if status is not None:
        sys.exit(status)


if __name__ == "__main__":
    main()
