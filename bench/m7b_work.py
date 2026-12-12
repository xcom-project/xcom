"""The M7b workload and its size, from the cargo --timings files in the repository.

usage: python3 -I m7b_work.py [--json]     the work of each project and the choice
       python3 -I m7b_work.py --projects   the projects, space-separated, for a script
       python3 -I m7b_work.py --self-test

The design (the prototype design, Decision) fixes M7b's
workload as Workspace X, nextest and game-sim, plus jobrunner when their
total work is under 3500 thread-seconds by their timings. The total is the sum
of the unit durations in each project's `cargo build --release --timings`
HTML, which is what bench/workloads.md calls "Total work s". This script reads
that number from the committed files, so the choice is a measurement that can
be rerun, not a claim.

Timings files:
  workspacex              bench/workstation-a-cargo-timing.html (workstation-a, 260 s run)
  nextest, game-sim, jobrunner
                    bench/data/workloads/NAME-timings.html.gz (workstation-a)

A unit's duration includes the time it waited for a CPU, so the sum is
thread-seconds of wall time, not CPU seconds: M7's first round counted 4141
thread-seconds where its builds used 3268.5 CPU seconds, a ratio of 0.789.
The design's line is on the timings number, so the choice uses that.
"""
import gzip
import json
import os
import re
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m0_ceiling  # noqa: E402

BASE = ("workspacex", "nextest", "game-sim")
EXTRA = "jobrunner"
LIMIT_THREAD_SECONDS = 3500.0
TIMINGS = {
    "workspacex": os.path.join(BENCH, "workstation-a-cargo-timing.html"),
    **{p: os.path.join(BENCH, "data", "workloads", f"{p}-timings.html.gz") for p in (*BASE[1:], EXTRA)},
}
# CPU seconds per thread-second of timings, from M7 round 1 (design, Simulator).
CPU_PER_THREAD_SECOND = 3268.5 / 4141.0


def read_units(path):
    opener = gzip.open if path.endswith(".gz") else open
    with opener(path, "rt", encoding="utf-8") as f:
        m = re.search(r"const UNIT_DATA = (\[.*?\n\]);", f.read(), re.S)
    if not m:
        sys.exit(f"m7b_work: no UNIT_DATA in {path}; it must be cargo --timings HTML")
    return {u["i"]: u for u in json.loads(m.group(1))}


def measure(project):
    """Units, total work and critical path (pipelined, as bench/m0_ceiling.py
    has it) of one project, in seconds of the timings run."""
    units = read_units(TIMINGS[project])
    cp, _chain, _memo = m0_ceiling.critical_path(units)
    return {"units": len(units),
            "work_thread_s": round(sum(u["duration"] for u in units.values()), 1),
            "critical_path_s": round(cp, 1)}


def choose(work_by_project):
    """The M7b projects from the per-project work: the base three, plus
    jobrunner when the base three total under the limit."""
    total = sum(work_by_project[p]["work_thread_s"] for p in BASE)
    include = total < LIMIT_THREAD_SECONDS
    return {"base_total_thread_s": round(total, 1), "limit_thread_s": LIMIT_THREAD_SECONDS,
            "include_jobrunner": include, "projects": [*BASE, *([EXTRA] if include else [])]}


def profiles(projects=None):
    """Per-project work for the model: CPU seconds (thread-seconds times the
    measured ratio) and the critical path."""
    out = {}
    for p in projects or choose({q: measure(q) for q in (*BASE, EXTRA)})["projects"]:
        m = measure(p)
        out[p] = {"cpu_s": m["work_thread_s"] * CPU_PER_THREAD_SECOND, "critical_path_s": m["critical_path_s"]}
    return out


def report():
    work = {p: measure(p) for p in (*BASE, EXTRA)}
    return {"work": work, "choice": choose(work), "cpu_per_thread_second": round(CPU_PER_THREAD_SECOND, 3)}


def self_test():
    w = lambda x: {"work_thread_s": x}
    cases = [
        ("under the limit adds jobrunner", choose({"workspacex": w(1000), "nextest": w(1000), "game-sim": w(1000)})["projects"],
         [*BASE, EXTRA]),
        ("the limit itself does not", choose({"workspacex": w(1500), "nextest": w(1000), "game-sim": w(1000)})["include_jobrunner"],
         False),
        ("just under it does", choose({"workspacex": w(1499.9), "nextest": w(1000), "game-sim": w(1000)})["include_jobrunner"],
         True),
        ("the CPU ratio is M7 round 1's", round(CPU_PER_THREAD_SECOND, 3), 0.789),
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
    if argv == ["--projects"]:
        print(" ".join(choose({p: measure(p) for p in BASE})["projects"]))
        return 0
    if argv in ([], ["--json"]):
        r = report()
        if argv:
            print(json.dumps(r))
            return 0
        for p, m in r["work"].items():
            print(f"{p}: {m['units']} units, work {m['work_thread_s']} thread-s, critical path {m['critical_path_s']} s")
        c = r["choice"]
        print(f"workspacex + nextest + game-sim: {c['base_total_thread_s']} thread-s against the limit "
              f"{c['limit_thread_s']}: jobrunner {'added' if c['include_jobrunner'] else 'not added'}")
        print(f"workload: {' '.join(c['projects'])}")
        return 0
    sys.stderr.write(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
