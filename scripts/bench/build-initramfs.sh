#!/usr/bin/env bash
# Build a benchmark initramfs for the Alpine 7.3.9-0-virt aarch64 kernel.
#
# Usage: build-initramfs.sh [OUT_DIR]     (default: <main checkout>/tmp/bench)
#
# Downloads the pinned Alpine v3.25.1 netboot kernel, stock initramfs and
# modloop, extracts the 9p modules (and netfs) from the modloop, and writes
#   OUT_DIR/vmlinuz-virt          the stock kernel
#   OUT_DIR/bench-initramfs.gz    stock initramfs + extra cpio (modules + /init)
# Nothing here is committed; OUT_DIR is under the gitignored tmp/.
set -euo pipefail

KVER=7.3.9-0-virt
BASE=https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/aarch64/netboot
SHA_VMLINUZ=76c75d9e2f489ff3616ab70108891d4a5966e5dd96065a4bd17f0738c213e85a
SHA_INITRAMFS=bcb5d2b6662334fe1aaa75b1d04e0a7f66215bc8594b6f25e2c112c1b28dc2be
SHA_MODLOOP=6d7a213d43840d95379fc57b8ff9eb23ad054029776cc3f95c9cae10e76aa3e9
# Load order = dependency order from modules.dep.
MODULES=(
  kernel/fs/netfs/netfs.ko
  kernel/net/9p/9pnet.ko
  kernel/net/9p/9pnet_virtio.ko
  kernel/fs/9p/9p.ko
)

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [ $# -ge 1 ]; then
  out=$1
else
  common=$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)
  out=$(dirname "$common")/tmp/bench
fi
mkdir -p "$out/cache"
out=$(cd "$out" && pwd)

fetch() { # name sha
  local f=$out/cache/$1
  if [ -f "$f" ] && echo "$2  $f" | sha256sum -c --status; then return; fi
  echo "fetching $BASE/$1"
  curl -fsSL -o "$f.part" "$BASE/$1"
  echo "$2  $f.part" | sha256sum -c --status || { echo "sha256 mismatch for $1" >&2; rm -f "$f.part"; exit 1; }
  mv "$f.part" "$f"
}
fetch vmlinuz-virt "$SHA_VMLINUZ"
fetch initramfs-virt "$SHA_INITRAMFS"
fetch modloop-virt "$SHA_MODLOOP"

stage=$(mktemp -d "$out/stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mods=$stage/mods
mkdir -p "$mods" "$stage/root"

# The modloop is a squashfs; use unsquashfs if present, else 7z.
want=()
for m in "${MODULES[@]}"; do want+=("modules/$KVER/$m"); done
if command -v unsquashfs >/dev/null; then
  unsquashfs -q -f -d "$mods" "$out/cache/modloop-virt" "${want[@]}" >/dev/null
elif command -v 7z >/dev/null; then
  (cd "$mods" && 7z x -y "$out/cache/modloop-virt" "${want[@]}" >/dev/null)
else
  echo "need unsquashfs or 7z to unpack the modloop" >&2; exit 1
fi

dest=$stage/root/usr/lib/modules/$KVER
for m in "${MODULES[@]}"; do
  src=$mods/modules/$KVER/$m
  [ -f "$src" ] || { echo "missing $m in modloop" >&2; exit 1; }
  vm=$(grep -a -o -m1 'vermagic=[^ ]*' "$src" | head -n1 || true)
  [ "$vm" = "vermagic=$KVER" ] || { echo "$m: $vm does not match $KVER" >&2; exit 1; }
  install -D -m 0644 "$src" "$dest/$m"
done

{
  printf '#!/bin/sh\nKVER=%s\nMODS="' "$KVER"
  printf '%s ' "${MODULES[@]}"
  printf '"\n'
  cat <<'INIT'
# Benchmark init: load 9p, mount the host share at /mnt, run /mnt/run.sh.
# Kernel cmdline options: bench.tag=<mount tag> (default host0).
/bin/busybox --install -s /bin 2>/dev/null
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc proc /proc
mount -t sysfs sys /sys
mount -t devtmpfs dev /dev
exec </dev/console >/dev/console 2>&1

finish() { sync; echo "BENCH: done"; poweroff -f; sleep 60; }

tag=host0
for w in $(cat /proc/cmdline); do
  case $w in bench.tag=*) tag=${w#bench.tag=} ;; esac
done

for m in $MODS; do
  insmod "/lib/modules/$KVER/$m" || { echo "BENCH: insmod $m failed"; finish; }
done

mkdir -p /mnt
if ! mount -t 9p -o trans=virtio,version=9p2000.L,msize=262144 "$tag" /mnt; then
  echo "BENCH: mount of 9p tag '$tag' failed"
  finish
fi
echo "BENCH: mounted"

rc=0
if [ -f /mnt/run.sh ]; then
  sh /mnt/run.sh >/mnt/run.log 2>&1 || rc=$?
else
  echo "BENCH: no /mnt/run.sh"
  rc=127
fi
echo "BENCH: run.sh exit=$rc"
finish
INIT
} >"$stage/root/init"
chmod 0755 "$stage/root/init"

(cd "$stage/root" && find . | LC_ALL=C sort | cpio -o -H newc --quiet --owner=0:0 | gzip -9n) >"$stage/extra.cpio.gz"
cat "$out/cache/initramfs-virt" "$stage/extra.cpio.gz" >"$out/bench-initramfs.gz"
cp -f "$out/cache/vmlinuz-virt" "$out/vmlinuz-virt"
echo "wrote $out/bench-initramfs.gz and $out/vmlinuz-virt"
