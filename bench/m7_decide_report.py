"""The M7 report from the rounds bench/m7_decide.sh kept.

usage: python3 -I m7_decide_report.py ROUNDS_DIR PLANNED_ROUNDS   markdown on stdout
       python3 -I m7_decide_report.py --self-test

Reads ROUNDS_DIR/round-N.json for N = 1..PLANNED_ROUNDS and applies the
design's two verdict tables (the prototype design, Thesis).
A round counts for the ratios when every build of all three arms exited 0.
A round is valid when it counts for the ratios and the simulator, replayed at
the O series sampled during its one-box arm (`one_box_check`, written by
bench/m7_sim.py --check-round), predicted that arm's measured time within 10%.
The No-go and No spare capacity rows use valid rounds only and need at least 6
of them; with fewer the verdict is Marginal.

ratio_one is T_pool / T_one, with T_one the smaller of the round's measured
one-box run and its simulated workstation-b alone (prediction.worker_alone_s, at that
round's measured capacities). Go needs the round budget kept (no round
starts after 8 h; at least 5 rounds; with 8 or 9 rounds at most one round at
1.0 or above, with 5 to 7 none) and every pool run's identity check to pass,
in every finished round.

Another worker than workstation-b is named by the environment, all optional:
M7_WORKER_NAME (default workstation-b; the report names it), M7_WORKER_SPEED (default
0.78, the simulator's sigma for the map), M7_TOOLCHAIN, M7_REPORT_PREFACE and
M7_REPORT_AFTERWORD (files whose text opens and closes the report, for a
prediction written before the rounds and the reading written after), and
M7_COMPARE_DIR with M7_COMPARE_NAME and M7_COMPARE_SPEED (an earlier run's
rounds, for a comparison table). Rounds set aside by m7_decide.sh because a
land gate ran during them (round-N.gate-overlap-aK.json) are listed, and do not count.
"""
import datetime
import json
import math
import os
import statistics
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

ARMS = ("one", "split", "pool")
ONE_BOX_TOLERANCE = 0.10
GO_RATIO_ONE = 0.87
GO_SIGN_P = 0.04
MIN_ROUNDS = 5
MIN_VALID_ROUNDS = 6
BUDGET_S = 8 * 3600
DESIGN_ROUNDS = 9
SPLIT_BANDS = (0.95, 1.05)
WORKER = os.environ.get("M7_WORKER_NAME", "workstation-b")
WORKER_SPEED = float(os.environ.get("M7_WORKER_SPEED", "0.78"))
TAIL_PAYS = 0.90


def sign_test_p(below, n):
    """One-sided: the chance of `below` or more of n rounds under 1.0 when
    each is a fair coin."""
    return sum(math.comb(n, i) for i in range(below, n + 1)) / 2 ** n


def second_worst(values):
    return sorted(values, reverse=True)[1] if len(values) >= 2 else None


def t_one(r):
    """The design's T_one: the smaller of the measured one-box run and the
    simulated workstation-b alone at this round's capacities."""
    return min(r["arms"]["one"]["makespan_s"], r["prediction"]["worker_alone_s"])


def ratio_one(r):
    return r["arms"]["pool"]["makespan_s"] / t_one(r)


def slow_rounds_allowed(n):
    """Rounds with ratio_one at 1.0 or above that Go tolerates: one with 8 or
    9 rounds, none with fewer."""
    return 1 if n >= 8 else 0


def budget_kept(rounds):
    return all(r.get("started_s", 0) < BUDGET_S for r in rounds)


def one_box_check(r):
    return r.get("one_box_check")


def sim_valid(r):
    """The simulator, at the sampled O, predicted the round's one-box arm within 10%."""
    check = one_box_check(r)
    return bool(check) and bool(check["valid"])


def round_ok(r):
    return all(builds_ok(r["arms"][a]) for a in ARMS)


def builds_ok(arm):
    builds = arm.get("builds") or {}
    return bool(builds) and all(b["exit"] == 0 for b in builds.values()) and arm.get("xcom_exit", 0) == 0


def identity_ok(arm):
    cmp = arm.get("cmp")
    return bool(cmp) and all(c["same"] for c in cmp)


def verdict(facts):
    """facts: median_ratio_one, below, n, identity_ok, budget_ok, and over the
    valid rounds only: n_valid, median_ratio_one_valid, median_pred_one.
    The design's first table, rows in the order that makes them exclusive."""
    m = facts["median_ratio_one"]
    mv, pred = facts["median_ratio_one_valid"], facts["median_pred_one"]
    if m is None or facts["n"] < MIN_ROUNDS:
        return "No verdict", f"{facts['n']} valid rounds; the design needs at least {MIN_ROUNDS}"
    p = sign_test_p(facts["below"], facts["n"])
    slow = facts["n"] - facts["below"]
    allowed = slow_rounds_allowed(facts["n"])
    if (m <= GO_RATIO_ONE and slow <= allowed and p < GO_SIGN_P
            and facts["identity_ok"] and facts["budget_ok"]):
        return "Go", (f"median ratio_one {m:.3f} <= {GO_RATIO_ONE}, {slow} of {facts['n']} rounds at 1.0 or above "
                      f"(allowed {allowed}), sign test p {p:.4f}, every pool cmp passed")
    enough = facts["n_valid"] >= MIN_VALID_ROUNDS
    if enough and mv >= 1.0 and pred <= GO_RATIO_ONE:
        return "No-go", (f"median ratio_one {mv:.3f} >= 1.0 while the median prediction is {pred:.3f}, "
                         f"over {facts['n_valid']} valid rounds")
    if enough and pred > GO_RATIO_ONE:
        return "No spare capacity", (f"median predicted ratio_one {pred:.3f} > {GO_RATIO_ONE} over "
                                     f"{facts['n_valid']} valid rounds. Record it and ask for a Nomad reservation")
    why = [f"median ratio_one {m:.3f}", f"{slow} rounds at 1.0 or above (allowed {allowed})",
           f"sign test p {p:.4f}"]
    if not enough:
        why.append(f"{facts['n_valid']} valid rounds (one-box error within 10%); No-go and No spare capacity "
                   f"need {MIN_VALID_ROUNDS}")
    if not facts["identity_ok"]:
        why.append("a pool cmp failed")
    if not facts["budget_ok"]:
        why.append("a round started after the 8 h budget")
    return "Marginal", ", ".join(why) + "; report it with the tax and the ceiling"


def split_reading(median_split):
    if median_split is None:
        return "no reading"
    low, high = SPLIT_BANDS
    if median_split <= low:
        return "Pooling beats job placement. Continue to stage 3 for builds"
    if median_split <= high:
        return ("Equal speed. xcom's value is that the worker needs no checkout. "
                "Report it as an open question")
    return ("Job placement through jobsched is the better tool for build throughput. "
            "xcom's next target is stage 4 and long single processes")


def load_rounds(rounds_dir, planned):
    out = []
    for n in range(1, planned + 1):
        path = os.path.join(rounds_dir, f"round-{n}.json")
        if os.path.exists(path):
            out.append(json.load(open(path)))
    return out


def median_or_none(xs):
    xs = [x for x in xs if x is not None]
    return statistics.median(xs) if xs else None


def summarise(rounds):
    ok = [r for r in rounds if round_ok(r)]
    valid = [r for r in ok if sim_valid(r)]
    one = [ratio_one(r) for r in ok]
    spl = [r["arms"]["pool"]["makespan_s"] / r["arms"]["split"]["makespan_s"] for r in ok]
    tail = {a: second_worst([r["arms"][a]["makespan_s"] for r in ok]) for a in ARMS}
    predicted = lambda key: median_or_none([(r.get("prediction") or {}).get(key) for r in valid])
    facts = {"median_ratio_one": median_or_none(one), "below": sum(x < 1.0 for x in one), "n": len(one),
             "n_valid": len(valid), "median_ratio_one_valid": median_or_none([ratio_one(r) for r in valid]),
             "median_pred_one": predicted("ratio_one"),
             "identity_ok": bool(rounds) and all(identity_ok(r["arms"]["pool"]) for r in rounds),
             "budget_ok": budget_kept(rounds)}
    return {"rounds": rounds, "ok": ok, "valid": valid, "ratio_one": one, "ratio_split": spl, "tail": tail,
            "facts": facts, "median_ratio_split": median_or_none(spl), "median_pred_split": predicted("ratio_split")}


def fmt(x, spec=".3f"):
    return "n/a" if x is None else format(x, spec)


def section_verdict(s, planned):
    f = s["facts"]
    name, why = verdict(f)
    lines = [f"## Verdict\n", f"**{name}**: {why}.\n"]
    if any(r.get("fixture") for r in s["rounds"]):
        lines.append("**Fixture data, not measured.** These rounds exercise the report only.\n")
    if f["n"] != DESIGN_ROUNDS or planned != DESIGN_ROUNDS:
        lines.append(f"Provisional: the design fixes {DESIGN_ROUNDS} rounds; this report has {f['n']} with every "
                     f"build ok, of {planned} planned.\n")
    lines.append(f"Reading from `ratio_split` (median {fmt(s['median_ratio_split'])}): "
                 f"{split_reading(s['median_ratio_split'])}.\n")
    return lines


def section_ratios(s, rounds):
    f = s["facts"]
    p = sign_test_p(f["below"], f["n"]) if f["n"] else None
    return ["## Ratios\n", "| Measure | Value |", "|---|---|",
            f"| Rounds finished, builds ok (all exit 0), valid (and one-box error within 10%) "
            f"| {len(rounds)}, {f['n']}, {f['n_valid']} |",
            f"| Median `ratio_one` over the valid rounds | {fmt(f['median_ratio_one_valid'])} "
            f"(No-go and No spare capacity need {MIN_VALID_ROUNDS} valid rounds) |",
            f"| Median `ratio_one` (pool over T_one) | {fmt(f['median_ratio_one'])} |",
            f"| Median `ratio_split` | {fmt(s['median_ratio_split'])} |",
            f"| Rounds with `ratio_one` below 1.0 | {f['below']} of {f['n']} "
            f"(Go allows {slow_rounds_allowed(f['n'])} at 1.0 or above) |",
            f"| Sign test, one-sided | p = {fmt(p, '.4f')} (Go needs below {GO_SIGN_P}) |",
            f"| Round budget kept (no round after 8 h) | {'yes' if f['budget_ok'] else '**no**'} |",
            f"| Median per-round prediction over the valid rounds, `ratio_one` | {fmt(f['median_pred_one'])} |",
            f"| Median per-round prediction over the valid rounds, `ratio_split` | {fmt(s['median_pred_split'])} |",
            ""]


def bootstrap_ci(xs, resamples=10000, seed=20261115):
    """95 % percentile interval of the median over resamples of xs with replacement."""
    import random
    rng = random.Random(seed)
    meds = sorted(statistics.median(rng.choices(xs, k=len(xs))) for _ in range(resamples))
    return meds[int(0.025 * resamples)], meds[int(0.975 * resamples) - 1]


def section_uncertainty(s):
    """How far the medians can be trusted at this many rounds."""
    n = s["facts"]["n"]
    if n < 2:
        return ["## Uncertainty\n", f"{n} round with every build ok; no interval.\n"]
    pool_loses = sum(x > 1.0 for x in s["ratio_split"])
    rows = [("ratio_one", s["ratio_one"]), ("ratio_split", s["ratio_split"])]
    lines = ["## Uncertainty\n",
             f"n = {n} rounds with every build ok (rounds a land gate overlapped are set aside and not counted). "
             "The interval is the 95 % percentile bootstrap of the median, 10000 resamples with a fixed seed; "
             "with so few rounds it is wide and says little beyond the range of the rounds.\n",
             "| Measure | Median | 95 % interval | Min | Max |", "|---|---|---|---|---|"]
    for name, xs in rows:
        lo, hi = bootstrap_ci(xs)
        lines.append(f"| {name} | {statistics.median(xs):.3f} | {lo:.3f} to {hi:.3f} | {min(xs):.3f} | {max(xs):.3f} |")
    lines.append(f"\nPool slower than split (`ratio_split` above 1.0) in {pool_loses} of {n} rounds; one-sided sign "
                 f"test p = {sign_test_p(pool_loses, n):.4f}.\n")
    return lines


def section_tail(s):
    t = s["tail"]
    ratio = t["pool"] / t["split"] if t["pool"] and t["split"] else None
    reading = ("n/a" if ratio is None else
               "rebalancing pays under load swings" if ratio <= TAIL_PAYS else "no tail gain shown")
    n = s["facts"]["n"]
    return ["## Tail row\n", f"Each arm's second-worst makespan of {n} rounds with every build ok.\n",
            "| Arm | Second-worst makespan s |", "|---|---|",
            *[f"| {a} | {fmt(t[a], '.1f')} |" for a in ARMS],
            f"\nPool / split on the tail: **{fmt(ratio)}** ({reading}; the design's line is {TAIL_PAYS}).\n"]


def section_foreign(rounds):
    lines = ["## Foreign CPU seconds per arm\n",
             "Busy CPU of the box over the arm less the arm's own CPU (`bench/m7_arms.sh`).\n",
             "| Arm | Home median | Home total | Worker median | Worker total |", "|---|---|---|---|---|"]
    for a in ARMS:
        cells = []
        for box in ("home", "worker"):
            xs = [r["arms"][a]["foreign_cpu_s"][box] for r in rounds
                  if r["arms"][a].get("foreign_cpu_s", {}).get(box) is not None]
            cells += [fmt(median_or_none(xs), ".1f"), fmt(sum(xs) if xs else None, ".1f")]
        lines.append(f"| {a} | " + " | ".join(cells) + " |")
    return lines + [""]


def section_identity(rounds):
    lines = ["## Identity\n",
             "`bench/m7_identity.py check` of each pool tree against the round's one-box tree, outside the "
             "equivalence set. A file in one tree only fails.\n",
             "| Round | Project | Same | Compared | Only one-box | Only pool | Differ |", "|---|---|---|---|---|---|---|"]
    for r in rounds:
        for c in r["arms"]["pool"].get("cmp") or [{"project": "(none)", "same": False}]:
            lines.append(f"| {r['round']} | {c['project']} | {'yes' if c['same'] else '**no**'} | "
                         f"{c.get('compared', '')} | {c.get('only_a', '')} | {c.get('only_b', '')} | "
                         f"{c.get('differ_count', '')} |")
    return lines + [""]


def capacity_cell(r):
    c = (r.get("prediction") or {}).get("capacities") or {}
    if not c:
        return "n/a"
    return f"{c['home']['capacity']}/{c['home']['nproc']}, {c['worker']['capacity']}/{c['worker']['nproc']}"


def mean_o(r, arm, box):
    series = ((r.get("capacity_series") or {}).get(arm) or {}).get(box)
    return statistics.fmean(o for _, o in series) if series else None


def section_validity(rounds):
    lines = ["## Round validity\n",
             "The simulator, at the O series sampled every 30 s during the round's one-box arm "
             "(`bench/m7_arms.sh`), predicts that arm's makespan (`bench/m7_sim.py --check-round`). A round is "
             f"valid when the error is within {ONE_BOX_TOLERANCE:.0%} and every build exited 0. "
             f"The No-go and No spare capacity rows use valid rounds only and need {MIN_VALID_ROUNDS}.\n",
             "| Round | One-box measured s | Predicted s | Error | Valid | Mean O home, worker (one-box arm) |",
             "|---|---|---|---|---|---|"]
    for r in rounds:
        c = one_box_check(r)
        ok = round_ok(r) and sim_valid(r)
        o = f"{fmt(mean_o(r, 'one', 'home'), '.2f')}, {fmt(mean_o(r, 'one', 'worker'), '.2f')}"
        lines.append(f"| {r['round']} | {r['arms']['one']['makespan_s']} | "
                     f"{fmt(c and c['predicted_s'], '.1f')} | {fmt(c and c['error'], '+.1%')} | "
                     f"{'yes' if ok else '**no**'}{'' if c else ' (no O series)'} | {o} |")
    return lines + [""]


def section_rounds(rounds):
    lines = ["## Rounds\n",
             "Capacity O is threads of nice-10 work each box gave before the round (`bench/m7_capacity.py`), "
             "home then worker. Predictions are the simulator's (`bench/m7_sim.py --round`) from those "
             "capacities, recorded before the arms ran. T_one is the smaller of the measured one-box run and "
             f"the simulated {WORKER} alone.\n",
             f"| Round | Order | Split on worker | One s | {WORKER.capitalize()} alone s (sim) | T_one s | Split s | Pool s "
             "| ratio_one | ratio_split | Predicted one, split | O home, worker | First of session | Builds ok |",
             "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in rounds:
        a, p = r["arms"], r.get("prediction") or {}
        ok = all(builds_ok(a[x]) for x in ARMS)
        lines.append(
            f"| {r['round']} | {r['order']} | {r['split']} | {a['one']['makespan_s']} | "
            f"{fmt(p.get('worker_alone_s'), '.1f')} | {t_one(r):.1f} | {a['split']['makespan_s']} | "
            f"{a['pool']['makespan_s']} | {fmt(ratio_one(r))} | "
            f"{fmt(a['pool']['makespan_s'] / a['split']['makespan_s'])} | "
            f"{fmt(p.get('ratio_one'))}, {fmt(p.get('ratio_split'))} | {capacity_cell(r)} | "
            f"{'yes' if r.get('first_in_session') else 'no'} | {'yes' if ok else '**no**'} |")
    return lines + [""]


def median_capacities(rounds):
    """Median measured capacity per box over the rounds, as m7_sim.py takes it."""
    pick = lambda box: [r["prediction"]["capacities"][box] for r in rounds if (r.get("prediction") or {}).get("capacities")]
    home, worker = pick("home"), pick("worker")
    if not home:
        return None
    mid = lambda cs: {"nproc": cs[0]["nproc"], "capacity": statistics.median(c["capacity"] for c in cs)}
    return mid(home), mid(worker)


def map_table(rows):
    on = lambda names: ", ".join(names) if names else "none"
    out = ["| Builds | T_one s | Split, fastest s | Split, free threads s | Pool s | Pool / T_one "
           "| Pool / fastest | Pool / free threads |", "|---|---|---|---|---|---|---|---|"]
    for r in rows:
        out.append(f'| {", ".join(r["builds"])} | {r["t_one_s"]:.1f} | {r["split_fastest_s"]:.1f} '
                   f'(worker: {on(r["split_fastest_on_worker"])}) | {r["split_free_s"]:.1f} '
                   f'(worker: {on(r["split_free_on_worker"])}) | {r["pool_s"]:.1f} | {r["ratio_one"]:.3f} | '
                   f'{r["pool_over_fastest"]:.3f} | {r["pool_over_free"]:.3f} |')
    return out


def section_map(rounds):
    """Pool against job placement for 1 to 4 builds, simulated at the median
    capacities the rounds measured."""
    caps = median_capacities(rounds)
    if caps is None:
        return []
    import m7_ps as ps
    import m7_sim
    profile = m7_sim.load_profile(os.environ.get("M7_PROFILE", m7_sim.PROFILE_DIR))
    ctx = m7_sim.Context(m7_sim.Sources(os.path.join(BENCH, "data", "workloads"), os.path.join(BENCH, "data", "m7"),
                                        {"nushell": "nushell-timings.html.gz"}), ps.Params(sigma=WORKER_SPEED), profile)
    ctx = ctx.but(params=ps.with_capacities(ctx.params, caps))
    home, worker = caps
    return ["## Map: pool against job placement\n",
            f"Simulated (`bench/m7_sim.py --map`) at the median measured capacities: home {home['capacity']} of "
            f"{home['nproc']} threads, worker {worker['capacity']} of {worker['nproc']}. Fastest split: the best "
            "division of whole builds, one box may take all. Free threads: largest build first, each to the box "
            "with the most capacity left.\n", *map_table(m7_sim.map_rows(ctx)), ""]


def text_of(variable):
    """The text of the file the environment variable names, as report lines; none when unset."""
    path = os.environ.get(variable)
    return [open(path).read().rstrip() + "\n"] if path else []


def set_aside_rounds(rounds_dir):
    """Rounds m7_decide.sh set aside because a land gate ran during them."""
    names = sorted(f for f in os.listdir(rounds_dir) if ".gate-overlap-" in f and f.endswith(".json"))
    return [(n, json.load(open(os.path.join(rounds_dir, n)))) for n in names]


def watch_cell(r, box, key, spec):
    return fmt(((r.get("foreign_watch") or {}).get(box) or {}).get(key), spec)


def batch_share(r):
    """The batch's CPU as a share of the worker's threads over the round's three arms."""
    used = ((r.get("foreign_watch") or {}).get("worker") or {}).get("batch_cpu_s")
    threads = (((r.get("prediction") or {}).get("capacities") or {}).get("worker") or {}).get("nproc")
    span = sum(r["arms"][a]["makespan_s"] for a in ARMS)
    return "n/a" if used is None or not threads else f"{used / (threads * span):.1%}"


def section_watch(rounds_dir, rounds):
    """The foreign load each round ran in, and the rounds set aside for a land gate."""
    if not any(r.get("foreign_watch") for r in rounds) and not set_aside_rounds(rounds_dir):
        return []
    lines = ["## Foreign load and land gates\n",
             "`bench/m7_foreign_watch.py` sampled both boxes every 5 s through the run. Load is the mean 1-minute "
             f"load average over the round. Batch CPU is what {WORKER}'s batch service cgroup (its gates run there, "
             "outside any jobsched lease) used during the round; 15 s or more means a gate overlapped it and "
             "m7_decide.sh set the round aside and ran it again.\n",
             "| Round | Home load | Worker load | Batch CPU s | Batch share of worker CPU | Max batch processes | Gate overlap |",
             "|---|---|---|---|---|---|---|"]
    for r in rounds:
        overlap = ((r.get("foreign_watch") or {}).get("worker") or {}).get("overlap")
        lines.append(f"| {r['round']} | {watch_cell(r, 'home', 'mean_load1', '.1f')} | "
                     f"{watch_cell(r, 'worker', 'mean_load1', '.1f')} | {watch_cell(r, 'worker', 'batch_cpu_s', '.1f')} | "
                     f"{batch_share(r)} | {watch_cell(r, 'worker', 'max_batch_procs', 'd')} | "
                     f"{'n/a' if overlap is None else 'yes' if overlap else 'no'} |")
    aside = set_aside_rounds(rounds_dir)
    if aside:
        lines += ["", "Set aside (a land gate ran during the round; each was run again). Not counted in the verdict; "
                  "the ratios show how much a gate moved a round, never a result.\n",
                  "| File | Batch CPU s | Batch share of worker CPU | One s | Split s | Pool s | ratio_one | ratio_split |",
                  "|---|---|---|---|---|---|---|---|"]
        for name, r in aside:
            a = r["arms"]
            lines.append(f"| {name} | {watch_cell(r, 'worker', 'batch_cpu_s', '.1f')} | {batch_share(r)} | "
                         f"{a['one']['makespan_s']} | {a['split']['makespan_s']} | {a['pool']['makespan_s']} | "
                         f"{fmt(ratio_one(r))} | {fmt(a['pool']['makespan_s'] / a['split']['makespan_s'])} |")
    return lines + [""]


def comparison_of(s):
    return {"n": s["facts"]["n"], "ratio_one": s["facts"]["median_ratio_one"],
            "ratio_split": s["median_ratio_split"], "tail": s["tail"],
            "nproc": median_nproc(s["rounds"])}


def median_nproc(rounds):
    caps = [(r.get("prediction") or {}).get("capacities") for r in rounds]
    workers = [c["worker"]["nproc"] for c in caps if c]
    return workers[0] if workers else None


def section_compare(s):
    """This run beside an earlier one (M7_COMPARE_DIR), same rules, other worker."""
    other_dir = os.environ.get("M7_COMPARE_DIR")
    if not other_dir:
        return []
    other_name = os.environ.get("M7_COMPARE_NAME", "workstation-b")
    other_speed = os.environ.get("M7_COMPARE_SPEED", "0.78")
    other = comparison_of(summarise(load_rounds(other_dir, DESIGN_ROUNDS)))
    mine = comparison_of(s)
    tail = lambda c: c["tail"]["pool"] / c["tail"]["split"] if c["tail"]["pool"] and c["tail"]["split"] else None
    row = lambda label, f: f"| {label} | {f(other)} | {f(mine)} |"
    return ["## Comparison with the earlier run\n",
            f"{other_name} from `{other_dir}`, {WORKER} from this run; same rules, same home, same workload.\n",
            f"| Measure | {other_name} | {WORKER} |", "|---|---|---|",
            row("Rounds with every build ok", lambda c: c["n"]),
            row("Worker hardware threads", lambda c: c["nproc"]),
            f"| Compile speed per thread against home (`bench/m7_thread_speed.py`) | {other_speed} | {WORKER_SPEED} |",
            row("Median ratio_one", lambda c: fmt(c["ratio_one"])),
            row("Median ratio_split", lambda c: fmt(c["ratio_split"])),
            row("Tail row, pool / split (second-worst)", lambda c: fmt(tail(c))),
            row("Tail row, pool s", lambda c: fmt(c["tail"]["pool"], ".1f")),
            row("Tail row, split s", lambda c: fmt(c["tail"]["split"], ".1f")),
            ""]


def render(rounds_dir, planned):
    rounds = load_rounds(rounds_dir, planned)
    s = summarise(rounds)
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    title = "# M7 report" if WORKER == "workstation-b" else f"# M7 report, worker {WORKER}"
    head = [title + "\n", *text_of("M7_REPORT_PREFACE"),
            f"Generated by `bench/m7_decide.sh` from `{rounds_dir}` at {now}. Do not edit; rerun the script.\n"]
    body = (section_verdict(s, planned) + section_ratios(s, rounds) + section_uncertainty(s) + section_tail(s)
            + section_validity(rounds) + section_foreign(rounds) + section_identity(rounds)
            + section_rounds(rounds) + section_watch(rounds_dir, rounds) + section_compare(s)
            + section_map(rounds) + text_of("M7_REPORT_AFTERWORD"))
    return "\n".join(head + body)


def facts_of(median, below, n, pred, **kw):
    return {"median_ratio_one": median, "below": below, "n": n, "median_pred_one": pred,
            "n_valid": kw.get("n_valid", n), "median_ratio_one_valid": kw.get("median_valid", median),
            "identity_ok": kw.get("identity_ok", True), "budget_ok": kw.get("budget_ok", True)}


def fixture_round(n, one, workstation_b_sim, pool, error=0.0):
    """A synthetic round: one-box and pool makespans, the simulated workstation-b alone,
    and the one-box check at a given error of the replay against the measured time."""
    build = lambda: {"exit": 0, "wall_s": 1.0}
    arm = lambda makespan, **kw: {"makespan_s": makespan, "builds": {"p": build()}, **kw}
    check = {"predicted_s": one * (1 + error), "measured_s": one, "error": error, "valid": abs(error) <= ONE_BOX_TOLERANCE}
    return {"round": n, "order": "one,split,pool", "split": "tracker", "started_s": 600 * n,
            "arms": {"one": arm(one), "split": arm(pool * 1.05), "pool": arm(pool, cmp=[{"project": "p", "same": True}])},
            "one_box_check": check,
            "prediction": {"worker_alone_s": workstation_b_sim, "ratio_one": 0.8, "ratio_split": 0.95}}


def self_test():
    cases = [
        ("sign test, 8 of 9", round(sign_test_p(8, 9), 4), 0.0195),
        ("sign test, 7 of 9", round(sign_test_p(7, 9), 4), 0.0898),
        ("sign test, 7 of 8 is under 0.04", sign_test_p(7, 8) < GO_SIGN_P, True),
        ("sign test, 5 of 5 is under 0.04", sign_test_p(5, 5) < GO_SIGN_P, True),
        ("second worst of three", second_worst([1.0, 5.0, 3.0]), 3.0),
        ("second worst of one", second_worst([1.0]), None),
        ("one slow round allowed with 9", slow_rounds_allowed(9), 1),
        ("one slow round allowed with 8", slow_rounds_allowed(8), 1),
        ("none allowed with 7", slow_rounds_allowed(7), 0),
        ("none allowed with 5", slow_rounds_allowed(5), 0),
        ("T_one is the simulated workstation-b alone when it is smaller", t_one(fixture_round(1, 900.0, 700.0, 600.0)), 700.0),
        ("T_one is the measured one box when it is smaller", t_one(fixture_round(1, 650.0, 700.0, 600.0)), 650.0),
        ("ratio_one over T_one", round(ratio_one(fixture_round(1, 900.0, 700.0, 560.0)), 3), 0.8),
        ("Go with 9 rounds, 8 under 1.0", verdict(facts_of(0.8, 8, 9, 0.8))[0], "Go"),
        ("9 rounds, 2 at 1.0 or above, is not Go", verdict(facts_of(0.8, 7, 9, 0.8))[0], "Marginal"),
        ("Go with 5 rounds, none slow", verdict(facts_of(0.8, 5, 5, 0.8))[0], "Go"),
        ("5 rounds, one slow, is not Go", verdict(facts_of(0.8, 4, 5, 0.8))[0], "Marginal"),
        ("4 rounds: no verdict", verdict(facts_of(0.8, 4, 4, 0.8))[0], "No verdict"),
        ("a failed cmp blocks Go", verdict(facts_of(0.8, 9, 9, 0.8, identity_ok=False))[0], "Marginal"),
        ("a round after 8 h blocks Go", verdict(facts_of(0.8, 9, 9, 0.8, budget_ok=False))[0], "Marginal"),
        ("No-go", verdict(facts_of(1.02, 3, 9, 0.8))[0], "No-go"),
        ("No-go with 6 valid rounds", verdict(facts_of(1.02, 3, 9, 0.8, n_valid=6))[0], "No-go"),
        ("5 valid rounds: Marginal, not No-go", verdict(facts_of(1.02, 3, 9, 0.8, n_valid=5))[0], "Marginal"),
        ("No-go reads the valid rounds' median", verdict(facts_of(1.02, 3, 9, 0.8, median_valid=0.9))[0], "Marginal"),
        ("No spare capacity", verdict(facts_of(1.02, 3, 9, 0.9))[0], "No spare capacity"),
        ("5 valid rounds: Marginal, not No spare capacity", verdict(facts_of(1.02, 3, 9, 0.9, n_valid=5))[0],
         "Marginal"),
        ("No valid round: Marginal", verdict(facts_of(1.02, 3, 9, None, n_valid=0, median_valid=None))[0], "Marginal"),
        ("fewer valid rounds do not block Go", verdict(facts_of(0.8, 9, 9, 0.8, n_valid=2))[0], "Go"),
        ("No spare capacity, prediction over 0.87 with a Go-sized median", verdict(facts_of(0.9, 7, 9, 0.9))[0],
         "No spare capacity"),
        ("a round with a one-box error of 10% is valid", sim_valid(fixture_round(1, 900.0, 700.0, 600.0, 0.10)), True),
        ("a round with a one-box error of 14% is not", sim_valid(fixture_round(1, 900.0, 700.0, 600.0, 0.14)), False),
        ("a round without a check is not valid", sim_valid({"arms": {}}), False),
        ("summary counts valid rounds among those with builds ok",
         summarise([fixture_round(k, 900.0, 700.0, 600.0, 0.0 if k < 4 else 0.2) for k in range(1, 7)])["facts"]["n_valid"],
         3),
        ("the median prediction is over the valid rounds",
         summarise([{**fixture_round(1, 900.0, 700.0, 600.0), "prediction": {"worker_alone_s": 700.0, "ratio_one": 0.7}},
                    {**fixture_round(2, 900.0, 700.0, 600.0, 0.3),
                     "prediction": {"worker_alone_s": 700.0, "ratio_one": 0.95}}])["facts"]["median_pred_one"], 0.7),
        ("Marginal", verdict(facts_of(0.9, 7, 9, 0.8))[0], "Marginal"),
        ("budget kept", budget_kept([{"started_s": BUDGET_S - 1}]), True),
        ("budget broken", budget_kept([{"started_s": BUDGET_S}]), False),
        ("split reading, equal", split_reading(1.0).split(".")[0], "Equal speed"),
        ("split reading, edge 0.95 continues", split_reading(0.95).split(".")[0], "Pooling beats job placement"),
        ("split reading, edge 1.05 is equal", split_reading(1.05).split(".")[0], "Equal speed"),
        ("split reading, above 1.05 is jobsched", split_reading(1.06).split(".")[0], "Job placement through jobsched is the better tool for build throughput"),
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
    if len(argv) != 2 or not argv[1].isdigit():
        sys.stderr.write(__doc__)
        return 2
    print(render(argv[0], int(argv[1])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
