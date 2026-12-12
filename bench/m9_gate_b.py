#!/usr/bin/env python3
"""M9 gate B: workload shape and the pooling ceiling of one test suite.

    m9_gate_b.py --a-median-ms MS --wall-s SECONDS [--home-threads 12]
        [--worker-threads 32] [--home-slowdown 1.2] LIBTEST_JSON

LIBTEST_JSON is the stdout of
    NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo nextest run --archive-file A \
        --message-format libtest-json
one JSON event per line. A test's duration is its `exec_time` on the "ok" or
"failed" event. Prints one JSON object.

Gate B passes when at least 60% of the suite's test time is in tests longer
than 10 times gate A's median and the one-box wall time is 3 minutes or more.

The ceiling replays the durations, measured on the worker, by list
scheduling in file order (nextest starts tests in that order, each on the
first free slot) with no placement cost. Home's threads run a test
`home_slowdown` times slower (1.20 on M7's thread-speed runs, workstation-c against
workstation-a). ceiling = pooled makespan / the better one-box makespan, both
replayed. M7's Go line is 0.87: above it the arms cannot reach Go.
"""
import argparse
import heapq
import json
import sys

LONG_FACTOR = 10
SHARE_MIN = 0.60
WALL_MIN_S = 180.0
GO_LINE = 0.87


def read_durations(lines):
    """Seconds per finished test, in the order the events arrive."""
    out = []
    for line in lines:
        line = line.strip()
        if not line.startswith("{"):
            continue
        event = json.loads(line)
        if event.get("type") == "test" and event.get("event") in ("ok", "failed") \
                and "exec_time" in event:
            out.append(float(event["exec_time"]))
    return out


def makespan(durations, slot_speeds):
    """List scheduling: each test, in order, goes to the slot that frees first.

    slot_speeds[i] multiplies the test's duration on slot i (1.0 on the worker).
    A test takes the slot with the earliest finish, so a slow slot that is free
    a little earlier does not win against a fast one.
    """
    free = [0.0] * len(slot_speeds)
    for d in durations:
        i = min(range(len(free)), key=lambda k: free[k] + d * slot_speeds[k])
        free[i] += d * slot_speeds[i]
    return max(free) if free else 0.0


def ceiling(durations, home_threads, worker_threads, home_slowdown):
    home = [home_slowdown] * home_threads
    worker = [1.0] * worker_threads
    one_home = makespan(durations, home)
    one_worker = makespan(durations, worker)
    pool = makespan(durations, home + worker)
    best = min(one_home, one_worker)
    return {"one_home_s": one_home, "one_worker_s": one_worker, "pool_s": pool,
            "best_one_box_s": best, "ratio": pool / best if best else None}


def shape(durations, a_median_ms):
    total = sum(durations)
    cutoff = LONG_FACTOR * a_median_ms / 1000
    long_time = sum(d for d in durations if d > cutoff)
    return {"tests": len(durations), "test_time_s": total, "cutoff_s": cutoff,
            "tests_over_cutoff": sum(1 for d in durations if d > cutoff),
            "long_share": long_time / total if total else 0.0,
            "longest_s": max(durations, default=0.0)}


def verdict(shape_row, wall_s, ceil_row):
    share_ok = shape_row["long_share"] >= SHARE_MIN
    wall_ok = wall_s >= WALL_MIN_S
    ceil_ok = ceil_row["ratio"] is not None and ceil_row["ratio"] <= GO_LINE
    return {"share_ok": share_ok, "wall_ok": wall_ok, "passes_b": share_ok and wall_ok,
            "ceiling_ok": ceil_ok}


def main(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--a-median-ms", type=float, required=True)
    p.add_argument("--wall-s", type=float, required=True, help="one-box wall time of the run")
    p.add_argument("--home-threads", type=int, default=12)
    p.add_argument("--worker-threads", type=int, default=32)
    p.add_argument("--home-slowdown", type=float, default=1.2)
    p.add_argument("file")
    a = p.parse_args(argv)
    with open(a.file) as f:
        durations = read_durations(f)
    row = shape(durations, a.a_median_ms)
    ceil_row = ceiling(durations, a.home_threads, a.worker_threads, a.home_slowdown)
    print(json.dumps({"file": a.file, **row, "wall_s": a.wall_s, "ceiling": ceil_row,
                      **verdict(row, a.wall_s, ceil_row)}, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
