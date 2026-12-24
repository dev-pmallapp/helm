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
