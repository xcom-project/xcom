"""Ceiling, unit-time and critical-path numbers from a cargo --timings HTML.

usage: python3 -I m0_ceiling.py TIMING.html [--t-single S ...] [--slots N] [--json]

Model: with unlimited slots, a unit starts when every dependency is ready.
A full unlock (unblocked_units) is ready at start+duration; an rmeta unlock
(unblocked_rmeta_units) is ready at start+frontend end (the "frontend"
section), because rustc pipelines metadata. The critical path is the longest
chain under that rule, found by dynamic programming over the unlock edges.
"""
import json
import re
import statistics
import sys

SLOTS = 28


def load_units(path):
    text = open(path, encoding="utf-8").read()
    m = re.search(r"const UNIT_DATA = (\[.*?\n\]);", text, re.S)
    if not m:
        sys.exit("no UNIT_DATA in " + path)
    return {u["i"]: u for u in json.loads(m.group(1))}


def rmeta_ready(u):
    for name, sec in u.get("sections") or []:
        if name == "frontend":
            return sec["end"]
    return u["duration"]


def rmeta_lag_pipelined(u):
    return rmeta_ready(u)


def rmeta_lag_unpipelined(u):
    return u["duration"]


def critical_path(units, rmeta_lag=rmeta_lag_pipelined):
    preds = {i: [] for i in units}
    for u in units.values():
        for v in u["unblocked_units"]:
            preds[v].append((u["i"], "full"))
        for v in u["unblocked_rmeta_units"]:
            preds[v].append((u["i"], "rmeta"))
    memo = {}

    def finish(i):
        if i in memo:
            return memo[i]
        u = units[i]
        best, via = 0.0, None
        for p, kind in preds[i]:
            pu = units[p]
            lag = pu["duration"] if kind == "full" else rmeta_lag(pu)
            ready = start_of(p) + lag
            if ready > best:
                best, via = ready, p
        memo[i] = (best + u["duration"], via, best)
        return memo[i]

    def start_of(i):
        finish(i)
        return memo[i][2]

    sys.setrecursionlimit(10000)
    last = max(units, key=lambda i: finish(i)[0])
    chain, cur = [], last
    while cur is not None:
        chain.append(cur)
        cur = memo[cur][1]
    return finish(last)[0], chain[::-1], memo


def path_rows(units, chain, memo):
    return [
        {
            "unit": f'{units[i]["name"]} {units[i]["version"]}{units[i]["target"]}',
            "start_model_s": round(memo[i][2], 1),
            "duration_s": units[i]["duration"],
            "start_recorded_s": units[i]["start"],
        }
        for i in chain
    ]


def report(units, t_singles, slots):
    cp, chain, memo = critical_path(units)
    cp_np, chain_np, memo_np = critical_path(units, rmeta_lag_unpipelined)
    durs = [u["duration"] for u in units.values()]
    work = sum(durs)
    bound = max(cp, work / slots)
    n = len(durs)
    big = sum(d for d in durs if d > 5)
    out = {
        "units": n,
        "critical_path_s": round(cp, 1),
        "chain_sum_durations_s": round(sum(units[i]["duration"] for i in chain), 1),
        "total_work_s": round(work, 1),
        "slots": slots,
        "work_over_slots_s": round(work / slots, 1),
        "bound_s": round(bound, 1),
        "ceiling": {str(t): round(t / bound, 3) for t in t_singles},
        "U_median_s": round(statistics.median(durs), 3),
        "share_under_1s": round(sum(d < 1 for d in durs) / n, 3),
        "share_1_to_5s": round(sum(1 <= d <= 5 for d in durs) / n, 3),
        "share_over_5s": round(sum(d > 5 for d in durs) / n, 3),
        "work_share_in_units_over_5s": round(big / work, 3),
        "path_units": path_rows(units, chain, memo),
        "critical_path_unpipelined_s": round(cp_np, 1),
        "path_units_unpipelined": path_rows(units, chain_np, memo_np),
    }
    return out


def main(argv):
    args, t_singles, slots, i = [], [], SLOTS, 0
    while i < len(argv):
        if argv[i] == "--t-single":
            t_singles.append(float(argv[i + 1])); i += 2
        elif argv[i] == "--slots":
            slots = int(argv[i + 1]); i += 2
        else:
            args.append(argv[i]); i += 1
    if not args:
        sys.exit(__doc__)
    r = report(load_units(args[0]), t_singles or [333.0], slots)
    print(json.dumps(r, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
