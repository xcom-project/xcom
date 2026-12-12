#!/usr/bin/env python3
"""M10 gate: per-process times on each box alone, and the pooling ceiling.

    m10_ceiling.py [--go-line 0.87] BOX=SLOTS=TIMES_FILE ... [--pool NAME=BOX+BOX ...]

TIMES_FILE holds "INDEX SECONDS" per unit, measured on that box alone with
SLOTS units running together (m10_payload.sh ... times). The replay is list
scheduling in unit order with no placement cost: unit i takes the slot where it
would finish first, and runs for the time unit i took on that slot's box.
ceiling = pooled makespan / the best one-box makespan, both replayed. It is the
best ratio any pooling of these boxes could reach, so a ceiling above the Go line
ends the workload. `free_first` is the same replay when a unit goes to the slot
that frees first, which is what xargs does; it shows what a placer with no
foresight loses. Prints one JSON object.
"""
import argparse
import json
import statistics
import sys

GO_LINE = 0.87


def read_times(path):
    out = {}
    for line in open(path):
        parts = line.split()
        if len(parts) == 2:
            out[int(parts[0])] = float(parts[1])
    return [out[i] for i in sorted(out)]


def makespan(slots, n, pick):
    """slots: list of per-slot duration lists (index = unit). pick: 'finish' or 'free'."""
    free = [0.0] * len(slots)
    for i in range(n):
        # Units are identical, so a run of more units than were timed repeats the timed ones.
        if pick == "finish":
            s = min(range(len(free)), key=lambda k: free[k] + slots[k][i % len(slots[k])])
        else:
            s = min(range(len(free)), key=lambda k: free[k])
        free[s] += slots[s][i % len(slots[s])]
    return max(free) if free else 0.0


def slots_of(boxes, names):
    return [d for name in names for d in [boxes[name]["times"]] * boxes[name]["slots"]]


def spread(xs):
    xs = sorted(xs)
    return {"min": xs[0], "median": statistics.median(xs), "p90": xs[min(len(xs) - 1, int(0.9 * len(xs)))],
            "max": xs[-1], "mean": statistics.fmean(xs)}


def analyse(boxes, pools, go_line=GO_LINE, units=None):
    n = units or min(len(b["times"]) for b in boxes.values())
    one = {name: {pick: makespan(slots_of(boxes, [name]), n, pick) for pick in ("finish", "free")}
           for name in boxes}
    best_name = min(one, key=lambda k: one[k]["finish"])
    result = {"units": n, "per_box": {}, "best_one_box": best_name, "pools": {}}
    for name, b in boxes.items():
        result["per_box"][name] = {"slots": b["slots"], "unit_s": spread(b["times"]),
                                   "replay_one_box_s": one[name]["finish"]}
    for pool, names in pools.items():
        row = {"boxes": names}
        for pick in ("finish", "free"):
            pooled = makespan(slots_of(boxes, names), n, pick)
            best = min(one[k][pick] for k in names)
            row[pick] = {"pool_s": pooled, "best_one_box_s": best, "ceiling": pooled / best}
        row["ceiling"] = row["finish"]["ceiling"]
        row["above_go_line"] = row["ceiling"] > go_line
        result["pools"][pool] = row
    return result


def round_replay(boxes, names, n, one_box_s):
    """The pool replayed with each box's unit times scaled so that its one-box replay takes
    one_box_s[box], a round's measured one-box arm; over the best of those arms. Unit times
    vary with how many units share a box, so a pool that leaves slots idle can beat it."""
    scaled = {}
    for name in names:
        factor = one_box_s[name] / makespan(slots_of(boxes, [name]), n, "finish")
        scaled[name] = {"slots": boxes[name]["slots"], "times": [t * factor for t in boxes[name]["times"]]}
    return makespan(slots_of(scaled, names), n, "finish") / min(one_box_s[k] for k in names)


def main(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--go-line", type=float, default=GO_LINE)
    p.add_argument("--pool", action="append", default=[], help="NAME=BOX+BOX")
    p.add_argument("box", nargs="+", help="BOX=SLOTS=TIMES_FILE")
    a = p.parse_args(argv)
    boxes = {}
    for spec in a.box:
        name, slots, path = spec.split("=", 2)
        boxes[name] = {"slots": int(slots), "times": read_times(path)}
    pools = {}
    for spec in a.pool:
        name, members = spec.split("=", 1)
        pools[name] = members.split("+")
    json.dump(analyse(boxes, pools, a.go_line), sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main(sys.argv[1:])
