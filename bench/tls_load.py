"""Summarises a bench/tls_load.sh work directory, one table row per worker spec.

    python3 -I bench/tls_load.py WORK SPEC...

Runs are named rR-sI.jsonl, I being the 1-based index of SPEC. Exits 1 when a
spec placed nothing.
"""

import glob
import json
import os
import statistics
import sys


def quantile(values, q):
    if not values:
        return float("nan")
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(q * len(ordered)))]


def placed_lines(work, index):
    lines = []
    for path in sorted(glob.glob(os.path.join(work, f"r*-s{index}.jsonl"))):
        with open(path) as log:
            lines += [json.loads(l) for l in log if l.strip()]
    return [l for l in lines if l.get("placement") == "remote"], len(lines)


def row(spec, found):
    placed, total = found
    per_request = [l["home_wait_us"] / l["home_requests"] / 1000 for l in placed if l.get("home_requests")]
    per_process = [l.get("home_wait_us", 0) / 1000 for l in placed]
    start = [l["start_us"] / 1000 for l in placed if l.get("start_us") is not None]
    wall = [l["wall_ms"] for l in placed]
    requests = [l.get("home_requests", 0) for l in placed]
    return {
        "spec": spec,
        "placed": f"{len(placed)}/{total}",
        "wait/req med ms": statistics.median(per_request) if per_request else float("nan"),
        "wait/req p90 ms": quantile(per_request, 0.9),
        "wait/proc med ms": statistics.median(per_process) if per_process else float("nan"),
        "wait/proc p90 ms": quantile(per_process, 0.9),
        "start med ms": statistics.median(start) if start else float("nan"),
        "start p90 ms": quantile(start, 0.9),
        "wall med ms": statistics.median(wall) if wall else float("nan"),
        "req/proc": statistics.median(requests) if requests else 0,
    }


def main():
    work, specs = sys.argv[1], sys.argv[2:]
    rows, empty = [], False
    for index, spec in enumerate(specs, 1):
        found = placed_lines(work, index)
        empty |= not found[0]
        rows.append(row(spec, found))
    keys = list(rows[0])
    widths = [max(len(k), *(len(fmt(r[k])) for r in rows)) for k in keys]
    print("  ".join(k.ljust(w) for k, w in zip(keys, widths)))
    for r in rows:
        print("  ".join(fmt(r[k]).ljust(w) for k, w in zip(keys, widths)))
    with open(os.path.join(work, "summary.json"), "w") as out:
        json.dump(rows, out, indent=1)
    sys.exit(1 if empty else 0)


def fmt(value):
    return f"{value:.1f}" if isinstance(value, float) else str(value)


if __name__ == "__main__":
    main()
