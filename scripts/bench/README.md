# scripts/bench

Guest-side plumbing for running benchmarks unattended on QEMU and helm (#191).

- `build-initramfs.sh [OUT_DIR]` builds `OUT_DIR/bench-initramfs.gz` and copies
  `OUT_DIR/vmlinuz-virt`. Default `OUT_DIR` is `tmp/bench` in the main checkout
  (gitignored; nothing downloaded or generated is committed). Downloads are cached
  in `OUT_DIR/cache`. Needs `curl`, `cpio`, `gzip`, and `unsquashfs` or `7z`; no root.
- `qemu-smoke.sh [BENCH_DIR]` boots the image on `qemu-system-aarch64 -M virt` with
  a `-virtfs` share tagged `host0` holding a `run.sh` that writes `out.txt`, and
  checks that the guest mounted the share, ran the script and powered off.
  `KEEP_LOG=<file>` saves the console log.

- `helm-smoke.sh [BENCH_DIR [RUN_SH]]` is the same check on helm (#192): it boots
  `examples/fs/virt.py --virtfs <share>,mount_tag=host0` with
  `target/release/helm-system-aarch64` (override with `HELM=`), `JIT=1` for
  `--jit`, `MAX_INSNS` (default 3e9). The default `run.sh` writes `uname -a`
  and a host-written file into `out.txt`.

## Running the image on helm

helm's virtio-9p device stands in for QEMU's `-virtfs` (#192):

    cargo build --release -p helm-cli
    target/release/helm-system-aarch64 examples/fs/virt.py \
        --kernel tmp/bench/vmlinuz-virt --initrd tmp/bench/bench-initramfs.gz \
        --virtfs /path/to/share[,mount_tag=host0][,readonly] [--jit]

`--virtfs` boots with helm's generated device tree (the PCI host plus the
GICv2m MSI frame the virtio-pci function needs); it cannot be combined with
`--dtb`. From Python, call `sim.add_virtio_9p(path, mount_tag="host0",
readonly=False)` after `load_kernel()` without a DTB, or map a
`PciVirtio9p(name, path=..., mount_tag=...)` in a `System`. The share is
confined to `path` (no `..` or symlink escapes) and is not checkpointable.
A smoke run takes about 0.94e9 guest instructions: ~25-35 s with `--jit`,
~3 min without.

## The image

The stock Alpine `initramfs-virt` with a second cpio appended (the kernel unpacks
concatenated archives in order, so later files win). The extra archive holds the
9p modules and a new `/init`, which mounts proc/sys/devtmpfs, `insmod`s
`netfs`, `9pnet`, `9pnet_virtio`, `9p`, mounts the share at `/mnt`
(`-t 9p -o trans=virtio,version=9p2000.L,msize=262144`), runs `/mnt/run.sh` with
output to `/mnt/run.log`, syncs and `poweroff -f`. The mount tag defaults to
`host0`; override with `bench.tag=<tag>` on the kernel command line. Console
markers: `BENCH: mounted`, `BENCH: run.sh exit=<n>`, `BENCH: done`.

## Pinned sources (sha256 checked)

Base `https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/aarch64/netboot/`
(Alpine 3.25.1, kernel `7.3.9-0-virt`):

| file | sha256 |
|---|---|
| `vmlinuz-virt` | `76c75d9e2f489ff3616ab70108891d4a5966e5dd96065a4bd17f0738c213e85a` |
| `initramfs-virt` | `bcb5d2b6662334fe1aaa75b1d04e0a7f66215bc8594b6f25e2c112c1b28dc2be` |
| `modloop-virt` | `6d7a213d43840d95379fc57b8ff9eb23ad054029776cc3f95c9cae10e76aa3e9` |

The 9p modules are taken from the modloop (their `vermagic` is checked against
`7.3.9-0-virt`). The `linux-virt` .apk for this exact version is no longer on the
CDN, which is why the modloop is used. Point releases will replace these files; a
sha256 mismatch fails the build loudly. These URLs are independent of
`scripts/resources.json` (#40).

## lmbench (static aarch64)

`build-lmbench.sh [OUT_DIR]` cross-builds lmbench3 with the host `clang` (plus
`ld.lld`, `llvm-ar`, `make`, `curl`, `tar`); no aarch64 gcc, root, or container
is needed. Output: `tmp/bench/lmbench/bin/<benchmark>` (static aarch64 ELF),
build log in `tmp/bench/lmbench/build.log`. Everything is downloaded into
`tmp/bench/cache/dl` and checked against a pinned sha256.

Pinned sources:

- lmbench-3.0-a9, from SourceForge
  (`downloads.sourceforge.net/project/lmbench/development/lmbench-3.0-a9/lmbench-3.0-a9.tgz`),
  sha256 `cbd5777d15f44eab7666dcac418054c3c09df99826961a397d9acf43d8a2a551`.
- Alpine v3.25 aarch64 packages, unpacked into `tmp/bench/cache/sysroot-aarch64`:
  musl 1.2.6-r7, musl-dev 1.2.6-r7, linux-headers 7.2.1-r0, libtirpc-dev and
  libtirpc-static 1.3.5-r1 (rpc headers and `libtirpc-nokrb.a`, which
  `bench.h` and `lat_rpc` need), compiler-rt 23.1.6-r0 (builtins). The
  sha256s are in the script.

lmbench's `scripts/build` probes the host, so the script instead calls `make`
on `src/` with `CC`, `OS` and `O` set and the feature macros (`HAVE_uint`,
`HAVE_socklen_t`, `HAVE_uint64_t`, `HAVE_int64_t`) given on the command line.
The sources are built `-std=gnu89 -w` (K&R-era C). No lmbench source is patched.

All 46 programs in the Makefile's `EXES` and the optional `OPT_EXES` that
build (including `lat_rpc`) are produced; none are left out. Only the
programs are built, not the `lmbench` run scripts or the `results` flow, which
need a full userland (gawk, a shell with more than busybox ash); run the
programs directly.

Run them in the guest (kernel 7.3.9 virt) by passing a run script:

    scripts/bench/qemu-smoke.sh "" my-run.sh

This copies `lmbench/bin` to `/mnt/bin` in the share, boots, and prints
`run.log`. Example `my-run.sh`: `/mnt/bin/lat_syscall null`,
`/mnt/bin/bw_mem 1m rd`, `/mnt/bin/lat_mem_rd 1 128`.

## Comparing QEMU and helm

    scripts/bench/lmbench-compare.sh [BENCH_DIR]

Runs one lmbench subset on QEMU (TCG, pinned with `-accel tcg`, never KVM) and on helm, each once, through
`qemu-smoke.sh` and `helm-smoke.sh`, and writes `report.md`, `report.csv` and
both simulators' console and `run.sh` logs to
`BENCH_DIR/results/<timestamp>/`. Missing images or lmbench binaries are
built first. No root is needed. Success is judged from the guest's `BENCH:`
markers and the parsed `run.log`, which also show that each benchmark ran.

Default subset: `lat_syscall null|read|write|stat`, `lat_proc fork`,
`lat_ctx -s 0 2`, `bw_mem 64k rd|wr`, `lat_mem_rd 1 64`. Every program is run
with `-W 1 -N 3` to keep repetitions low. Environment:

- `BENCHES='lat_syscall null;bw_mem 1m rd'` replaces the subset (`;`-separated
  command lines, program name first).
- `JIT=0` runs helm's interpreter (about 8x slower); the default is `--jit`.
- `MAX_INSNS`, `HELM_TIMEOUT`, `QEMU_TIMEOUT`, `HELM`, `NREP`, `NWARM`.

A benchmark that fails or does not finish on one simulator shows as `n/a`; the
report is still written. `lmbench-parse.py` extracts one number per benchmark
(`lat_mem_rd` reports the latency at the largest size). The helm/QEMU column is
the raw ratio of the two guest-measured numbers; helm's guest clock is its
modelled time, not host time, so latencies and bandwidths compare the
modelled machines, while the wall times in the report compare the simulators.
