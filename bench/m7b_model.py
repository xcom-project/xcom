"""M7b's stand-in for bench/m7_sim.py: the split arm's division and a coarse bound.

usage: python3 -I m7b_model.py --round HOME.json WORKER.json [--json] [--profile IGNORED]
       python3 -I m7b_model.py --check-round ATTEMPT_DIR [--json]
       python3 -I m7b_model.py --self-test

bench/m7_decide.sh calls its model (M7_MODEL) with m7_sim.py's arguments.
m7_sim.py is a processor-sharing replay of one profiling build of the M7
projects; M7b's projects have no such profile, and the simulator's gate was
passed for M7's workload only. This program answers the same calls from two
numbers per project, both read from the committed cargo --timings files
(bench/m7b_work.py): CPU seconds of work W and critical path CP.

A set S of builds on a box with capacity O (thread-equivalents of nice-10
work, from bench/m7_capacity.py, at most the box's slots), at thread speed s
against home's, takes at least `max(max CP, sum W / O) / s`. That is a lower
bound: it has no pipeline stalls and no tax. It is used for two things only.

- The split arm. It tries every division of whole builds with at least one
  build on each box, and takes the one with the smallest bound. bench/m7_arms.sh
  calls this just before the split arm, on the capacities probed then, so each
  round divides by what the boxes offer at that moment; `divisions` in the
  answer holds the bound of all of them. This is the
  best a job placer could do from the same numbers, which is the strongest
  division to hold the pool against.
- A display of the round's prediction, in m7_sim.py's keys.

It makes no workstation-b-alone prediction: `worker_alone_s` is workstation-a, so T_one in
bench/m7_decide_report.py and in bench/m7b_report.py is the measured one-box
run on workstation-a. M7 took the smaller of that and the simulated workstation-b alone;
ratio_one here is measured against the one-box run alone. `--check-round`
writes `{}`: M7b's verdict rows do not use
the one-box replay, so no round is marked valid or not.
"""
import itertools
import json
import os
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m7b_work  # noqa: E402

# Workstation-b's thread speed against workstation-a's: bench/m7_arms.sh passes the same.
WORKER_SPEED = 0.78
GATE = 0.87


def bound_s(builds, box, profiles):
    """Lower bound on the time of `builds` on `box` ({capacity, slots, speed})."""
    if not builds:
        return 0.0
    threads = min(box["capacity"], box["slots"])
    cp = max(profiles[b]["critical_path_s"] for b in builds)
    work = sum(profiles[b]["cpu_s"] for b in builds)
    return max(cp, work / threads) / box["speed"]


def splits(builds):
    """Every division with at least one build on each box, as the builds on
    the worker, fewer first."""
    for size in range(1, len(builds)):
        yield from itertools.combinations(builds, size)


def division_bounds(builds, boxes, profiles):
    """The bound of every division, as dicts of the worker's builds, each
    box's time and the makespan, in the order `splits` gives them."""
    rows = []
    for on_worker in splits(builds):
        at_home = [b for b in builds if b not in on_worker]
        home_s = bound_s(at_home, boxes["home"], profiles)
        worker_s = bound_s(list(on_worker), boxes["worker"], profiles)
        rows.append({"on_worker": list(on_worker), "home_s": home_s, "worker_s": worker_s,
                     "makespan_s": max(home_s, worker_s)})
    return rows


def best_split(builds, boxes, profiles):
    """The worker's builds and the makespan bound of the division that
    finishes first."""
    best = min(division_bounds(builds, boxes, profiles),
               key=lambda d: (d["makespan_s"], len(d["on_worker"]), d["on_worker"]))
    return best["on_worker"], best["makespan_s"]


def pooled_s(builds, boxes, profiles):
    """The bound with one pool: both boxes' threads at home-thread speed."""
    threads = sum(min(b["capacity"], b["slots"]) * b["speed"] for b in boxes.values())
    cp = max(profiles[b]["critical_path_s"] for b in builds)
    return max(cp, sum(profiles[b]["cpu_s"] for b in builds) / threads)


def boxes_of(home, worker):
    return {"home": {"capacity": home["capacity"], "slots": home.get("slots", home["nproc"] - 1), "speed": 1.0},
            "worker": {"capacity": worker["capacity"], "slots": worker.get("slots", worker["nproc"]),
                       "speed": WORKER_SPEED}}


def predict(home, worker, profiles):
    builds = sorted(profiles)
    boxes = boxes_of(home, worker)
    one = bound_s(builds, boxes["home"], profiles)
    on_worker, split = best_split(builds, boxes, profiles)
    pool = pooled_s(builds, boxes, profiles)
    return {"model": "m7b bound: max(critical path, work / capacity) per box; no tax, no stalls",
            "capacities": {"home": {"capacity": home["capacity"], "nproc": home["nproc"]},
                           "worker": {"capacity": worker["capacity"], "nproc": worker["nproc"]}},
            "one_box_s": one, "worker_alone_s": float("inf"), "t_one_s": one,
            "split_s": split, "split_on_worker": on_worker,
            "divisions": division_bounds(builds, boxes, profiles), "pool_s": pool, "pool_placed": "n/a",
            "ratio_one": pool / one, "gate_pass": pool / one <= GATE, "ratio_split": pool / split}


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    args = list(argv)
    as_json = "--json" in args
    args = [a for a in args if a != "--json"]
    if "--profile" in args:  # m7_decide.sh passes the simulator's profile; this model has none
        i = args.index("--profile")
        del args[i:i + 2]
    if len(args) == 2 and args[0] == "--check-round":
        print("{}")
        return 0
    if len(args) == 3 and args[0] == "--round":
        home, worker = (json.load(open(p)) for p in args[1:])
        result = predict(home, worker, m7b_work.profiles())
        print(json.dumps(result) if as_json else human(result))
        return 0
    sys.stderr.write(__doc__)
    return 2


def human(r):
    return (f"one box {r['one_box_s']:.0f} s, best split {r['split_s']:.0f} s "
            f"(worker: {', '.join(r['split_on_worker'])}), pool {r['pool_s']:.0f} s, "
            f"ratio_one {r['ratio_one']:.3f}, ratio_split {r['ratio_split']:.3f}")


PROFILES = {"a": {"cpu_s": 1000.0, "critical_path_s": 200.0},
            "b": {"cpu_s": 600.0, "critical_path_s": 150.0},
            "c": {"cpu_s": 500.0, "critical_path_s": 100.0}}
CAP = ({"capacity": 8.0, "nproc": 12}, {"capacity": 12.0, "nproc": 16})


def self_test():
    boxes = boxes_of(*CAP)
    on_worker, makespan = best_split(sorted(PROFILES), boxes, PROFILES)
    r = predict(*CAP, PROFILES)
    cases = [
        ("a box's bound is work over capacity when that is the larger",
         bound_s(["a"], {"capacity": 5.0, "slots": 11, "speed": 1.0}, PROFILES), 200.0),
        ("capacity is capped by the slots",
         bound_s(["a", "b", "c"], {"capacity": 40.0, "slots": 10, "speed": 1.0}, PROFILES), 210.0),
        ("the critical path binds with room to spare",
         bound_s(["a"], {"capacity": 11.0, "slots": 11, "speed": 1.0}, PROFILES), 200.0),
        ("a slower box divides by its speed",
         round(bound_s(["a"], {"capacity": 11.0, "slots": 11, "speed": 0.5}, PROFILES), 3), 400.0),
        ("no builds take no time", bound_s([], boxes["home"], PROFILES), 0.0),
        ("every division keeps a build on each box", all(0 < len(s) < 3 for s in splits(["a", "b", "c"])), True),
        ("three builds have six divisions", len(list(splits(["a", "b", "c"]))), 6),
        ("the best split is the smallest makespan", makespan, min(
            max(bound_s([b for b in "abc" if b not in s], boxes["home"], PROFILES), bound_s(list(s), boxes["worker"], PROFILES))
            for s in splits(["a", "b", "c"]))),
        ("the bound of every division is recorded", len(r["divisions"]), 6),
        ("the chosen division has the lowest recorded bound",
         min(d["makespan_s"] for d in r["divisions"]), r["split_s"]),
        ("a squeezed worker moves the choice off it",
         best_split(sorted(PROFILES), boxes_of(CAP[0], {"capacity": 1.0, "nproc": 16}), PROFILES)[0] != on_worker, True),
        ("the worker's list is sorted builds", on_worker, sorted(on_worker)),
        ("no workstation-b-alone prediction", r["worker_alone_s"], float("inf")),
        ("T_one is the one-box bound", r["t_one_s"], r["one_box_s"]),
        ("the pool is no slower than the better single box", r["pool_s"] <= min(r["one_box_s"], bound_s(sorted(PROFILES), boxes["worker"], PROFILES)), True),
        ("the pool is no slower than the best split", r["pool_s"] <= r["split_s"] + 1e-9, True),
        ("ratio_split is pool over split", round(r["ratio_split"], 6), round(r["pool_s"] / r["split_s"], 6)),
        ("the answer round-trips through json with workstation-a", json.loads(json.dumps(r))["worker_alone_s"], float("inf")),
    ]
    ok = True
    for name, got, want in cases:
        good = got == want
        ok = ok and good
        print(f'{"PASS" if good else "FAIL"} {name}: got {got!r}, want {want!r}')
    print("self-test", "PASS" if ok else "FAIL")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
