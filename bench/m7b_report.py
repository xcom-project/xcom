"""The M7b report from the rounds bench/m7b_decide.sh kept.

usage: python3 -I m7b_report.py ROUNDS_DIR PLANNED_ROUNDS   markdown on stdout
       python3 -I m7b_report.py --self-test

Reads ROUNDS_DIR/round-N.json for N = 1..PLANNED_ROUNDS, written by
bench/m7_decide.sh, and applies the design's M7b verdict table
(the prototype design, Decision) with its row names verbatim:

  Pool beats job placement   median ratio_split 0.95 or less, at least 8 of 9 rounds below 1.0
  Equal                      median ratio_split from 0.95 to 1.05
  Job placement is better    median ratio_split above 1.05
  Regression                 median ratio_one above 0.87. Revert v2

A Regression is the verdict whenever it holds, and the ratio_split reading is
printed beside it. A median ratio_split of 0.95 or less with fewer than 8 of 9
rounds below 1.0 fits no row; the report says so and names no row.

A round counts when every build of all three arms exited 0 (bench/m7_decide_report.py).
ratio_one is T_pool / T_one with T_one the measured one-box run on workstation-a:
bench/m7b_model.py gives no workstation-b-alone prediction (its `worker_alone_s` is
workstation-a). The timed rounds ran with a warm unit
history: bench/m7b_decide.sh records the history file's size before round 1 in
ROUNDS_DIR/history-at-start.json and this report prints it.
"""
import datetime
import json
import os
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m7_decide_report as base  # noqa: E402

REGRESSION_ABOVE = 0.87
BEATS_AT_MOST = 0.95
EQUAL_AT_MOST = 1.05
BELOW_ONE_FRACTION = 8 / 9
DESIGN_ROUNDS = 9


def enough_below_one(below, n):
    """At least 8 of 9 rounds below 1.0, scaled to n rounds when fewer finished."""
    return n > 0 and below >= BELOW_ONE_FRACTION * n - 1e-9


def split_row(median_split, below, n):
    """The ratio_split row, or None with the reason no row fits."""
    if median_split is None:
        return None, "no round with every build ok"
    if median_split <= BEATS_AT_MOST:
        if enough_below_one(below, n):
            return "Pool beats job placement", f"median ratio_split {median_split:.3f}, {below} of {n} rounds below 1.0"
        return None, (f"median ratio_split {median_split:.3f} is 0.95 or less but only {below} of {n} rounds are "
                      f"below 1.0 (the row needs 8 of 9)")
    if median_split <= EQUAL_AT_MOST:
        return "Equal", f"median ratio_split {median_split:.3f}"
    return "Job placement is better", f"median ratio_split {median_split:.3f}"


def verdict(facts):
    """facts: median_ratio_one, median_ratio_split, below_split, n."""
    if facts["n"] == 0:
        return "No verdict", "no round has every build ok", None
    row, why = split_row(facts["median_ratio_split"], facts["below_split"], facts["n"])
    if facts["median_ratio_one"] > REGRESSION_ABOVE:
        return ("Regression", f"median ratio_one {facts['median_ratio_one']:.3f} is above {REGRESSION_ABOVE}. Revert v2",
                f"{row}: {why}" if row else why)
    return (row or "No row", why, None)


def summarise(rounds):
    ok = [r for r in rounds if base.round_ok(r)]
    one = [base.ratio_one(r) for r in ok]
    spl = [r["arms"]["pool"]["makespan_s"] / r["arms"]["split"]["makespan_s"] for r in ok]
    facts = {"n": len(ok), "median_ratio_one": base.median_or_none(one),
             "median_ratio_split": base.median_or_none(spl), "below_split": sum(x < 1.0 for x in spl),
             "below_one": sum(x < 1.0 for x in one)}
    return {"rounds": rounds, "ok": ok, "ratio_one": one, "ratio_split": spl, "facts": facts,
            "tail": {a: base.second_worst([r["arms"][a]["makespan_s"] for r in ok]) for a in base.ARMS},
            "identity_ok": bool(rounds) and all(base.identity_ok(r["arms"]["pool"]) for r in rounds)}


def section_verdict(s, planned):
    f = s["facts"]
    name, why, also = verdict(f)
    lines = ["## Verdict\n", f"**{name}**: {why}.\n"]
    if also:
        lines.append(f"The `ratio_split` row, for the record: {also}.\n")
    if any(r.get("fixture") for r in s["rounds"]):
        lines.append("**Fixture data, not measured.** These rounds exercise the report only.\n")
    if f["n"] != DESIGN_ROUNDS or planned != DESIGN_ROUNDS:
        lines.append(f"Provisional: the design fixes {DESIGN_ROUNDS} rounds; this report has {f['n']} with every "
                     f"build ok, of {planned} planned.\n")
    if not s["identity_ok"]:
        lines.append("**A pool cmp failed in some round.** The pool's output is not the plain build's; see Identity.\n")
    return lines


def section_history(rounds_dir):
    path = os.path.join(rounds_dir, "history-at-start.json")
    if not os.path.exists(path):
        return ["## Unit history\n", "**No record of the unit history before round 1** "
                f"(`{path}` is missing); do not read this run as warm.\n"]
    h = json.load(open(path))
    return ["## Unit history\n",
            f"Timed rounds ran with a warm unit history: `{h['path']}` held {h['units']} units "
            f"({h['bytes']} bytes) before round 1, from the untimed pool build of `bench/m7b_prep.sh` "
            f"({h.get('prep_units', 'unknown')} units then). Each pool run adds to it.\n"]


def section_ratios(s, rounds):
    f = s["facts"]
    fmt = base.fmt
    return ["## Ratios\n", "| Measure | Value |", "|---|---|",
            f"| Rounds finished, builds ok (all exit 0) | {len(rounds)}, {f['n']} |",
            f"| Median `ratio_split` (pool over split) | {fmt(f['median_ratio_split'])} |",
            f"| Rounds with `ratio_split` below 1.0 | {f['below_split']} of {f['n']} |",
            f"| Median `ratio_one` (pool over T_one, T_one the measured one-box run) | {fmt(f['median_ratio_one'])} |",
            f"| Rounds with `ratio_one` below 1.0 | {f['below_one']} of {f['n']} |", ""]


def render(rounds_dir, planned):
    rounds = base.load_rounds(rounds_dir, planned)
    s = summarise(rounds)
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    head = ["# M7b report\n",
            f"Generated by `bench/m7b_decide.sh` from `{rounds_dir}` at {now}. Do not edit; rerun the script.\n",
            "Workload: Workspace X, nextest and game-sim (`bench/m7b_work.py` says whether jobrunner is added); "
            "arms, rotation and cmp checks as M7. The split arm is the best division of whole builds under "
            "`bench/m7b_model.py`'s bound.\n"]
    body = (section_verdict(s, planned) + section_history(rounds_dir) + section_ratios(s, rounds)
            + base.section_tail(s) + base.section_foreign(rounds) + base.section_identity(rounds)
            + base.section_rounds(rounds))
    return "\n".join(head + body)


def fixture_round(n, one, split, pool):
    build = lambda: {"exit": 0, "wall_s": 1.0}
    arm = lambda makespan, **kw: {"makespan_s": makespan, "builds": {"p": build()}, **kw}
    return {"round": n, "order": "one,split,pool", "split": "p", "started_s": 600 * n,
            "arms": {"one": arm(one), "split": arm(split), "pool": arm(pool, cmp=[{"project": "p", "same": True}])},
            "prediction": {"worker_alone_s": float("inf")}}


def facts_of(one, split, below, n=9):
    return {"n": n, "median_ratio_one": one, "median_ratio_split": split, "below_split": below}


def self_test():
    rounds = [fixture_round(k, 1000.0, 800.0, 760.0) for k in range(1, 10)]
    s = summarise(rounds)
    cases = [
        ("pool beats job placement", verdict(facts_of(0.7, 0.93, 9))[0], "Pool beats job placement"),
        ("8 of 9 below 1.0 is enough", verdict(facts_of(0.7, 0.93, 8))[0], "Pool beats job placement"),
        ("7 of 9 fits no row", verdict(facts_of(0.7, 0.93, 7))[0], "No row"),
        ("0.95 itself beats", verdict(facts_of(0.7, 0.95, 9))[0], "Pool beats job placement"),
        ("0.96 is equal", verdict(facts_of(0.7, 0.96, 5))[0], "Equal"),
        ("1.05 is equal", verdict(facts_of(0.7, 1.05, 3))[0], "Equal"),
        ("1.06 is job placement", verdict(facts_of(0.7, 1.06, 2))[0], "Job placement is better"),
        ("ratio_one above 0.87 is a regression", verdict(facts_of(0.88, 0.9, 9))[0], "Regression"),
        ("0.87 itself is not", verdict(facts_of(0.87, 0.9, 9))[0], "Pool beats job placement"),
        ("a regression names the split row too", verdict(facts_of(0.9, 1.1, 0))[2], "Job placement is better: median ratio_split 1.100"),
        ("no good round, no verdict", verdict({"n": 0, "median_ratio_one": None, "median_ratio_split": None,
                                              "below_split": 0})[0], "No verdict"),
        ("8 of 9, scaled to 5 rounds needs 5", enough_below_one(4, 5), False),
        ("5 of 5 passes", enough_below_one(5, 5), True),
        ("fixture medians", (round(s["facts"]["median_ratio_split"], 3), round(s["facts"]["median_ratio_one"], 3)), (0.95, 0.76)),
        ("T_one with no workstation-b-alone term is the one-box run", base.t_one(rounds[0]), 1000.0),
        ("a failed build drops the round", summarise([{**rounds[0], "arms": {**rounds[0]["arms"], "one": {
            "makespan_s": 1.0, "builds": {"p": {"exit": 1}}}}}])["facts"]["n"], 0),
        ("the fixture report names the rows", "**Pool beats job placement**" in "\n".join(section_verdict(s, 9)), True),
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
