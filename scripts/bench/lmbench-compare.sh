#!/usr/bin/env bash
# Run a subset of lmbench on QEMU and on helm and report the results side by side.
# Usage: lmbench-compare.sh [BENCH_DIR]   (default: <main checkout>/tmp/bench)
# Writes <BENCH_DIR>/results/<timestamp>/: report.md, report.csv, {qemu,helm}-console.log
# (serial console) and {qemu,helm}-console-run.log (guest run.sh output).
#
# Environment:
#   BENCHES   ';'-separated lmbench command lines, program name first, e.g.
#             BENCHES='lat_syscall null;bw_mem 1m rd'   (default: see below)
#   JIT       1 (default) runs helm with --jit; 0 runs the interpreter
#   MAX_INSNS helm guest instruction budget (default 20000000000)
#   QEMU_TIMEOUT, HELM_TIMEOUT  wall-clock seconds per simulator (1800, 3600)
#   HELM      helm-system-aarch64 binary (default <this checkout>/target/release/...)
#   NREP, NWARM  lmbench -N / -W (default 3 / 1) to keep repetitions low
# A benchmark that fails or does not finish on one simulator shows as n/a.
# Runs without root. Missing pieces are built with the other scripts here.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
main=$(dirname "$(git -C "$here" rev-parse --path-format=absolute --git-common-dir)")
bench=${1:-$main/tmp/bench}
DEFAULT_BENCHES='lat_syscall null;lat_syscall read;lat_syscall write;lat_syscall stat /mnt/run.sh;lat_proc fork;lat_ctx -s 0 2;bw_mem 64k rd;bw_mem 64k wr;lat_mem_rd 1 64'
BENCHES=${BENCHES:-$DEFAULT_BENCHES}
JIT=${JIT:-1}
NREP=${NREP:-3}
NWARM=${NWARM:-1}

[ -f "$bench/bench-initramfs.gz" ] || "$here/build-initramfs.sh" "$bench"
[ -x "$bench/lmbench/bin/lat_syscall" ] || "$here/build-lmbench.sh" "$bench"

out=$bench/results/$(date +%Y%m%d-%H%M%S)
mkdir -p "$out"
echo "results: $out"

# run.sh for the guest: "== cmd ==", the program's output, then "rc=N".
runsh=$out/run.sh
{
  echo '#!/bin/sh'
  echo 'T=; command -v timeout >/dev/null 2>&1 && T="timeout ${BENCH_TIMEOUT:-1200}"'
  IFS=';' read -r -a list <<<"$BENCHES"
  for b in "${list[@]}"; do
    prog=${b%% *}; rest=
    [ "$b" != "$prog" ] && rest=${b#* }
    echo "echo '== $b =='"
    echo "\$T /mnt/bin/$prog -W $NWARM -N $NREP $rest 2>&1; echo rc=\$?"
  done
  echo 'exit 0'
} >"$runsh"

printf '%s\n' "$BENCHES" | tr ';' '\n' >"$out/benches.txt"

run_one() { # name cmd...  -> sets <name>_wall, <name>_status
  local name=$1; shift
  local t0=$SECONDS rc=0
  "$@" >"$out/$name-smoke.log" 2>&1 || rc=$?
  printf -v "${name}_wall" %s $((SECONDS - t0))
  printf -v "${name}_status" %s "$([ $rc = 0 ] && echo ok || echo "failed (rc=$rc)")"
}

echo "== QEMU"
run_one qemu env KEEP_LOG="$out/qemu-console.log" QEMU_TIMEOUT="${QEMU_TIMEOUT:-1800}" \
  "$here/qemu-smoke.sh" "$bench" "$runsh"
echo "   ${qemu_status}, ${qemu_wall}s"

echo "== helm (JIT=$JIT)"
helm_env=(KEEP_LOG="$out/helm-console.log" JIT="$JIT" MAX_INSNS="${MAX_INSNS:-20000000000}")
[ -n "${HELM:-}" ] && helm_env+=(HELM="$HELM")
run_one helm timeout "${HELM_TIMEOUT:-3600}" env "${helm_env[@]}" "$here/helm-smoke.sh" "$bench" "$runsh"
echo "   ${helm_status}, ${helm_wall}s"

insns=$(sed -n 's/^\[fs\] \([0-9,]*\) insns .*/\1/p' "$out/helm-console.log" 2>/dev/null | tail -1 | tr -d , || true)
python3 -I - "$out" "$qemu_wall" "$qemu_status" "$helm_wall" "$helm_status" "${insns:-}" "$JIT" <<'PY'
import json, sys
d, qw, qs, hw, hs, ins, jit = sys.argv[1:]
benches = [l for l in open(d + "/benches.txt").read().splitlines() if l]
json.dump({"benches": benches, "qemu_wall": int(qw), "qemu_status": qs,
           "helm_wall": int(hw), "helm_status": hs,
           "helm_insns": int(ins) if ins else None, "jit": jit == "1"},
          open(d + "/meta.json", "w"))
PY
python3 -I "$here/lmbench-report.py" "$out"
echo "report: $out/report.md"
