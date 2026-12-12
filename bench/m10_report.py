#!/usr/bin/env python3
"""M10 statistics.

    python3 -I bench/m10_report.py DATA_DIR WORKLOAD
        The Nov 15 series: DATA_DIR/WORKLOAD holds pool2 rounds. Prints one JSON object.
    python3 -I bench/m10_report.py judge ROUND_DIR GATE_DIR K SERIES[,SERIES] [--write --finished E --seconds S]
        Judges round K of a window group directory for each series; prints JSON; with
        --write also leaves ROUND_DIR/rK.verdict, which bench/m10_window_plan.py reads.
    python3 -I bench/m10_report.py series NAME
        Prints the series as shell assignments (bench/m10_round.sh evals them).
    python3 -I bench/m10_report.py window DATA_DIR WINDOW_DIR
        Prints the window's section of bench/m10-report.md (markdown).

DATA_DIR is bench/data/m10: gate/ holds the idle baselines and per-unit times. A window
directory holds GROUP/WORKLOAD/rK.* for each group and a plan.json (bench/m10_window.sh).
Validity rules are bench/m10-plan.md's, with amendment 4: a pool round is valid when at
least 40% of its units were logged `remote`, and foreign CPU is counted above the box's idle
baseline. A series is judged on its own arms: its members' one-box arms and its pool arm.
Statistics: median ratio, 95% percentile bootstrap (10000 resamples, seed 20261115, as M7),
one-sided sign test on rounds below 1.0.
"""
import json
import math
import os
import random
import statistics
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import m10_boxes
import m10_ceiling

SLOTS = {b: row["threads"] for b, row in m10_boxes.BOXES.items()}
SERIES = m10_boxes.SERIES
# The 2026-11-15 rounds ran pool2 at N = 144 (the plan's first N); the legacy report judges them so.
SERIES_2026_11_15 = {"pool2": {"members": ["workstation-a", "workstation-b"], "n": 144}}
FOREIGN_SHARE = 0.03
# A small box's 3% is noise: laptop-e' is 0.12 cores, workstation-a's 0.36. Foreign CPU counts only above both limits.
FOREIGN_FLOOR_CORES = 0.5
PLACED_MIN = 0.40
GO_LINE = 0.87
MIN_VALID = 5
# A box whose gate replay is more than this many times the best member's cannot be the best one-box arm,
# so its solo arm is skipped in most rounds (plan, amendment 7).
SLOW_FACTOR = 2.0


def sign_test_p(below, n):
    return sum(math.comb(n, i) for i in range(below, n + 1)) / 2 ** n


def bootstrap_ci(xs, resamples=10000, seed=20261115):
    rng = random.Random(seed)
    meds = sorted(statistics.median(rng.choices(xs, k=len(xs))) for _ in range(resamples))
    return meds[int(0.025 * resamples)], meds[int(0.975 * resamples) - 1]


def idle_rate(data, box):
    path = f"{data}/gate/{box}.idle.json"
    if not os.path.exists(path):
        return None
    j = json.load(open(path))
    return j["idle_busy_cpu_s"] / j["window_s"]


def idle_rates(data):
    return {b: idle_rate(data, b) or 0.0 for b in SLOTS}


def excess_share(foreign_cpu_s, makespan, rate, slots):
    """Foreign CPU above the box's idle baseline, as a share of its capacity."""
    return (foreign_cpu_s - rate * makespan) / (slots * makespan)


def foreign_over_limit(share, box):
    """Whether foreign CPU of `share` of the box's capacity breaks the rule: more than FOREIGN_SHARE of the box
    and more than FOREIGN_FLOOR_CORES."""
    cores = share * SLOTS[box]
    return share > FOREIGN_SHARE and cores > FOREIGN_FLOOR_CORES


def worker_foreign(samples_path, t0, t1, xcom_rows, worker):
    """A worker's busy CPU seconds over the pool arm minus the worker_run_us of units placed on it."""
    rows = [json.loads(l) for l in open(samples_path) if l.strip()]

    def busy_at(t):
        before = [r for r in rows if r["t"] <= t] or rows[:1]
        after = [r for r in rows if r["t"] >= t] or rows[-1:]
        a, b = before[-1], after[0]
        if b["t"] == a["t"]:
            return a["busy_ticks"]
        return a["busy_ticks"] + (b["busy_ticks"] - a["busy_ticks"]) * (t - a["t"]) / (b["t"] - a["t"])

    busy = (busy_at(t1) - busy_at(t0)) / 100
    own = sum(r["worker_run_us"] for r in xcom_rows
              if r["placement"] == "remote" and r.get("worker") == worker and r.get("worker_run_us")) / 1e6
    return busy - own


def workstation_b_foreign(samples_path, t0, t1, xcom_rows):
    return worker_foreign(samples_path, t0, t1, xcom_rows, "workstation-b")


def read_jsonl(path):
    return [json.loads(l) for l in open(path) if l.strip()]


def read_arms(base, members):
    """(boxes whose one-box arm ran, boxes the gate called slow) of round BASE: rK.arms, written by
    bench/m10_round.sh. A round without the file ran every member's arm, as the earlier windows did."""
    path = f"{base}.arms"
    if not os.path.exists(path):
        return list(members), []
    arms = json.load(open(path))
    return [m for m in members if m in arms["solo"]], arms["slow"]


def judge_series(base, series, rates, table=SERIES):
    """base is DIR/rK. Arms: one-BOX for each member, and the pool arm named as the series."""
    spec = table[series]
    members = spec["members"]
    solo, slow = read_arms(base, members)
    names = [f"one-{m}" for m in solo] + [series]
    missing = [a for a in names if not os.path.exists(f"{base}.{a}.json") or os.path.getsize(f"{base}.{a}.json") == 0]
    if missing or not os.path.exists(f"{base}.{series}.xcom.jsonl"):
        return {"valid": False, "why": ["arm did not run: " + ", ".join(missing or [series + " log"])]}
    arms = {a: json.load(open(f"{base}.{a}.json")) for a in names}
    why = []
    for a, j in arms.items():
        if j["exit"] != 0 or j["units"] != j["n"] or j["n"] != spec["n"]:
            why.append(f"{a}: exit {j['exit']}, {j['units']} of {j['n']} units (series wants {spec['n']})")
    if len({j["digest"] for j in arms.values()}) != 1:
        why.append("digests differ: " + ", ".join(f"{a} {j['digest']}" for a, j in arms.items()))
    xrows = read_jsonl(f"{base}.{series}.xcom.jsonl")
    remote = [r for r in xrows if r["placement"] == "remote"]
    placed = len(remote) / max(1, len(xrows))
    per_worker = {w: sum(1 for r in remote if r.get("worker") == w) for w in members[1:]}
    if placed < PLACED_MIN:
        why.append(f"{series} placed {placed:.0%} of units")
    shares = {}
    for m in solo:
        j = arms[f"one-{m}"]
        shares[f"one-{m}@{m}"] = excess_share(j["foreign_cpu_s"], j["makespan_s"], rates[m], SLOTS[m])
    p = arms[series]
    shares[f"{series}@workstation-a"] = excess_share(p["foreign_cpu_s"], p["makespan_s"], rates["workstation-a"], SLOTS["workstation-a"])
    for w in members[1:]:
        sp = f"{base}.{series}.{w}.samples"
        if not os.path.exists(sp) or os.path.getsize(sp) == 0:
            why.append(f"{series}: no samples of {w}")
            continue
        z = worker_foreign(sp, p["t0"], p["t1"], xrows, w)
        shares[f"{series}@{w}"] = excess_share(z, p["makespan_s"], rates[w], SLOTS[w])
    for key, share in shares.items():
        box = key.rsplit("@", 1)[1]
        if foreign_over_limit(share, box):
            why.append(f"foreign CPU on {key} {share:.1%} of capacity ({share * SLOTS[box]:.2f} cores) above idle")
    best = min(arms[f"one-{m}"]["makespan_s"] for m in solo)
    # A round that ran every solo arm measures the premise of the skipping: a box the gate called slow is.
    failed = [] if len(solo) < len(members) else [
        m for m in slow if m in members and arms[f"one-{m}"]["makespan_s"] <= SLOW_FACTOR * best]
    return {"valid": not why, "why": why, "placed_share": placed, "placed_per_worker": per_worker,
            "skipped": [m for m in members if m not in solo], "premise_failed": failed,
            "makespan_s": {a: j["makespan_s"] for a, j in arms.items()},
            "foreign_excess_share": {k: round(v, 4) for k, v in shares.items()},
            "ratio": p["makespan_s"] / best, "ratio_members": p["makespan_s"] / best}


def judge_round(directory, k, series_list, rates, table=SERIES):
    done = f"{directory}/r{k}.done"
    base = f"{directory}/r{k}"
    note = open(done).read().strip() if os.path.exists(done) else "no r%d.done" % k
    out = {"round": k, "series": {}}
    for s in series_list:
        if note.startswith("skipped") or not os.path.exists(done):
            out["series"][s] = {"valid": False, "why": ["round did not run: " + note]}
        else:
            out["series"][s] = judge_series(base, s, rates, table)
    out["valid_any"] = any(v["valid"] for v in out["series"].values())
    out["full"] = not any(v.get("skipped") for v in out["series"].values())
    out["premise_failed"] = sorted({m for v in out["series"].values() for m in v.get("premise_failed", [])})
    return out


def stats_of(ratios):
    if not ratios:
        return None
    lo, hi = bootstrap_ci(ratios) if len(ratios) > 1 else (ratios[0], ratios[0])
    below = sum(1 for x in ratios if x < 1.0)
    med = statistics.median(ratios)
    p = sign_test_p(below, len(ratios))
    return {"valid_rounds": len(ratios), "median_ratio": med, "ci95": [lo, hi],
            "below_1": below, "sign_p": p, "go": med <= GO_LINE and p < 0.04}


def verdict_of(stats, ceiling):
    if ceiling is not None and ceiling > GO_LINE:
        return "No-go (ceiling)"
    if stats is None:
        return "not run"
    if stats["valid_rounds"] < MIN_VALID:
        return f"not decided ({stats['valid_rounds']} valid rounds, M7's minimum is {MIN_VALID})"
    if stats["go"]:
        return "Go"
    if stats["median_ratio"] >= 1.0:
        return "No-go"
    return "Marginal"


def gate_boxes(data, workload, rates):
    """Per box the first gate repeat with no foreign load, as the plan's Gate 2 says: foreign CPU
    above the box's idle baseline within FOREIGN_SHARE of its capacity or FOREIGN_FLOOR_CORES. When every repeat is
    loaded, the least loaded one, and the box's `_meta` says `loaded`."""
    boxes = {}
    for box in SLOTS:
        repeats = []
        for k in (1, 2, 3):
            jp, tp = f"{data}/gate/{box}.{workload}.r{k}.json", f"{data}/gate/{box}.{workload}.r{k}.times"
            if not (os.path.exists(jp) and os.path.exists(tp)) or os.path.getsize(jp) == 0:
                continue
            j = json.load(open(jp))
            share = excess_share(j["foreign_cpu_s"], j["makespan_s"], rates.get(box) or 0.0, SLOTS[box])
            repeats.append((share, k, j, tp))
        if not repeats:
            continue
        clean = [r for r in repeats if not foreign_over_limit(r[0], box)]
        share, k, j, tp = clean[0] if clean else min(repeats, key=lambda r: r[0])
        boxes[box] = {"slots": SLOTS[box], "times": m10_ceiling.read_times(tp),
                      "_meta": {"repeat": k, "makespan_s": j["makespan_s"],
                                "foreign_excess_share": round(share, 4), "loaded": not clean}}
    return boxes


def gate_ceilings(data, workload, rates):
    """Ceiling of every series the gate data covers, each at its own N (identical units repeat)."""
    boxes = gate_boxes(data, workload, rates)
    result = {"per_box": {}, "pools": {}}
    for name, spec in SERIES.items():
        if not set(spec["members"]) <= boxes.keys():
            continue
        out = m10_ceiling.analyse({m: boxes[m] for m in spec["members"]}, {name: spec["members"]}, units=spec["n"])
        result["pools"][name] = out["pools"][name]
    if boxes:
        whole = m10_ceiling.analyse(boxes, {})
        result["per_box"] = whole["per_box"]
        for name, b in boxes.items():
            result["per_box"][name]["gate_run"] = b["_meta"]
    return result


def legacy_main(data, workload):
    rates = idle_rates(data)
    rounds = []
    for k in range(1, 40):
        if os.path.exists(f"{data}/{workload}/r{k}.done"):
            r = judge_round(f"{data}/{workload}", k, ["pool2"], rates, SERIES_2026_11_15)
            rounds.append({"round": k, **r["series"]["pool2"]})
    ratios = [r["ratio"] for r in rounds if r["valid"]]
    print(json.dumps({"workload": workload, "idle_rates_cores": rates, "rounds": rounds,
                      "stats": stats_of(ratios), "ceilings": gate_ceilings(data, workload, rates)}, indent=1))


def judge_main(args):
    directory, gate, k, series = args[:4]
    rates = idle_rates(os.path.dirname(gate.rstrip("/")) if gate.rstrip("/").endswith("gate") else gate)
    out = judge_round(directory, int(k), series.split(","), rates)
    if "--write" in args:
        out["finished"] = float(args[args.index("--finished") + 1]) if "--finished" in args else 0.0
        out["seconds"] = float(args[args.index("--seconds") + 1]) if "--seconds" in args else 0.0
        with open(f"{directory}/r{k}.verdict", "w") as f:
            json.dump(out, f)
    print(json.dumps(out, indent=1))


def series_main(name):
    s = SERIES[name]
    members = s["members"]
    print(f"S_MEMBERS='{' '.join(members)}'")
    print(f"S_WORKERS='{' '.join(members[1:])}'")
    print(f"S_N={s['n']}")
    print(f"S_P={sum(SLOTS[m] for m in members)}")


def round_replays(boxes, series, valid):
    """m10_ceiling.round_replay of each valid round, from its one-box arms' makespans."""
    members = SERIES[series]["members"]
    if not set(members) <= boxes.keys():
        return []
    # A skipped box has no measured arm to scale its times by, so only rounds that ran every arm count.
    full = [r for r in valid if all(f"one-{m}" in r["makespan_s"] for m in members)]
    return [m10_ceiling.round_replay(boxes, members, SERIES[series]["n"],
                                     {m: r["makespan_s"][f"one-{m}"] for m in members}) for r in full]


def load_verdicts(directory):
    out = []
    for k in range(1, 100):
        p = f"{directory}/r{k}.verdict"
        if os.path.exists(p):
            with open(p) as f:
                out.append(json.load(f))
    return out


def fence(text):
    return "```\n" + text.strip("\n") + "\n```\n"


def read_text(path):
    return open(path).read() if os.path.exists(path) else "(not recorded)\n"


def loaded_gates(data, series_names):
    """Gate repeats of the boxes in these series that carried foreign load in every repeat."""
    members = {m for s in series_names for m in SERIES[s]["members"]}
    rates = idle_rates(data)
    out = []
    for workload in ("sweep", "gamesim"):
        for box, b in gate_boxes(data, workload, rates).items():
            meta = b["_meta"]
            if box in members and meta["loaded"]:
                out.append(f"{workload} {box} (repeat {meta['repeat']}, {meta['foreign_excess_share']:.1%} of capacity above idle)")
    return out


def premise_rows(win, plan):
    rows = []
    for group in plan.get("groups", {}):
        for workload in ("sweep", "gamesim"):
            verdicts = load_verdicts(f"{win}/{group}/{workload}")
            full = [v for v in verdicts if v.get("full", True)]
            if verdicts and len(full) < len(verdicts):
                failed = sorted({m for v in verdicts for m in v.get("premise_failed", [])})
                rows.append(f"| {workload} | {group} | {len(verdicts)} | {len(full)} | {', '.join(failed) or 'none'} |")
    return rows


def contrast_rows(win, plan):
    """Per workload: the pool of a contrast over its control (the same N, the same round), median
    over the rounds in which both were valid. Below 1.0 the extra box helped."""
    rows = []
    for group, series_list in plan.get("groups", {}).items():
        for control in (s for s in series_list if SERIES[s].get("control_for") in series_list):
            partner = SERIES[control]["control_for"]
            for workload in ("sweep", "gamesim"):
                ratios = []
                for v in load_verdicts(f"{win}/{group}/{workload}"):
                    a, b = v["series"].get(partner, {}), v["series"].get(control, {})
                    if a.get("valid") and b.get("valid") and a.get("makespan_s") and b.get("makespan_s"):
                        ratios.append(a["makespan_s"][partner] / b["makespan_s"][control])
                st = stats_of(ratios)
                rows.append(f"| {workload} | {partner} ({'+'.join(SERIES[partner]['members'])}) over {control} "
                            f"({'+'.join(SERIES[control]['members'])}), N={SERIES[control]['n']} | {len(ratios)} | "
                            + ("none | none | none |" if not st else
                               f"{st['median_ratio']:.3f} | {st['ci95'][0]:.3f} to {st['ci95'][1]:.3f} | "
                               f"{st['below_1']} of {st['valid_rounds']} |"))
    return rows


def window_markdown(data, win):
    rates = idle_rates(data)
    plan = json.load(open(f"{win}/plan.json")) if os.path.exists(f"{win}/plan.json") else {"groups": {}}
    rows, invalid, per_pool = [], [], []
    gate = {w: (gate_ceilings(data, w, rates)["pools"], gate_boxes(data, w, rates)) for w in ("sweep", "gamesim")}
    for group, series_list in plan.get("groups", {}).items():
        for workload in ("sweep", "gamesim"):
            d = f"{win}/{group}/{workload}"
            verdicts = load_verdicts(d)
            ceilings, boxes = gate[workload]
            for s in series_list:
                valid = [v["series"][s] for v in verdicts if v["series"].get(s, {}).get("valid")]
                ratios = [r["ratio"] for r in valid]
                st = stats_of(ratios)
                ceil = ceilings.get(s, {}).get("ceiling")
                replays = round_replays(boxes, s, valid)
                cell = lambda x, f: "none" if x is None else f.format(x)
                rows.append(f"| {workload} | {s} ({'+'.join(SERIES[s]['members'])}) | N={SERIES[s]['n']} | "
                            f"{len(ratios)} of {len(verdicts)} | "
                            f"{cell(st and st['median_ratio'], '{:.3f}')} | "
                            f"{cell(st and st['ci95'], '{0[0]:.3f} to {0[1]:.3f}')} | "
                            f"{cell(st and st['sign_p'], '{:.4f}')}"
                            f"{'' if not st else ' (%d of %d below 1.0)' % (st['below_1'], st['valid_rounds'])} | "
                            f"{cell(ceil, '{:.3f}')} | {cell(statistics.median(replays) if replays else None, '{:.3f}')} | "
                            f"{verdict_of(st, ceil)} |")
                shares = [v["series"][s]["placed_share"] for v in verdicts if v["series"].get(s, {}).get("valid")]
                if shares:
                    workers = {}
                    for v in verdicts:
                        if v["series"].get(s, {}).get("valid"):
                            for w, c in v["series"][s]["placed_per_worker"].items():
                                workers.setdefault(w, []).append(c)
                    per_pool.append(f"| {workload} | {s} | {statistics.median(shares):.0%} | " + ", ".join(
                        f"{w} {statistics.median(c):g}" for w, c in workers.items()) + " |")
                for v in verdicts:
                    r = v["series"].get(s)
                    if r and not r["valid"]:
                        invalid.append(f"| {workload} | {s} | {v['round']} | {'; '.join(r['why'])} |")
    out = [f"<!-- m10-window {plan.get('date', '')} -->", "",
           f"## Window {plan.get('date', '')}: scaling curve from pool2 to pool5", "",
           plan.get("intro", ""), "",
           "ratio = pool makespan / best one-box arm of the same round. \"Valid\" counts rounds that "
           "passed every rule of the plan; the second number is rounds attempted. Gate replay is the plan's "
           "ceiling: the no-cost list-scheduling replay of the gate's unit times at the pool's N, which "
           "decides whether a pool runs. Round replay is the same replay with each box's unit times scaled "
           "to that round's one-box arm, median over valid rounds. Neither is a bound: a unit runs faster "
           "on a box that is not full (the gate's solo times against its full-box times), and a pool "
           "leaves slots idle.", "",
           "| Workload | Pool | N | Valid rounds | Median ratio (derived) | 95% CI (derived) | Sign test p (derived) "
           "| Gate replay (derived) | Round replay (derived) | Verdict |",
           "|---|---|---|---|---|---|---|---|---|---|", *rows, ""]
    gates = loaded_gates(data, [s for sl in plan.get("groups", {}).values() for s in sl])
    if gates:
        out += ["Gate repeats with no clean repeat (every repeat above the 3% foreign-CPU rule; the least loaded was "
                "replayed, so these gate replays carry that load): " + "; ".join(gates) + ".", ""]
    premise = premise_rows(win, plan)
    if premise:
        out += ["Solo arms of slow boxes are skipped except in round 1 and every third round after it (plan, amendment 7); "
                "those rounds also check that each skipped box is still more than %g times slower than the best arm "
                "(measured):" % SLOW_FACTOR, "",
                "| Workload | Group | Rounds | Rounds with every solo arm | Premise failed in |", "|---|---|---|---|---|", *premise, ""]
    contrast = contrast_rows(win, plan)
    if contrast:
        out += ["Slow-box contrast, pool makespan of the pool with the slow box over its control in the same round "
                "(measured, derived ratio):", "",
                "| Workload | Pools | Rounds both valid | Median | 95% CI | Rounds below 1.0 |",
                "|---|---|---|---|---|---|", *contrast, ""]
    if per_pool:
        out += ["Units logged `remote` in valid rounds, median per round (measured):", "",
                "| Workload | Pool | Placed share | Per worker |", "|---|---|---|---|", *per_pool, ""]
    if invalid:
        out += ["### Invalid rounds", "", "| Workload | Pool | Round | Why |", "|---|---|---|---|", *invalid, ""]
    for title, name in (("Estimate and plan", "estimate.txt"), ("Preflight", "preflight.txt"),
                        ("Holds and stops", "holds.tsv"), ("Release", "release.txt"),
                        ("Stopped early", "stopped.txt")):
        text = read_text(f"{win}/{name}")
        if text != "(not recorded)\n" or name in ("preflight.txt", "release.txt"):
            out += [f"### {title}", "", fence(text)]
    return "\n".join(out) + "\n"


def main(argv):
    if argv and argv[0] == "judge":
        return judge_main(argv[1:])
    if argv and argv[0] == "series":
        return series_main(argv[1])
    if argv and argv[0] == "window":
        return print(window_markdown(argv[1], argv[2]), end="")
    legacy_main(*argv)


if __name__ == "__main__":
    main(sys.argv[1:])
