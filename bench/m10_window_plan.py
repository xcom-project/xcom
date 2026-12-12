#!/usr/bin/env python3
"""What the M10 window runs next, and how long it takes. No clock, no ssh: every time is an argument.

    m10_window_plan.py estimate DATA_DIR [--without BOX,BOX] [--budget-s S]
    m10_window_plan.py groups [--without BOX,BOX]            # JSON: group -> series
    m10_window_plan.py plan-json --date D --boxes B --dropped B --opened HH:MM --closed HH:MM [--without BOX,BOX]
    m10_window_plan.py next WINDOW_DIR --now E --stop-at E   # RUN GROUP WORKLOAD K SERIES,.. SOLO,.. SLOW,.. | STOP why
    m10_window_plan.py seconds DATA_DIR SERIES,.. WORKLOAD BOX,..   # estimated seconds of a round whose solo arms are BOX,..
    m10_window_plan.py sources DIR [--without BOX,..] < cluster-source.json   # worker files; open_master lines
    m10_window_plan.py admission < xcom-workers.json          # NAME STATE REASON per worker
    m10_window_plan.py probe-check REF RESULTS XCOM WORKER    # exit 0 when the probe run placed work on WORKER
    m10_window_plan.py fake-verdict DIR K SERIES,.. SOLO,.. SLOW,.. --valid 0|1 --finished E --seconds S [--premise-fails]   # dry-run only

Boxes, series and groups come from bench/m10_boxes.py. A group is the set of pool series that share
one N, so they share one round's one-box arms (the arms run once per round, side by side on
different boxes); its name is g and the N. The state is the rK.verdict files that
`m10_report.py judge --write` leaves.
Policy: sweep before gamesim (a curve of one workload that is complete beats two thin ones), and within
a workload the group with the fewest valid rounds that fits before --stop-at, so a short window ends
with the counts level; a workload stops after 3 invalid rounds in a row, and so does a group.
"""
import functools
import json
import os
import statistics
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import m10_boxes
import m10_ceiling
import m10_report as rep

TARGET_VALID = 9
INVALID_STREAK_STOP = 3
SAFETY = 1.15
# Window 2026-11-17, 36 rounds with one pool arm: the round took 30.0 to 32.7 s more than its slowest
# one-box arm plus its pool arm (quiet wait of two 10 s windows, ssh, sampler, logs), with 1 or 2
# workers. Two rounds took 85 and 105 s more (a box that was not quiet at once); the safety factor covers
# the scheduler, not them. The cost of each further pool arm in a round is not measured: 8 s is a guess
# (two naps, two ssh per worker, the log fetch) until a round with several pools runs.
ROUND_OVERHEAD_S = 28
PER_WORKER_S = 3
PER_EXTRA_POOL_ARM_S = 8
SESSION_S = 3              # xcom run's session cost around the pool arm (M9: 0.4 s) plus margin
POOL_TAX = 1.05            # M5's tax for processes over 5 s, rounded up
WORKLOADS = ("sweep", "gamesim")   # in priority order
GUARD_EVERY = 3                 # round 1 and every third round after it run every solo arm


def groups(without):
    return m10_boxes.groups(without)


@functools.lru_cache(maxsize=None)
def gate_boxes(data, workload):
    return rep.gate_boxes(data, workload, rep.idle_rates(data))


def boxes_with_assumed(data, workload):
    """Gate boxes. A box with no gate yet assumes workstation-a's per-unit times on its own slots."""
    boxes = dict(gate_boxes(data, workload))
    assumed = []
    if "workstation-a" in boxes:
        for b in rep.SLOTS:
            if b not in boxes:
                boxes[b] = {"slots": rep.SLOTS[b], "times": boxes["workstation-a"]["times"]}
                assumed.append(b)
    return boxes, assumed


def slots_of(boxes, members):
    return m10_ceiling.slots_of(boxes, members)


def group_members(series_list):
    return sorted({m for s in series_list for m in rep.SERIES[s]["members"]}, key=lambda m: list(rep.SLOTS).index(m))


def gate_solo_s(data, workload, series_list):
    """Each member's one-box makespan replayed from the gate times, at the group's N."""
    return _gate_solo_s(data, workload, tuple(series_list))


@functools.lru_cache(maxsize=None)
def _gate_solo_s(data, workload, series_list):
    boxes, _ = boxes_with_assumed(data, workload)
    n = rep.SERIES[series_list[0]]["n"]
    return {m: m10_ceiling.makespan(slots_of(boxes, [m]), n, "finish") for m in group_members(series_list)}


def slow_boxes(data, workload, series_list):
    """Members whose gate replay is more than SLOW_FACTOR times the best member's: they cannot set the ratio."""
    solo = gate_solo_s(data, workload, series_list)
    best = min(solo.values())
    return [m for m in group_members(series_list) if solo[m] > rep.SLOW_FACTOR * best]


def is_full_round(k):
    return k % GUARD_EVERY == 1


def solo_boxes(data, workload, series_list, k, premise_failed):
    """Boxes whose one-box arm runs in round k. Every member's runs in round 1 and every GUARD_EVERY-th round
    after it, which measures whether the skipped boxes are still slow; once that fails, every round runs all."""
    members = group_members(series_list)
    if is_full_round(k) or premise_failed:
        return members
    slow = slow_boxes(data, workload, series_list)
    return [m for m in members if m not in slow]


def round_estimate(data, workload, series_list, solo=None):
    members = group_members(series_list)
    return _round_estimate(data, workload, tuple(series_list), tuple(members if solo is None else solo))


@functools.lru_cache(maxsize=None)
def _round_estimate(data, workload, series_list, solo):
    boxes, assumed = boxes_with_assumed(data, workload)
    members = group_members(series_list)
    singles = {}
    for s in series_list:
        n = rep.SERIES[s]["n"]
        for m in rep.SERIES[s]["members"]:
            if m in solo:
                singles[m] = m10_ceiling.makespan(slots_of(boxes, [m]), n, "finish")
    pools = {s: m10_ceiling.makespan(slots_of(boxes, rep.SERIES[s]["members"]), rep.SERIES[s]["n"], "free") * POOL_TAX + SESSION_S
             for s in series_list}
    workers = len(members) - 1
    total = (ROUND_OVERHEAD_S + PER_WORKER_S * workers + PER_EXTRA_POOL_ARM_S * (len(series_list) - 1)
             + max(singles.values()) + sum(pools.values()))
    return {"singles_s": singles, "pools_s": pools, "round_s": total, "assumed": [m for m in assumed if m in members]}


def fresh_state(without):
    return {(group, workload): {"series": series_list, "verdicts": [], "attempts": 0,
                                "valid": {s: 0 for s in series_list}}
            for workload in WORKLOADS for group, series_list in groups(without).items()}


def simulate(data, without, budget_s):
    """The scheduler's own policy run on the estimates: valid rounds each group reaches in budget_s."""
    state, now = fresh_state(without), 0.0
    while True:
        plan = choose(data, state, now, budget_s)
        if not plan.startswith("RUN"):
            return state, now
        _, group, workload, _, series, solo, _ = plan.split()
        st = state[(group, workload)]
        seconds = round_estimate(data, workload, series.split(","), solo.split(","))["round_s"]
        now += seconds
        st["attempts"] += 1
        st["verdicts"].append({"seconds": seconds, "valid_any": True, "finished": now,
                               "full": len(solo.split(",")) == len(group_members(series.split(","))),
                               "series": {s: {"valid": True} for s in series.split(",")}})
        for s in series.split(","):
            st["valid"][s] += 1


def estimate_text(data, without, budget_s):
    lines = ["Round time = %d s overhead + %d s per worker + %d s per pool arm after the first + slowest solo arm "
             "(the solo arms run side by side) + each pool arm." % (ROUND_OVERHEAD_S, PER_WORKER_S, PER_EXTRA_POOL_ARM_S),
             "The overhead is the 2026-11-17 rounds' measured 30 to 33 s. Solo and pool times are the gate's replayed "
             "makespans (derived), pool x %.2f + %d s." % (POOL_TAX, SESSION_S),
             "A box whose gate replay is over %g times the best member's has its solo arm skipped, except in round 1 and "
             "every %drd round after it (plan, amendment 7). 'full' is a round with every solo arm, 'skip' one without." %
             (rep.SLOW_FACTOR, GUARD_EVERY),
             "", "%-6s %-6s %-18s %5s %7s %7s  %s" % ("group", "load", "series", "N", "full", "skip", "skipped solo arms")]
    for workload in WORKLOADS:
        for group, series_list in groups(without).items():
            full = round_estimate(data, workload, series_list)
            slow = slow_boxes(data, workload, series_list)
            skip = round_estimate(data, workload, series_list, solo_boxes(data, workload, series_list, 2, False))
            lines.append("%-6s %-6s %-18s %5d %6.0fs %6.0fs  %s%s" % (
                group, workload, "+".join(series_list), rep.SERIES[series_list[0]]["n"], full["round_s"], skip["round_s"],
                ",".join(slow) or "-", "  (gate assumed for %s)" % ",".join(full["assumed"]) if full["assumed"] else ""))
    if budget_s:
        state, used = simulate(data, without, budget_s)
        lines += ["", "Budget for rounds: %.0f min. The scheduler's policy run on these estimates (a round starts only if it fits "
                  "at x%.2f) reaches, in %.0f min:" % (budget_s / 60, SAFETY, used / 60),
                  "%-6s %-6s %-18s %s" % ("group", "load", "series", "valid rounds (target %d)" % TARGET_VALID)]
        for (group, workload), st in state.items():
            lines.append("%-6s %-6s %-18s %d" % (group, workload, "+".join(st["series"]), min(st["valid"].values())))
    return "\n".join(lines)


def read_state(win, plan):
    state = {}
    for workload in WORKLOADS:
        for group, series_list in plan["groups"].items():
            d = f"{win}/{group}/{workload}"
            verdicts = rep.load_verdicts(d)
            attempts = len([f for f in os.listdir(d) if f.endswith(".done")]) if os.path.isdir(d) else 0
            valid = {s: sum(1 for v in verdicts if v["series"].get(s, {}).get("valid")) for s in series_list}
            state[(group, workload)] = {"series": series_list, "verdicts": verdicts, "attempts": attempts, "valid": valid}
    return state


@functools.lru_cache(maxsize=None)
def gate_pools(data, workload):
    return rep.gate_ceilings(data, workload, rep.idle_rates(data))["pools"]


def ceiling_allows(data, series, workload):
    """Gate 2: a pool whose no-cost ceiling is above the Go line is not run. No gate data reads as allowed."""
    pool = gate_pools(data, workload).get(series)
    return pool is None or pool["ceiling"] <= rep.GO_LINE


def trailing_invalid(state, workload, group=None):
    """Rounds in a row, latest first, in which no series was valid: of the workload, or of one group."""
    rounds = sorted((v for (g, w), st in state.items() if w == workload and group in (None, g) for v in st["verdicts"]),
                    key=lambda v: v.get("finished", 0))
    streak = 0
    for v in reversed(rounds):
        if v["valid_any"]:
            break
        streak += 1
    return streak


def expected_seconds(data, state_row, workload, solo):
    """Seconds of the next round: the median of the rounds of the same kind (full or skipping), else the estimate."""
    full = len(solo) == len(group_members(state_row["series"]))
    seen = [v["seconds"] for v in state_row["verdicts"] if v.get("seconds") and v.get("full", True) == full]
    if seen:
        return statistics.median(seen)
    return round_estimate(data, workload, state_row["series"], solo)["round_s"]


def premise_failed(state_row):
    return any(v.get("premise_failed") for v in state_row["verdicts"])


def runnable_series(data, series_list, workload):
    """Series whose ceiling allows them; a control stays only while its partner does."""
    allowed = [x for x in series_list if ceiling_allows(data, x, workload)]
    return [x for x in allowed if rep.SERIES[x].get("control_for", x) in allowed]


def choose(data, state, now, stop_at):
    reasons, candidates = [], []
    for order, ((group, workload), st) in enumerate(state.items()):
        if trailing_invalid(state, workload) >= INVALID_STREAK_STOP:
            reasons.append(f"{workload}: {INVALID_STREAK_STOP} invalid rounds in a row")
            continue
        # A group's boxes can be the cause (one noisy box invalidates every pool it is in, and a valid round of
        # another group would hide it from the workload's streak), so a group stops on its own streak too.
        if trailing_invalid(state, workload, group) >= INVALID_STREAK_STOP:
            reasons.append(f"{group} {workload}: {INVALID_STREAK_STOP} invalid rounds in a row")
            continue
        if min(st["valid"].values()) >= TARGET_VALID:
            reasons.append(f"{group} {workload}: {TARGET_VALID} valid rounds")
            continue
        series_here = runnable_series(data, st["series"], workload)
        if not series_here:
            reasons.append(f"{group} {workload}: every ceiling is above {rep.GO_LINE}")
            continue
        st = {**st, "series": series_here}
        k = st["attempts"] + 1
        solo = solo_boxes(data, workload, series_here, k, premise_failed(st))
        need = expected_seconds(data, st, workload, solo) * SAFETY
        if now + need > stop_at:
            reasons.append(f"{group} {workload}: a round needs {need:.0f} s, {max(0, stop_at - now):.0f} s are left")
            continue
        # Workloads in priority order (sweep before gamesim), then the fewest valid rounds, then the table's order.
        candidates.append((WORKLOADS.index(workload), min(st["valid"].values()), st["attempts"], order, group, workload, st, solo))
    if not candidates:
        return "STOP " + "; ".join(reasons)
    _, _, _, _, group, workload, st, solo = min(candidates, key=lambda c: c[:4])
    slow = slow_boxes(data, workload, st["series"])
    return f"RUN {group} {workload} {st['attempts'] + 1} {','.join(st['series'])} {','.join(solo)} {','.join(slow) or '-'}"


def next_round(data, win, now, stop_at):
    plan = json.load(open(f"{win}/plan.json"))
    return choose(data, read_state(win, plan), now, stop_at)


def plan_json(args):
    """plan.json: the groups of the boxes still in, and the sentence the report opens with."""
    without = set(filter(None, (option(args, "--without", "") or "").split(",")))
    plan_groups = groups(without)
    series_text = "; ".join(
        f"{s} ({'+'.join(rep.SERIES[s]['members'])}, N={rep.SERIES[s]['n']}{', a control for ' + rep.SERIES[s]['control_for'] if 'control_for' in rep.SERIES[s] else ''})"
        for sl in plan_groups.values() for s in sl)
    intro = (f"Run unattended from mac-laptop, {option(args, '--opened')} to {option(args, '--closed')} local time, boxes in the window: "
             f"{option(args, '--boxes')}; left out: {option(args, '--dropped').strip()}. "
             "One jobsched hold per box for the whole window and `jobrunner stop` on each box; the one-box arms of a round run "
             "side by side on their own boxes, and the pool arms one after another. "
             f"Series, each at N = {m10_boxes.N_PER_THREAD} times its threads: {series_text}. "
             "Sweep runs before gamesim and the counts are levelled, so a short window completes the sweep's curve first. "
             "Stopping rule: 3 invalid rounds in a row end a workload.")
    print(json.dumps({"date": option(args, "--date"), "groups": plan_groups, "intro": intro}))


def write_sources(out_dir, without=frozenset()):
    """Worker source files for every series and each worker alone; prints `open_master` lines. A box in
    `without` has left the window: it is in no file, so `xcom workers --refresh` does not admit it, and gets
    no master."""
    workers = {w["name"]: w for w in json.load(sys.stdin)["workers"] if w["name"] not in without}
    os.makedirs(out_dir, exist_ok=True)

    def put(name, members):
        chosen = [workers[m] for m in members if m in workers]
        json.dump({"workers": chosen, "pending": False}, open(f"{out_dir}/{name}.json", "w"))

    put("workers-all", list(workers))
    for name, spec in rep.SERIES.items():
        put(f"workers-{name}", spec["members"][1:])
    for name in workers:
        put(f"workers-only-{name}", [name])
    for name, w in workers.items():
        print(f"open_master {name} {w['login']} {w['addresses'][0]} '{w['host_key']}'")


def admission():
    for w in json.load(sys.stdin)["workers"]:
        print(w["name"], w["state"].replace(" ", "_"), w["reason"].replace("\n", " "))


def probe_check(ref, results, xcom, worker):
    known = set(open(ref).read().split("\n"))
    got = [l for l in open(results).read().split("\n") if l]
    rows = [json.loads(l) for l in open(xcom) if l.strip()]
    placed = sum(1 for r in rows if r["placement"] == "remote" and r.get("worker") == worker)
    bad = [l for l in got if l not in known]
    if bad or not got or placed == 0:
        print(f"FAIL {worker}: {len(got)} result lines, {len(bad)} differ from the plain run, {placed} units placed there")
        return 1
    print(f"OK {worker}: {len(got)} result lines equal the plain run, {placed} units placed there")
    return 0


def fake_verdict(directory, k, series_list, solo, slow, args):
    """Dry run: leave the files the scheduler reads, as if round k had run."""
    valid = option(args, "--valid") == "1"
    why = [] if valid else ["dry run: marked invalid"]
    solo, slow = solo.split(","), [] if slow == "-" else slow.split(",")

    def fake(series):
        members = rep.SERIES[series]["members"]
        arms = {f"one-{m}": 100.0 for m in members if m in solo}
        full = len(arms) == len(members)
        return {"valid": valid, "why": why, "ratio": 0.7, "placed_share": 0.6, "placed_per_worker": {},
                "makespan_s": {**arms, series: 70.0}, "skipped": [m for m in members if m not in solo],
                "premise_failed": [m for m in slow if m in members] if full and "--premise-fails" in args else []}
    results = {s: fake(s) for s in series_list.split(",")}
    out = {"round": int(k), "series": results, "valid_any": valid,
           "full": not any(r["skipped"] for r in results.values()),
           "premise_failed": sorted({m for r in results.values() for m in r["premise_failed"]}),
           "finished": float(option(args, "--finished")), "seconds": float(option(args, "--seconds"))}
    json.dump(out, open(f"{directory}/r{k}.verdict", "w"))
    open(f"{directory}/r{k}.done", "w").write("done\n")


def option(args, name, default=None):
    return args[args.index(name) + 1] if name in args else default


def main(argv):
    cmd, args = argv[0], argv[1:]
    without = set(filter(None, (option(args, "--without", "") or "").split(",")))
    if cmd == "groups":
        print(json.dumps(groups(without)))
    elif cmd == "plan-json":
        plan_json(args)
    elif cmd == "estimate":
        print(estimate_text(args[0], without, float(option(args, "--budget-s", 0))))
    elif cmd == "next":
        data = option(args, "--data", os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "m10"))
        print(next_round(data, args[0], float(option(args, "--now")), float(option(args, "--stop-at"))))
    elif cmd == "seconds":
        print(round(round_estimate(args[0], args[2], args[1].split(","), args[3].split(","))["round_s"]))
    elif cmd == "sources":
        write_sources(args[0], without)
    elif cmd == "admission":
        admission()
    elif cmd == "probe-check":
        sys.exit(probe_check(*args))
    elif cmd == "fake-verdict":
        fake_verdict(args[0], args[1], args[2], args[3], args[4], args[5:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
