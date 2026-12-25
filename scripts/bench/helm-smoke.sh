#!/usr/bin/env bash
# Boot the bench initramfs on helm with a virtio-9p share and check run.sh ran.
# Usage: helm-smoke.sh [BENCH_DIR [RUN_SH]]   (default: <main checkout>/tmp/bench)
# The helm twin of qemu-smoke.sh (#192). With RUN_SH, that script replaces the
# built-in smoke script, the lmbench binaries (BENCH_DIR/lmbench/bin) are
# copied into the share as /mnt/bin, and run.log is printed.
# Environment: HELM (default <this checkout>/target/release/helm-system-aarch64),
# JIT=1 to run with --jit, MAX_INSNS (default 3000000000), KEEP_LOG=<file>.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
top=$(git -C "$here" rev-parse --show-toplevel)
if [ $# -ge 1 ] && [ -n "$1" ]; then
  bench=$1
else
  bench=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")/tmp/bench
fi
[ -f "$bench/bench-initramfs.gz" ] || "$here/build-initramfs.sh" "$bench"
helm=${HELM:-$top/target/release/helm-system-aarch64}
[ -x "$helm" ] || { echo "no helm binary at $helm (cargo build --release -p helm-cli)" >&2; exit 1; }

share=$(mktemp -d "$bench/share.XXXXXX")
trap 'rm -rf "$share"' EXIT
runsh=${2:-}
if [ -n "$runsh" ]; then
  cp "$runsh" "$share/run.sh"
  [ -d "$bench/lmbench/bin" ] && { mkdir -p "$share/bin"; cp "$bench/lmbench/bin"/* "$share/bin/"; }
else
  echo "hello from the host" > "$share/hostfile.txt"
  cat >"$share/run.sh" <<'RUN'
#!/bin/sh
uname -a > /mnt/out.txt
cat /mnt/hostfile.txt >> /mnt/out.txt
RUN
fi

jit=()
[ "${JIT:-0}" = 1 ] && jit=(--jit)
log=$share/console.log
start=$(date +%s)
rc=0
"$helm" "$top/examples/fs/virt.py" --kernel "$bench/vmlinuz-virt" \
  --initrd "$bench/bench-initramfs.gz" --virtfs "$share,mount_tag=host0" \
  --max-insns "${MAX_INSNS:-3000000000}" "${jit[@]}" \
  </dev/null 2>&1 | tee "$log" || rc=$?
# virt.py exits with the guest's exit code on a poweroff (#199); the
# console markers below stay the pass criterion, since they also show that
# run.sh ran.
echo "helm exit: $rc  wall: $(( $(date +%s) - start ))s"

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
grep -q 'hello from the host' "$share/out.txt" || fail "out.txt lacks the host file"
echo "--- out.txt"; cat "$share/out.txt"
echo "PASS"
