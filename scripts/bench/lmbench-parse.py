#!/usr/bin/env python3
"""Parse a lmbench-compare run.log into {bench: (value, unit)} (JSON on stdout).

Usage: python3 -I lmbench-parse.py RUN_LOG
The log has blocks: "== name ==", the program output, then "rc=N".
A benchmark with rc != 0, or an output without a number, is omitted.
"""
import json, re, sys

NUM = r"[-+]?\d+(?:\.\d+)?"


def value(name, out):
    """Return (number, unit) for one benchmark's output, or None."""
    lines = [l.strip() for l in out.splitlines() if l.strip()]
    prog = name.split()[0]
    if prog in ("lat_syscall", "lat_proc"):
        m = re.search(r"(%s)\s+microseconds" % NUM, out)
        return (float(m.group(1)), "us") if m else None
    if prog == "lat_ctx":
        rows = [l for l in lines if re.fullmatch(r"\d+\s+%s" % NUM, l)]
        return (float(rows[-1].split()[1]), "us") if rows else None
    if prog == "bw_mem":
        rows = [l for l in lines if re.fullmatch(r"%s\s+%s" % (NUM, NUM), l)]
        return (float(rows[-1].split()[1]), "MB/s") if rows else None
    if prog == "lat_mem_rd":
        rows = [l for l in lines if re.fullmatch(r"%s\s+%s" % (NUM, NUM), l)]
        return (float(rows[-1].split()[1]), "ns") if rows else None
    m = re.findall(NUM, out)  # unknown program: last number printed
    return (float(m[-1]), "") if m else None


def parse(text):
    res = {}
    parts = re.split(r"^== (.*) ==$", text, flags=re.M)
    for name, body in zip(parts[1::2], parts[2::2]):
        m = re.search(r"^rc=(\d+)\s*$", body, flags=re.M)
        if not m or m.group(1) != "0":
            continue
        v = value(name, body[: m.start()])
        if v is not None:
            res[name] = v
    return res


if __name__ == "__main__":
    print(json.dumps(parse(open(sys.argv[1], errors="replace").read())))
