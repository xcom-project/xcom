"""Hand-worked cases for bench/m10_window_plan.py and the series judge in bench/m10_report.py.
Run: python3 -I bench/m10_window_plan_test.py"""
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import m10_boxes as boxes
import m10_report as rep
import m10_window_plan as plan

DATA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "m10")


def verdict(win, group, workload, k, valid, finished, seconds=100):
    """Leave the files a finished round leaves: its .done and a verdict for each series of the group."""
    d = f"{win}/{group}/{workload}"
    os.makedirs(d, exist_ok=True)
    open(f"{d}/r{k}.done", "w").write("done\n")
    series = plan.groups(set())[group]
    def one(s):
        arms = {f"one-{m}": 100.0 for m in rep.SERIES[s]["members"]}
        return {"valid": valid, "why": [] if valid else ["x"], "ratio": 0.7, "placed_share": 0.6, "placed_per_worker": {},
                "makespan_s": {**arms, s: 70.0}}
    json.dump({"round": k, "series": {s: one(s) for s in series}, "valid_any": valid, "finished": finished, "seconds": seconds},
              open(f"{d}/r{k}.verdict", "w"))


def new_window():
    win = tempfile.mkdtemp()
    json.dump({"groups": plan.groups(set())}, open(f"{win}/plan.json", "w"))
    return win


def fill(win, group, workload, count, start=0):
    for k in range(1, count + 1):
        verdict(win, group, workload, k, True, start + k)


def head(out):
    """The scheduler's answer without the solo and slow arm lists."""
    return " ".join(out.split()[:5]) if out.startswith("RUN") else out


class Next(unittest.TestCase):
    def test_first_round_is_the_first_group_of_the_sweep(self):
        self.assertEqual(head(plan.next_round(DATA, new_window(), 0, 10 ** 6)), "RUN g112 sweep 1 pool2")

    def test_the_group_with_fewest_valid_rounds_goes_next_in_the_curves_order(self):
        win = new_window()
        verdict(win, "g112", "sweep", 1, True, 1)
        self.assertEqual(head(plan.next_round(DATA, win, 2, 10 ** 6)), "RUN g240 sweep 1 pool3")

    def test_the_sweeps_curve_is_levelled_before_gamesim_gets_a_round(self):
        win = new_window()
        for group in plan.groups(set()):
            fill(win, group, "sweep", 8)
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertEqual(head(out), "RUN g112 sweep 9 pool2")

    def test_gamesim_runs_when_the_sweep_has_its_valid_rounds(self):
        win = new_window()
        for group in plan.groups(set()):
            fill(win, group, "sweep", plan.TARGET_VALID)
        self.assertEqual(head(plan.next_round(DATA, win, 10 ** 4, 10 ** 6)), "RUN g112 gamesim 1 pool2")

    def test_the_contrast_group_runs_its_pool_and_its_control_in_one_round(self):
        win = new_window()
        for group in ("g112", "g240", "g272", "g288"):
            verdict(win, group, "sweep", 1, True, 1)
        self.assertEqual(head(plan.next_round(DATA, win, 10 ** 4, 10 ** 6)), "RUN g128 sweep 1 pool3t,pool2x")

    def test_three_invalid_rounds_in_a_row_end_a_workload_and_not_the_other(self):
        win = new_window()
        for k, group in enumerate(("g112", "g240", "g112"), 1):
            verdict(win, group, "gamesim", k, False, k)
        for group in plan.groups(set()):
            fill(win, group, "sweep", 2, start=100)
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertTrue(out.startswith("RUN") and " sweep " in out, out)
        for group in plan.groups(set()):
            fill(win, group, "sweep", plan.TARGET_VALID, start=200)
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertTrue(out.startswith("STOP") and "gamesim: 3 invalid rounds in a row" in out, out)

    def test_a_valid_round_between_resets_the_streak(self):
        win = new_window()
        verdict(win, "g112", "gamesim", 1, False, 1)
        verdict(win, "g112", "gamesim", 2, False, 2)
        verdict(win, "g240", "gamesim", 1, True, 3)
        verdict(win, "g112", "gamesim", 3, False, 4)
        self.assertEqual(plan.trailing_invalid(plan.read_state(win, json.load(open(f"{win}/plan.json"))), "gamesim"), 1)

    def test_no_round_that_would_not_finish_before_the_stop(self):
        out = plan.next_round(DATA, new_window(), 0, 60)
        self.assertTrue(out.startswith("STOP"), out)

    def test_a_cheaper_group_still_runs_when_the_one_with_fewest_rounds_does_not_fit(self):
        # pool5's sweep round needs about 457 s * 1.15; with 300 s left only the cheaper groups fit.
        win = new_window()
        for group in ("g112", "g240", "g272"):
            verdict(win, group, "sweep", 1, True, 1)
        self.assertEqual(head(plan.next_round(DATA, win, 0, 300)), "RUN g128 sweep 1 pool3t,pool2x")

    def test_a_group_that_is_invalid_three_rounds_in_a_row_stops_while_the_others_go_on(self):
        # A noisy box invalidates every pool it is in; valid rounds of other groups between them must not hide it.
        win = new_window()
        for k in (1, 2, 3):
            verdict(win, "g272", "sweep", k, False, 10 * k)
            verdict(win, "g112", "sweep", k, True, 10 * k + 1)
        state = plan.read_state(win, json.load(open(f"{win}/plan.json")))
        self.assertEqual(plan.trailing_invalid(state, "sweep"), 0)
        out = plan.choose(DATA, state, 10 ** 4, 10 ** 6)
        self.assertEqual(head(out), "RUN g240 sweep 1 pool3")
        for group in ("g240", "g288", "g128", "g256"):
            fill(win, group, "sweep", 3, start=100)
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertEqual(head(out), "RUN g112 sweep 4 pool2")
        self.assertNotIn("g272 sweep", out)

    def test_a_control_does_not_run_without_the_pool_it_controls(self):
        allowed = plan.ceiling_allows
        plan.ceiling_allows = lambda data, series, workload: series != "pool3t"
        try:
            self.assertEqual(plan.runnable_series(DATA, ["pool3t", "pool2x"], "sweep"), [])
        finally:
            plan.ceiling_allows = allowed


class Table(unittest.TestCase):
    def test_n_is_four_times_the_threads_and_a_control_shares_its_pools_n(self):
        for name, spec in rep.SERIES.items():
            if "n_as" in spec:
                continue
            self.assertEqual(spec["n"], 4 * sum(rep.SLOTS[m] for m in spec["members"]), name)
        self.assertEqual({s: rep.SERIES[s]["n"] for s in rep.SERIES},
                         {"pool2": 112, "pool3": 240, "pool4": 272, "pool5": 288, "pool3t": 128, "pool2x": 128, "pool4b": 256})

    def test_the_curve_adds_one_box_at_a_time_in_a_fixed_order(self):
        curve = [rep.SERIES[s]["members"] for s in ("pool2", "pool3", "pool4", "pool5")]
        self.assertEqual([m[-1] for m in curve[1:]], ["workstation-c", "laptop-d", "laptop-e"])
        for smaller, larger in zip(curve, curve[1:]):
            self.assertEqual(larger[:-1], smaller)

    def test_every_box_has_its_threads_and_a_root_for_the_shell(self):
        self.assertEqual(set(boxes.BOXES), set(rep.SLOTS))
        shell = boxes.shell()
        for name, row in boxes.BOXES.items():
            self.assertIn(f"{name}) echo {row['threads']} ;;", shell)
            self.assertIn(f"{name}) echo {row['root']} ;;", shell)

    def test_all_groups_with_every_box(self):
        self.assertEqual(plan.groups(set()), {"g112": ["pool2"], "g240": ["pool3"], "g272": ["pool4"],
                                              "g288": ["pool5"], "g128": ["pool3t", "pool2x"],
                                              "g256": ["pool4b"]})

    def test_pool4b_is_pool3_and_the_fifth_box_for_a_night_without_the_fourth(self):
        self.assertEqual(rep.SERIES["pool4b"]["members"], ["workstation-a", "workstation-b", "workstation-c", "laptop-e"])

    def test_dropping_the_fifth_box_removes_pool5_pool4b_and_the_contrast_and_keeps_the_rest(self):
        self.assertEqual(plan.groups({"laptop-e"}), {"g112": ["pool2"], "g240": ["pool3"], "g272": ["pool4"]})

    def test_dropping_the_fourth_box_removes_pool4_and_pool5_and_keeps_the_contrast_and_pool4b(self):
        self.assertEqual(plan.groups({"laptop-d"}), {"g112": ["pool2"], "g240": ["pool3"], "g128": ["pool3t", "pool2x"],
                                                     "g256": ["pool4b"]})

    def test_dropping_workstation_c_removes_every_pool_with_it_pool4b_too(self):
        self.assertEqual(plan.groups({"workstation-c"}), {"g112": ["pool2"], "g128": ["pool3t", "pool2x"]})

    def test_with_only_home_and_workstation_b_left_only_pool2_runs(self):
        self.assertEqual(plan.groups({"workstation-c", "laptop-d", "laptop-e"}), {"g112": ["pool2"]})


class Estimate(unittest.TestCase):
    def test_the_estimate_is_close_to_the_measured_rounds_of_2026_11_17(self):
        # Measured medians of 9 rounds each (bench/data/m10/window-20261117): sweep pool2 at N=144 82 s,
        # sweep pool3h (workstation-a, workstation-b, workstation-c) at N=240 105 s, gamesim 97 s and 119 s.
        rep.SERIES["old2"] = {"members": ["workstation-a", "workstation-b"], "n": 144}
        rep.SERIES["old3h"] = {"members": ["workstation-a", "workstation-b", "workstation-c"], "n": 240}
        try:
            for workload, series, measured in (("sweep", "old2", 82), ("sweep", "old3h", 105),
                                               ("gamesim", "old2", 97), ("gamesim", "old3h", 119)):
                est = plan.round_estimate(DATA, workload, [series])["round_s"]
                self.assertTrue(0.95 * measured <= est <= 1.25 * measured, (workload, series, est, measured))
        finally:
            del rep.SERIES["old2"], rep.SERIES["old3h"]

    def test_the_sweeps_curve_reaches_the_minimum_for_a_decision_in_the_window(self):
        state, _ = plan.simulate(DATA, set(), 122 * 60)
        sweep = {g: min(st["valid"].values()) for (g, w), st in state.items() if w == "sweep"}
        self.assertTrue(all(c >= rep.MIN_VALID for c in sweep.values()), sweep)

    def test_a_dropped_box_leaves_its_series_out_of_the_estimate(self):
        text = plan.estimate_text(DATA, {"laptop-e"}, 122 * 60)
        self.assertNotIn("pool5", text)
        self.assertIn("pool4", text)


def arm(box, series_n, **kw):
    base = {"label": "x", "box": box, "workload": "sweep", "n": series_n, "p": 1, "t0": 100.0, "t1": 120.0,
            "makespan_s": 20.0, "exit": 0, "units": series_n, "digest": "d", "foreign_cpu_s": 0.0}
    base.update(kw)
    return base


class Judge(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.rates = {b: 0.0 for b in rep.SLOTS}

    def write(self, name, obj):
        with open(f"{self.dir}/r1.{name}", "w") as f:
            f.write(obj if isinstance(obj, str) else json.dumps(obj))

    def round(self, **over):
        n = rep.SERIES["pool2"]["n"]
        for m in ("workstation-a", "workstation-b"):
            self.write(f"one-{m}.json", arm(m, n, makespan_s=40.0 if m == "workstation-a" else 25.0))
        self.write("pool2.json", arm("workstation-a", n, **over))
        rows = [{"placement": "remote" if i < 80 else "home", "worker": "workstation-b" if i < 80 else None,
                 "worker_run_us": 2_000_000} for i in range(n)]
        self.write("pool2.xcom.jsonl", "\n".join(json.dumps(r) for r in rows) + "\n")
        samples = [{"t": 99.0 + i, "busy_ticks": i * 800} for i in range(25)]
        self.write("pool2.workstation-b.samples", "\n".join(json.dumps(r) for r in samples) + "\n")
        return rep.judge_series(f"{self.dir}/r1", "pool2", self.rates)

    def test_a_clean_round_is_valid_and_ratio_is_against_the_best_one_box(self):
        r = self.round(makespan_s=17.5)
        self.assertTrue(r["valid"], r["why"])
        self.assertAlmostEqual(r["ratio"], 17.5 / 25.0)

    def test_digest_mismatch_is_invalid(self):
        r = self.round(digest="other")
        self.assertFalse(r["valid"])
        self.assertTrue(any("digests differ" in w for w in r["why"]))

    def test_missing_units_are_invalid(self):
        r = self.round(units=100)
        self.assertTrue(any("100 of 112" in w for w in r["why"]))

    def test_foreign_cpu_over_three_percent_is_invalid(self):
        r = self.round(foreign_cpu_s=0.05 * 12 * 20.0)
        self.assertTrue(any("pool2@workstation-a" in w for w in r["why"]), r["why"])

    def test_foreign_cpu_over_three_percent_but_under_half_a_core_is_valid(self):
        # 4% of workstation-a's 12 threads is 0.48 cores: the floor of 0.5 cores holds it, as a small box's 3% is noise.
        r = self.round(foreign_cpu_s=0.04 * 12 * 20.0)
        self.assertTrue(r["valid"], r["why"])

    def test_foreign_cpu_over_half_a_core_and_three_percent_is_invalid_and_says_cores(self):
        r = self.round(foreign_cpu_s=0.55 * 20.0)
        self.assertTrue(any("pool2@workstation-a" in w and "0.55 cores" in w for w in r["why"]), r["why"])

    def test_a_missing_arm_is_invalid_and_named(self):
        os.remove(f"{self.dir}/r1.pool2.json") if os.path.exists(f"{self.dir}/r1.pool2.json") else None
        r = rep.judge_series(f"{self.dir}/r1", "pool2", self.rates)
        self.assertFalse(r["valid"])
        self.assertIn("arm did not run", r["why"][0])

    def test_a_round_that_did_not_run_is_invalid_for_every_series(self):
        open(f"{self.dir}/r1.done", "w").write("skipped busy-workstation-a\n")
        out = rep.judge_round(self.dir, 1, ["pool2", "pool3"], self.rates)
        self.assertFalse(out["valid_any"])
        self.assertEqual(set(out["series"]), {"pool2", "pool3"})

    def test_the_judge_command_the_window_runs_writes_a_verdict(self):
        self.round(makespan_s=17.5)
        open(f"{self.dir}/r1.done", "w").write("done\n")
        os.makedirs(f"{self.dir}/gate")
        argv = [self.dir, f"{self.dir}/gate", "1", "pool2", "--write", "--finished", "123.5", "--seconds", "77"]
        rep.judge_main(argv)
        v = json.load(open(f"{self.dir}/r1.verdict"))
        self.assertEqual((v["finished"], v["seconds"], v["valid_any"]), (123.5, 77.0, True))


def write_gate(data, box, workload, shares, makespan=20.0):
    """One gate repeat per entry of shares: foreign CPU as a share of the box's capacity (idle rate 0)."""
    os.makedirs(f"{data}/gate", exist_ok=True)
    for k, share in enumerate(shares, 1):
        run = {"makespan_s": makespan, "foreign_cpu_s": share * rep.SLOTS[box] * makespan}
        json.dump(run, open(f"{data}/gate/{box}.{workload}.r{k}.json", "w"))
        open(f"{data}/gate/{box}.{workload}.r{k}.times", "w").write("".join(f"{i} {k}.0\n" for i in range(4)))


class GateRule(unittest.TestCase):
    """The plan's Gate 2: the replay uses the first repeat with no foreign load."""

    def setUp(self):
        self.data = tempfile.mkdtemp()
        self.rates = {b: 0.0 for b in rep.SLOTS}

    def gate(self, shares):
        write_gate(self.data, "workstation-b", "sweep", shares)
        return rep.gate_boxes(self.data, "sweep", self.rates)["workstation-b"]

    def test_the_first_repeat_under_the_foreign_share_is_taken_not_the_least_loaded(self):
        box = self.gate([0.034, 0.010, -0.005])
        self.assertEqual(box["_meta"]["repeat"], 2)
        self.assertFalse(box["_meta"]["loaded"])

    def test_a_repeat_over_three_percent_but_under_half_a_core_is_clean(self):
        # workstation-b has 16 threads: 3.1% is 0.496 cores.
        box = self.gate([0.031, 0.010, -0.005])
        self.assertEqual(box["_meta"]["repeat"], 1)
        self.assertFalse(box["_meta"]["loaded"])

    def test_with_no_clean_repeat_the_least_loaded_is_taken_and_flagged(self):
        box = self.gate([0.136, 0.046, 0.110])
        self.assertEqual(box["_meta"]["repeat"], 2)
        self.assertTrue(box["_meta"]["loaded"])

    def test_the_report_carries_the_flag_into_the_gate_run_of_each_box(self):
        write_gate(self.data, "workstation-b", "sweep", [0.136, 0.046, 0.110])
        run = rep.gate_ceilings(self.data, "sweep", self.rates)["per_box"]["workstation-b"]["gate_run"]
        self.assertTrue(run["loaded"])

    def test_the_first_boxs_gamesim_gate_of_2026_11_15_has_no_clean_repeat(self):
        meta = rep.gate_boxes(DATA, "gamesim", rep.idle_rates(DATA))["workstation-a"]["_meta"]
        self.assertEqual((meta["repeat"], meta["loaded"]), (2, True))


class ReportSection(unittest.TestCase):
    def window_with_sweep_only(self):
        win = new_window()
        for group in plan.groups(set()):
            fill(win, group, "sweep", 2)
        json.dump({"date": "2026-11-18", "groups": plan.groups(set()), "intro": "x"}, open(f"{win}/plan.json", "w"))
        return win

    def test_a_workload_that_never_ran_is_a_row_of_none_not_a_crash(self):
        text = rep.window_markdown(DATA, self.window_with_sweep_only())
        self.assertIn("| gamesim | pool5 (workstation-a+workstation-b+workstation-c+laptop-d+laptop-e) | N=288 | 0 of 0 | none |", text)

    def test_the_section_opens_with_its_own_dated_marker(self):
        self.assertTrue(rep.window_markdown(DATA, self.window_with_sweep_only()).startswith("<!-- m10-window 2026-11-18 -->"))

    def test_the_contrast_is_the_pool_over_its_control_in_the_same_rounds(self):
        win = new_window()
        for k in (1, 2):
            verdict(win, "g128", "sweep", k, True, k)
        for k in (1, 2):
            path = f"{win}/g128/sweep/r{k}.verdict"
            v = json.load(open(path))
            v["series"]["pool3t"]["makespan_s"]["pool3t"] = 60.0
            v["series"]["pool2x"]["makespan_s"]["pool2x"] = 80.0
            json.dump(v, open(path, "w"))
        json.dump({"date": "d", "groups": {"g128": ["pool3t", "pool2x"]}, "intro": "x"}, open(f"{win}/plan.json", "w"))
        row = [r for r in rep.contrast_rows(win, json.load(open(f"{win}/plan.json"))) if r.startswith("| sweep")][0]
        self.assertIn("| 2 | 0.750 |", row)


class Skipping(unittest.TestCase):
    """Plan amendment 7: a box whose gate replay is over twice the best member's skips its solo arm, except in
    round 1 and every third round after it, which also measure that it is still that slow."""

    def test_the_slow_boxes_of_pool5_are_the_ones_over_twice_the_best_gate_replay(self):
        series = ["pool5"]
        solo = plan.gate_solo_s(DATA, "sweep", series)
        best = min(solo.values())
        slow = plan.slow_boxes(DATA, "sweep", series)
        self.assertEqual(slow, ["workstation-a", "laptop-d", "laptop-e"])
        self.assertTrue(all(solo[m] > 2 * best for m in slow))
        self.assertTrue(all(solo[m] <= 2 * best for m in solo if m not in slow))

    def test_a_group_whose_members_are_all_within_twice_of_the_best_skips_nothing(self):
        self.assertEqual(plan.slow_boxes(DATA, "sweep", ["pool2"]), [])

    def test_round_one_and_every_third_round_after_it_run_every_solo_arm(self):
        members = ["workstation-a", "workstation-b", "workstation-c", "laptop-d", "laptop-e"]
        for k in (1, 4, 7, 10):
            self.assertEqual(plan.solo_boxes(DATA, "sweep", ["pool5"], k, False), members)
        for k in (2, 3, 5, 6):
            self.assertEqual(plan.solo_boxes(DATA, "sweep", ["pool5"], k, False), ["workstation-b", "workstation-c"])

    def test_once_the_premise_has_failed_every_round_runs_every_solo_arm(self):
        self.assertEqual(len(plan.solo_boxes(DATA, "sweep", ["pool5"], 2, True)), 5)

    def test_the_next_round_names_the_solo_arms_and_the_slow_boxes(self):
        win = new_window()
        for group in ("g112", "g240", "g272", "g128", "g256"):
            fill(win, group, "sweep", 5)
        fill(win, "g288", "sweep", 1)
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertEqual(out, "RUN g288 sweep 2 pool5 workstation-b,workstation-c workstation-a,laptop-d,laptop-e")

    def test_a_failed_premise_in_a_verdict_turns_the_skipping_off_for_that_group(self):
        win = new_window()
        for group in ("g112", "g240", "g272", "g128", "g256"):
            fill(win, group, "sweep", 5)
        verdict(win, "g288", "sweep", 1, True, 1)
        path = f"{win}/g288/sweep/r1.verdict"
        v = json.load(open(path))
        v["premise_failed"] = ["laptop-d"]
        json.dump(v, open(path, "w"))
        out = plan.next_round(DATA, win, 10 ** 4, 10 ** 6)
        self.assertEqual(out, "RUN g288 sweep 2 pool5 workstation-a,workstation-b,workstation-c,laptop-d,laptop-e workstation-a,laptop-d,laptop-e")

    def test_a_skipping_round_is_estimated_far_under_a_full_one(self):
        full = plan.round_estimate(DATA, "sweep", ["pool5"])["round_s"]
        skip = plan.round_estimate(DATA, "sweep", ["pool5"], ["workstation-b", "workstation-c"])["round_s"]
        self.assertGreater(full, 3 * skip)

    def test_the_sweeps_curve_reaches_nine_valid_rounds_with_the_skipping(self):
        # Six groups need 140 min of rounds (measured by simulate); a window's 150 min leave 130. With laptop-d
        # out, pool4b stands in for pool4 and the four groups that remain reach nine in 122 min.
        for without, minutes in ((set(), 140), ({"laptop-d"}, 122)):
            state, _ = plan.simulate(DATA, without, minutes * 60)
            sweep = {g: min(st["valid"].values()) for (g, w), st in state.items() if w == "sweep"}
            self.assertEqual(set(sweep.values()), {plan.TARGET_VALID}, (without, minutes, sweep))


class SkippedArms(unittest.TestCase):
    """The judge with a round that skipped a solo arm (rK.arms from bench/m10_round.sh)."""

    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.rates = {b: 0.0 for b in rep.SLOTS}

    def write(self, name, obj):
        with open(f"{self.dir}/r1.{name}", "w") as f:
            f.write(obj if isinstance(obj, str) else json.dumps(obj))

    def round(self, workstation_b_s, workstation_a_s=None):
        """pool2 at N=112 where workstation-a is called slow. With workstation_a_s its arm ran too (a full round)."""
        n = rep.SERIES["pool2"]["n"]
        solo = ["workstation-b"] + (["workstation-a"] if workstation_a_s else [])
        self.write("arms", {"solo": solo, "slow": ["workstation-a"]})
        self.write("one-workstation-b.json", arm("workstation-b", n, makespan_s=workstation_b_s))
        if workstation_a_s:
            self.write("one-workstation-a.json", arm("workstation-a", n, makespan_s=workstation_a_s))
        self.write("pool2.json", arm("workstation-a", n, makespan_s=workstation_b_s * 0.7))
        rows = [{"placement": "remote" if i < 80 else "home", "worker": "workstation-b" if i < 80 else None,
                 "worker_run_us": 2_000_000} for i in range(n)]
        self.write("pool2.xcom.jsonl", "\n".join(json.dumps(r) for r in rows) + "\n")
        self.write("pool2.workstation-b.samples", "\n".join(json.dumps({"t": 99.0 + i, "busy_ticks": i * 800}) for i in range(25)) + "\n")
        open(f"{self.dir}/r1.done", "w").write("done\n")
        return rep.judge_round(self.dir, 1, ["pool2"], self.rates)

    def test_a_round_without_the_slow_solo_arm_is_valid_and_the_ratio_is_against_the_best_arm_that_ran(self):
        out = self.round(25.0)
        r = out["series"]["pool2"]
        self.assertTrue(r["valid"], r["why"])
        self.assertEqual((r["skipped"], r["premise_failed"], out["full"]), (["workstation-a"], [], False))
        self.assertAlmostEqual(r["ratio"], 0.7)

    def test_a_full_round_in_which_the_slow_box_is_over_twice_the_best_passes_the_check(self):
        out = self.round(20.0, workstation_a_s=45.0)
        self.assertEqual((out["premise_failed"], out["full"]), ([], True))

    def test_a_full_round_in_which_the_slow_box_is_not_twice_as_slow_fails_the_check_and_stays_valid(self):
        out = self.round(20.0, workstation_a_s=39.0)
        self.assertEqual(out["premise_failed"], ["workstation-a"])
        self.assertTrue(out["series"]["pool2"]["valid"])

    def test_a_skipping_round_makes_no_round_replay_because_it_has_no_arm_to_scale_by(self):
        out = self.round(25.0)
        boxes = rep.gate_boxes(DATA, "sweep", rep.idle_rates(DATA))
        self.assertEqual(rep.round_replays(boxes, "pool2", [out["series"]["pool2"]]), [])


class Sources(unittest.TestCase):
    """open_masters and check_admission must not reach a box the window has left out."""

    WORKERS = {
        "workers": [{"name": n, "login": "u", "addresses": [f"10.0.0.{i}"], "host_key": f"ssh-ed25519 K{i}"}
                    for i, n in enumerate(("workstation-b", "workstation-c", "laptop-e"), 1)],
        "pending": False,
    }

    def write(self, without):
        import contextlib
        import io
        out = tempfile.mkdtemp()
        printed = io.StringIO()
        stdin, sys.stdin = sys.stdin, io.StringIO(json.dumps(self.WORKERS))
        try:
            with contextlib.redirect_stdout(printed):
                plan.write_sources(out, without)
        finally:
            sys.stdin = stdin
        return out, printed.getvalue()

    def names(self, out, file):
        return [w["name"] for w in json.load(open(f"{out}/{file}.json"))["workers"]]

    def test_a_dropped_box_is_not_in_the_admission_source_or_given_a_master(self):
        out, printed = self.write({"workstation-c"})
        self.assertEqual(self.names(out, "workers-all"), ["workstation-b", "laptop-e"])
        self.assertNotIn("workstation-c", printed)
        self.assertFalse(os.path.exists(f"{out}/workers-only-workstation-c.json"))
        self.assertEqual(self.names(out, "workers-pool3t"), ["workstation-b", "laptop-e"])

    def test_with_nothing_dropped_every_worker_is_listed(self):
        out, printed = self.write(set())
        self.assertEqual(self.names(out, "workers-all"), ["workstation-b", "workstation-c", "laptop-e"])
        self.assertEqual(printed.count("open_master "), 3)

    def test_the_command_takes_the_dropped_boxes_as_without(self):
        import subprocess
        here = os.path.dirname(os.path.abspath(__file__))
        out = tempfile.mkdtemp()
        done = subprocess.run([sys.executable, "-I", f"{here}/m10_window_plan.py", "sources", out, "--without", "workstation-c,laptop-e"],
                              input=json.dumps(self.WORKERS), capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(self.names(out, "workers-all"), ["workstation-b"])


WINDOW_SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "m10_window.sh")


@unittest.skipUnless(sys.platform == "darwin" and os.path.exists(WINDOW_SCRIPT),
                     "m10_window.sh runs from mac-laptop, uses BSD date and is not in the public tree")
class DryRun(unittest.TestCase):
    """bench/m10_window.sh --dry-run end to end, with laptop-d left out: nothing is sent to a box."""

    @classmethod
    def setUpClass(cls):
        import subprocess
        here = os.path.dirname(os.path.abspath(__file__))
        env = {**os.environ, "M10_DAY": "2026-11-18", "M10_DRY_DROP": "laptop-d"}
        done = subprocess.run(["bash", f"{here}/m10_window.sh", "--dry-run"], env=env, capture_output=True, text=True, timeout=600)
        cls.code, cls.out, cls.err = done.returncode, done.stdout, done.stderr
        found = [l.split(" report written to ")[1] for l in cls.out.splitlines() if " report written to " in l]
        cls.report = found[0] if found else ""
        cls.win = os.path.dirname(cls.report)

    def test_it_finishes(self):
        self.assertEqual(self.code, 0, self.err[-600:])
        self.assertIn("finished with code 0", self.out)

    def test_the_window_has_an_id_of_its_own_beyond_the_day(self):
        marker = "<!-- m10-window 2026-11-18-0041 -->"
        self.assertIn(marker, open(self.report).read())
        self.assertIn("--owner xcom-m10-win-202611180041-workstation-a", self.out)
        self.assertNotIn("xcom-m10-win-20261118-", self.out)
        self.assertNotIn("<!-- m10-window 2026-11-18 -->", open(self.report).read())

    def test_a_dropped_box_is_not_admitted_and_has_no_master(self):
        names = [w["name"] for w in json.load(open(f"{self.win}/sources/workers-all.json"))["workers"]]
        self.assertNotIn("laptop-d", names)
        self.assertIn("laptop-e", names)

    def test_every_process_a_round_starts_on_a_box_runs_under_cpu_scope(self):
        lines = [l for l in self.out.splitlines()
                 if l.startswith("    + ssh ") and ("m10_payload.sh" in l or "m7_foreign_watch" in l)]
        self.assertTrue(lines, self.out[-800:])
        for line in lines:
            box = line.split("+ ssh ")[1].split(":")[0]
            self.assertIn(f"cpu-scope xcom-m10-win-202611180041-{box} -- ", line, line)


SOURCE_LIST = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "scripts", "xcom-cluster-source")


@unittest.skipUnless(os.path.exists(SOURCE_LIST), "the cluster source script is not in the public tree")
class SshTarget(unittest.TestCase):
    """laptop-e is reached over the LAN: the tailnet policy opens only :7620 to it, not :22 (the maintainer, 2026-11-17)."""

    def test_the_fifth_box_is_reached_at_the_lan_address_the_cluster_source_lists_first(self):
        import subprocess
        root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        env = {**os.environ, "XCOM_HOME_NAME": "workstation-a", "XCOM_HOME_ARCH": "x86_64"}
        out = subprocess.run([sys.executable, "-I", f"{root}/scripts/xcom-cluster-source"], env=env, capture_output=True, text=True)
        self.assertEqual(out.returncode, 0, out.stderr)
        fifth = [w for w in json.loads(out.stdout)["workers"] if w["name"] == "laptop-e"][0]
        self.assertEqual(boxes.BOXES["laptop-e"]["ssh"], f"{fifth['login']}@{fifth['addresses'][0]}")

    def test_the_shell_gives_the_box_its_ssh_target_and_the_others_their_name(self):
        shell = boxes.shell()
        self.assertIn("laptop-e) echo user@192.0.2.205 ;;", shell)
        self.assertNotIn("workstation-b) echo", shell.split("ssh_target_of")[1].split("\n")[0])

    def test_no_script_connects_to_a_box_by_the_bare_name(self):
        here = os.path.dirname(os.path.abspath(__file__))
        for name in ("m10_lib.sh", "m10_gate.sh", "m10_wait_quiet.sh", "m10_install.sh", "m10_seed.sh"):
            for line in open(f"{here}/{name}"):
                if "ssh " in line and not line.lstrip().startswith("#") and ("$box" in line or '"$b"' in line):
                    self.assertIn("ssh_target_of", line, f"{name}: {line.strip()}")


if __name__ == "__main__":
    unittest.main()
