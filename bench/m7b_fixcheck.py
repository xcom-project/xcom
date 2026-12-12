"""The M7b fix check on one pool run's placement log.

usage: python3 -I m7b_fixcheck.py LOG [--tail 150]   one JSON line; exit 0 on pass
       python3 -I m7b_fixcheck.py --self-test

LOG is `xcom run --log` output of a pool build. Each line has `placement`,
`unit`, `wall_ms` and `ended_unix_ms`, so a process ran from
`ended_unix_ms - wall_ms` to `ended_unix_ms` on home's clock.

M7 rounds 1 to 3 ended with the nu and tracker binaries linking at home at the
same time, about 11 threads each, while workstation-b ran none of our processes for the
last 154 to 165 s. Rule 5 v2 places binaries and counts threads. The check
passes when both halves of that failure are absent:

- the pool's last `--tail` seconds (default 150) hold a process placed on the
  worker, that is, the worker's last process ended less than 150 s before the
  pool's last process did;
- no two binaries ran at home at once. A binary is a unit whose crate types
  include `bin` and whose crate name is not a build script's. Two overlap when
  they ran together for more than 1 s (the log's clock is milliseconds, and a
  process's start is worked out from its end).

The output carries the numbers: the pool's length, the worker's idle tail, and
every overlapping pair.
"""
import json
import sys

TAIL_S = 150.0
OVERLAP_S = 1.0


def interval(line):
    end = line["ended_unix_ms"] / 1000.0
    return end - line["wall_ms"] / 1000.0, end


def is_bin(line):
    unit = line.get("unit")
    if not unit:
        return False
    name, types, _flags = (unit.split(";", 2) + ["", ""])[:3]
    return "bin" in types.split(",") and not name.startswith("build_script_")


def overlaps(bins):
    """Pairs of binaries that ran together for more than OVERLAP_S."""
    found = []
    for i, a in enumerate(bins):
        for b in bins[i + 1:]:
            (a0, a1), (b0, b1) = interval(a), interval(b)
            together = min(a1, b1) - max(a0, b0)
            if together > OVERLAP_S:
                found.append({"a": a["unit"], "b": b["unit"], "together_s": round(together, 1)})
    return found


def check(lines, tail_s=TAIL_S):
    """The check's numbers and verdict for the parsed log lines."""
    if not lines:
        return {"pass": False, "why": "the log is empty"}
    ends = [interval(line)[1] for line in lines]
    starts = [interval(line)[0] for line in lines]
    pool_end, pool_start = max(ends), min(starts)
    remote = [line for line in lines if line["placement"] == "remote"]
    worker_last = max((interval(line)[1] for line in remote), default=None)
    idle_tail = pool_end - worker_last if worker_last is not None else pool_end - pool_start
    home_bins = [line for line in lines if line["placement"] == "home" and is_bin(line)]
    pairs = overlaps(home_bins)
    placed_bins = sum(1 for line in remote if is_bin(line))
    worker_runs_in_tail = idle_tail < tail_s
    return {"pass": worker_runs_in_tail and not pairs,
            "pool_s": round(pool_end - pool_start, 1), "tail_s": tail_s,
            "worker_idle_tail_s": round(idle_tail, 1), "worker_runs_in_tail": worker_runs_in_tail,
            "processes": len(lines), "placed": len(remote), "bins_placed": placed_bins,
            "bins_at_home": len(home_bins), "bins_overlapping_at_home": pairs}


def read_log(path):
    return [json.loads(text) for text in open(path) if text.strip()]


def row(placement, unit, start, end):
    return {"placement": placement, "unit": unit, "wall_ms": int((end - start) * 1000),
            "ended_unix_ms": int(end * 1000)}


def self_test():
    nu = "nu;bin;opt-level=3"
    doc = "tracker;bin;opt-level=3"
    script = "build_script_build;bin;opt-level=0"
    lib = "serde;lib;opt-level=3"
    cases = [
        ("the M7 failure: two bins at home, workstation-b idle for 160 s",
         check([row("remote", lib, 0, 100), row("home", nu, 160, 300), row("home", doc, 170, 300)])["pass"], False),
        ("two bins at home together fail alone",
         check([row("remote", lib, 0, 290), row("home", nu, 160, 300), row("home", doc, 170, 300)])["pass"], False),
        ("two bins one after the other pass",
         check([row("remote", lib, 0, 290), row("home", nu, 160, 230), row("home", doc, 231, 300)])["pass"], True),
        ("a bin placed on the worker passes",
         check([row("remote", nu, 160, 300), row("home", doc, 170, 300)])["pass"], True),
        ("an idle worker tail of 150 s fails", check([row("remote", lib, 0, 100), row("home", lib, 0, 250)])["pass"], False),
        ("an idle tail of 149 s passes", check([row("remote", lib, 0, 101), row("home", lib, 0, 250)])["pass"], True),
        ("build scripts are not binaries",
         check([row("remote", lib, 0, 300), row("home", script, 10, 200), row("home", script, 20, 210)])["pass"], True),
        ("libs overlapping at home are fine",
         check([row("remote", lib, 0, 300), row("home", lib, 10, 200), row("home", lib, 20, 210)])["pass"], True),
        ("half a second together is jitter",
         check([row("remote", lib, 0, 300), row("home", nu, 100, 200.5), row("home", doc, 200, 300)])["pass"], True),
        ("no worker process at all fails", check([row("home", lib, 0, 200)])["pass"], False),
        ("an empty log fails", check([])["pass"], False),
        ("the idle tail is measured from the pool's last process",
         check([row("remote", lib, 0, 200), row("home", lib, 0, 300)])["worker_idle_tail_s"], 100.0),
        ("the overlap is reported",
         check([row("remote", lib, 0, 300), row("home", nu, 100, 200), row("home", doc, 150, 250)])
         ["bins_overlapping_at_home"], [{"a": nu, "b": doc, "together_s": 50.0}]),
        ("a unit with no key is not a binary", is_bin({"unit": None}), False),
        ("a bin among several crate types is a binary", is_bin({"unit": "x;bin,rlib;"}), True),
    ]
    ok = True
    for name, got, want in cases:
        good = got == want
        ok = ok and good
        print(f'{"PASS" if good else "FAIL"} {name}: got {got!r}, want {want!r}')
    print("self-test", "PASS" if ok else "FAIL")
    return 0 if ok else 1


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    tail = TAIL_S
    if len(argv) == 3 and argv[1] == "--tail":
        tail, argv = float(argv[2]), argv[:1]
    if len(argv) != 1:
        sys.stderr.write(__doc__)
        return 2
    result = check(read_log(argv[0]), tail)
    print(json.dumps(result))
    return 0 if result["pass"] else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
