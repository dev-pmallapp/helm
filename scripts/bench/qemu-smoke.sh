#!/usr/bin/env bash
# Boot the bench initramfs on QEMU with a 9p share and check run.sh ran.
# Usage: qemu-smoke.sh [BENCH_DIR]    (default: <main checkout>/tmp/bench)
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [ $# -ge 1 ]; then
  bench=$1
else
  bench=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")/tmp/bench
fi
[ -f "$bench/bench-initramfs.gz" ] || "$here/build-initramfs.sh" "$bench"

share=$(mktemp -d "$bench/share.XXXXXX")
trap 'rm -rf "$share"' EXIT
cat >"$share/run.sh" <<'RUN'
#!/bin/sh
uname -a > /mnt/out.txt
head -n 8 /proc/cpuinfo >> /mnt/out.txt
RUN

log=$share/console.log
rc=0
timeout 180 qemu-system-aarch64 -M virt -cpu max -m 1G -nographic -no-reboot \
  -kernel "$bench/vmlinuz-virt" -initrd "$bench/bench-initramfs.gz" \
  -append "console=ttyAMA0" \
  -virtfs "local,path=$share,mount_tag=host0,security_model=none,id=host0" \
  </dev/null 2>&1 | tee "$log" || rc=$?
echo "qemu exit: ${PIPESTATUS[0]:-$rc}"

fail() { echo "FAIL: $*" >&2; exit 1; }
grep -q 'BENCH: mounted' "$log" || fail "share was not mounted"
grep -q 'BENCH: run.sh exit=0' "$log" || fail "run.sh did not exit 0"
grep -q 'BENCH: done' "$log" || fail "guest did not finish"
[ -s "$share/out.txt" ] || fail "out.txt missing"
grep -q '^Linux' "$share/out.txt" || fail "out.txt lacks uname output"
echo "--- out.txt"; cat "$share/out.txt"
[ -n "${KEEP_LOG:-}" ] && cp "$log" "$KEEP_LOG"
echo "PASS"
