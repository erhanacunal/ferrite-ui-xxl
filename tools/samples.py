#!/usr/bin/env python3
"""CPU0's samples (the firmware's `sampler`) by function.

    samples.py [--host BOARD] [--us N --seconds S] [--elf PATH] [--top N]

With --seconds, sampling runs that long first (every --us µs), then stops;
without, the samples taken so far are read. Each sample is the interrupted
PC and, in SVC mode, LR: a function's own share ("self"), and for the top
ones the callers LR names (the caller of a leaf; for others the place it
last called from, roughly).
"""

import argparse
import bisect
import collections
import os
import struct
import subprocess
import sys
import time
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ELF = os.path.join(ROOT, "bsp", "exynos4412", "target", "armv7a-ferrite-eabihf", "release", "ferrite")


def post(host, path):
    req = urllib.request.Request(f"http://{host}{path}", data=b"", method="POST")
    with urllib.request.urlopen(req, timeout=10) as r:
        r.read()


def symbols(elf):
    out = subprocess.run(
        ["rust-nm", "--demangle", "-n", "-S", "--defined-only", elf],
        capture_output=True, text=True, check=True,
    ).stdout
    starts, names, ends = [], [], []
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 4 or parts[2].lower() not in ("t", "w"):
            continue
        addr, size = int(parts[0], 16), int(parts[1], 16)
        name = parts[3]
        # without the hash suffix
        if "::h" in name and len(name.rsplit("::h", 1)[1]) == 16:
            name = name.rsplit("::h", 1)[0]
        starts.append(addr)
        ends.append(addr + size)
        names.append(name)
    return starts, ends, names


def name_of(table, pc):
    starts, ends, names = table
    i = bisect.bisect_right(starts, pc) - 1
    if i < 0 or pc >= ends[i]:
        return f"?{pc:#x}"
    return names[i]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default=os.environ.get("FERRITE_HOST", "192.168.88.120"))
    ap.add_argument("--us", type=int, default=50)
    ap.add_argument("--seconds", type=float, default=0)
    ap.add_argument("--elf", default=ELF)
    ap.add_argument("--top", type=int, default=40)
    ap.add_argument("--callers", type=int, default=8, help="callers shown for that many of the top")
    a = ap.parse_args()
    if a.seconds:
        post(a.host, f"/api/sample?us={a.us}")
        time.sleep(a.seconds)
        post(a.host, "/api/sample?us=0")
    with urllib.request.urlopen(f"http://{a.host}/api/samples", timeout=30) as r:
        data = r.read()
    n = len(data) // 8
    if n == 0:
        sys.exit("no samples")
    pairs = struct.unpack(f"<{2 * n}I", data[: 8 * n])
    table = symbols(a.elf)
    own = collections.Counter()
    callers = collections.defaultdict(collections.Counter)
    for i in range(n):
        pc, lr = pairs[2 * i], pairs[2 * i + 1]
        f = name_of(table, pc)
        own[f] += 1
        if lr:
            callers[f][name_of(table, lr & ~1)] += 1
    print(f"{n} samples")
    for k, (f, c) in enumerate(own.most_common(a.top)):
        print(f"{100 * c / n:6.2f}%  {c:6}  {f}")
        if k < a.callers:
            for g, d in callers[f].most_common(3):
                if g != f:
                    print(f"{'':16}<- {100 * d / c:5.1f}%  {g}")


if __name__ == "__main__":
    main()
