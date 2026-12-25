#!/usr/bin/env python3
"""Build report.md / report.csv from one lmbench-compare results directory.

Usage: python3 -I lmbench-report.py RESULTS_DIR
Reads qemu-console-run.log, helm-console-run.log and meta.json (wall times, helm insn count)
from RESULTS_DIR; the benchmark order comes from meta.json["benches"].
"""
import csv, importlib.util, json, os, sys

here = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("lmbench_parse", os.path.join(here, "lmbench-parse.py"))
lp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lp)


def load(path):
    try:
        return lp.parse(open(path, errors="replace").read())
    except OSError:
        return {}


def fmt(v):
    return "n/a" if v is None else f"{v:,.0f}" if v >= 100 else f"{v:.3g}"


d = sys.argv[1]
meta = json.load(open(os.path.join(d, "meta.json")))
q, h = load(os.path.join(d, "qemu-console-run.log")), load(os.path.join(d, "helm-console-run.log"))
rows = []
for b in meta["benches"]:
    qv, hv = q.get(b), h.get(b)
    unit = (qv or hv or ("", ""))[1]
    ratio = hv[0] / qv[0] if qv and hv and qv[0] > 0 else None
    rows.append((b, unit, qv and qv[0], hv and hv[0], ratio))

with open(os.path.join(d, "report.csv"), "w", newline="") as f:
    w = csv.writer(f)
    w.writerow(["benchmark", "unit", "qemu", "helm", "helm_over_qemu"])
    for b, u, qv, hv, r in rows:
        w.writerow([b, u, "" if qv is None else qv, "" if hv is None else hv, "" if r is None else f"{r:.4g}"])

out = ["| benchmark | unit | QEMU | helm | helm/QEMU |", "|---|---|---:|---:|---:|"]
for b, u, qv, hv, r in rows:
    out.append(f"| `{b}` | {u} | {fmt(qv)} | {fmt(hv)} | {'n/a' if r is None else f'{r:.3g}x'} |")
out.append("")
mode = "--jit" if meta.get("jit") else "interpreter"
out.append(f"- QEMU (`-accel tcg`, `-cpu max`): wall {meta['qemu_wall']} s, status {meta['qemu_status']}")
ins = meta.get("helm_insns")
out.append(f"- helm ({mode}): wall {meta['helm_wall']} s, "
           f"{'%s guest insns' % format(ins, ',') if ins else 'insn count n/a'}, status {meta['helm_status']}")
out.append("- Units: us/ns are latencies (lower is better); MB/s is bandwidth (higher is better). "
           "helm/QEMU is the raw value ratio.")
md = "\n".join(out) + "\n"
open(os.path.join(d, "report.md"), "w").write(md)
print(md)
