#!/usr/bin/env bash
# Boot the bench initramfs on QEMU with a 9p share and check run.sh ran.
# Usage: qemu-smoke.sh [BENCH_DIR [RUN_SH]]   (default: <main checkout>/tmp/bench)
# Environment: QEMU_TIMEOUT seconds (default 180), KEEP_LOG=<file>.
# With RUN_SH, that script replaces the built-in smoke script, the lmbench
# binaries (BENCH_DIR/lmbench/bin) are copied into the share as /mnt/bin, and
# run.log is printed. The default smoke checks (out.txt) are skipped.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [ $# -ge 1 ] && [ -n "$1" ]; then
  bench=$1
else
  bench=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")/tmp/bench
fi
[ -f "$bench/bench-initramfs.gz" ] || "$here/build-initramfs.sh" "$bench"

share=$(mktemp -d "$bench/share.XXXXXX")
trap 'rm -rf "$share"' EXIT
runsh=${2:-}
if [ -n "$runsh" ]; then
  cp "$runsh" "$share/run.sh"
  [ -d "$bench/lmbench/bin" ] && { mkdir -p "$share/bin"; cp "$bench/lmbench/bin"/* "$share/bin/"; }
else
cat >"$share/run.sh" <<'RUN'
#!/bin/sh
uname -a > /mnt/out.txt
head -n 8 /proc/cpuinfo >> /mnt/out.txt
RUN
fi

log=$share/console.log
rc=0
# -accel tcg: always QEMU's software emulator, never KVM/HVF, so the QEMU column
# measures TCG on every host (#202).
timeout "${QEMU_TIMEOUT:-180}" qemu-system-aarch64 -M virt -accel tcg -cpu max -m 1G -nographic -no-reboot \
  -kernel "$bench/vmlinuz-virt" -initrd "$bench/bench-initramfs.gz" \
  -append "console=ttyAMA0" \
  -virtfs "local,path=$share,mount_tag=host0,security_model=none,id=host0" \
  </dev/null 2>&1 | tee "$log" || rc=$?
echo "qemu exit: ${PIPESTATUS[0]:-$rc}"

# Keep the logs before judging the run, so a failed run can still be inspected.
if [ -n "${KEEP_LOG:-}" ]; then
  cp "$log" "$KEEP_LOG"
  [ -f "$share/run.log" ] && cp "$share/run.log" "${KEEP_LOG%.log}-run.log"
fi

fail() { echo "FAIL: $*" >&2; exit 1; }
grep -q 'BENCH: mounted' "$log" || fail "share was not mounted"
grep -q 'BENCH: run.sh exit=0' "$log" || fail "run.sh did not exit 0"
grep -q 'BENCH: done' "$log" || fail "guest did not finish"
if [ -n "$runsh" ]; then
  echo "--- run.log"; cat "$share/run.log"
  echo "PASS"; exit 0
fi
[ -s "$share/out.txt" ] || fail "out.txt missing"
grep -q '^Linux' "$share/out.txt" || fail "out.txt lacks uname output"
echo "--- out.txt"; cat "$share/out.txt"
echo "PASS"
