"""The split arm's per-round choice, for bench/m7b_decide.sh --dry-run.

usage: python3 -I m7b_decide_dry.py FIXTURE_DIR ROUND ORDER

Prints the division bench/m7_arms.sh would take for ROUND, from the fixture's
capacities with the worker's scaled by 1 + (ROUND - 1) % 3 (so the choice can
be seen to move), and the bound of all six divisions. Touches no box.
"""
import json
import os
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m7b_model  # noqa: E402
import m7b_work  # noqa: E402


def probes(fixture_dir, n):
    home, worker = (json.load(open(os.path.join(fixture_dir, f"capacity.{box}.json"))) for box in ("home", "worker"))
    worker["capacity"] = min(worker["capacity"] * (1 + (n - 1) % 3), worker["slots"])
    return home, worker


def show(boxes, order):
    home, worker = boxes
    r = m7b_model.predict(home, worker, m7b_work.profiles())
    position = order.split(",").index("split") + 1
    print(f"split is arm {position}; probe then: home O {home['capacity']}, worker O {worker['capacity']:.1f}")
    print(f"chosen: {','.join(r['split_on_worker'])} on the worker, bound {r['split_s']:.0f} s")
    for d in sorted(r["divisions"], key=lambda d: d["makespan_s"]):
        mark = "*" if d["on_worker"] == r["split_on_worker"] else " "
        print(f"{mark} worker {','.join(d['on_worker']):<28} home {d['home_s']:6.0f} s  worker {d['worker_s']:6.0f} s  "
              f"max {d['makespan_s']:6.0f} s")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.stderr.write(__doc__)
        sys.exit(2)
    show(probes(sys.argv[1], int(sys.argv[2])), sys.argv[3])
