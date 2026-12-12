"""Tests for bench/m7_ps.py, the processor-sharing core, and for the profile
loader and round-1 gate of bench/m7_sim.py.

usage: python3 -I bench/m7_ps_test.py        (or bench/m7_sim.py --self-test)
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import m7_ps as ps  # noqa: E402
from m7_ps import Unit, Workload  # noqa: E402


def toy(builds):
    """builds: lists of (CPU work, rmeta_frac, eligible, [full deps], [rmeta deps][, rustc[, demand]]),
    dependency indices local to the build. Demand defaults to 1 thread."""
    units, offset = [], 0
    for b, spec in enumerate(builds):
        for work, frac, eligible, full, rmeta, *rest in spec:
            units.append(Unit(build=b, name=f"b{b}u{len(units)}", work=work, rmeta_frac=frac,
                              eligible=eligible, rustc=rest[0] if rest else True,
                              demand=rest[1] if len(rest) > 1 else 1.0,
                              full_deps=[offset + d for d in full],
                              rmeta_deps=[offset + d for d in rmeta]))
        offset += len(spec)
    w = Workload(units, [{"name": f"b{b}", "units": len(s), "graph_matched": 0} for b, s in enumerate(builds)])
    ps.set_priorities(w.units)
    return w


SIX = (6.0, 1.0, True, [], [])
# Home 2 threads (1 slot under xcom), capacity 2; worker 1 thread, capacity 1,
# speed 1; no fixed cost, slope 0.2 (a placed unit runs at 1 / 1.2), tau 1.2 for
# the ceiling only, short rule off.
BASE = ps.Params(home_nproc=2, home_capacity=2.0, worker_nproc=1, worker_capacity=1.0, sigma=1.0,
                 c=0.0, slope=0.2, tau=1.2, short_rule="off")


def with_(**kw):
    return ps.Params(**{**BASE.__dict__, **kw})


def home(units, **kw):
    return ps.one_box(ps.Case(toy(units), with_(**kw)))


def wide(work, demand):
    """A unit with a demand: (work, rmeta_frac, eligible, full, rmeta, rustc, demand)."""
    return (work, 1.0, True, [], [], True, demand)


class Sharing(unittest.TestCase):
    """A box grants min(O, slots, total demand) threads, shared by demand."""

    def test_the_grant_is_the_least_of_three(self):
        self.assertEqual(ps.Box(4, 8.0, 1.0).grant(ps.Load(2.0)), 2.0)   # demand binds
        self.assertEqual(ps.Box(4, 1.5, 1.0).grant(ps.Load(3.0)), 1.5)   # O binds
        self.assertEqual(ps.Box(2, 8.0, 1.0).grant(ps.Load(3.0)), 2.0)   # slots bind

    def test_a_unit_that_holds_no_slot_adds_its_thread_to_the_cap(self):
        self.assertEqual(ps.Box(2, 8.0, 1.0).grant(ps.Load(3.0, 1)), 3.0)

    def test_a_lone_unit_runs_at_its_demand(self):
        # 6 CPU s at 2 threads: 3 s.
        self.assertAlmostEqual(home([[wide(6.0, 2.0)]], home_nproc=4, home_capacity=8.0), 3.0)

    def test_a_unit_with_demand_under_one_runs_slower_than_a_thread(self):
        self.assertAlmostEqual(home([[wide(3.0, 0.5)]]), 6.0)

    def test_capacity_binds_a_wide_unit(self):
        self.assertAlmostEqual(home([[wide(6.0, 4.0)]], home_nproc=4, home_capacity=2.0), 3.0)

    def test_slots_bind_a_wide_unit(self):
        self.assertAlmostEqual(home([[wide(6.0, 4.0)]], home_nproc=1, home_capacity=8.0), 6.0)

    def test_the_grant_is_shared_in_proportion_to_demand(self):
        # O = 2 for demands 3 and 1: rates 1.5 and 0.5, so 3 and 1 CPU s both end at t = 2.
        both = [[wide(3.0, 3.0), wide(1.0, 1.0)]]
        self.assertAlmostEqual(home(both, home_nproc=4, home_capacity=2.0), 2.0)

    def test_equal_demands_share_equally(self):
        self.assertAlmostEqual(home([[wide(3.0, 2.0), wide(3.0, 2.0)]], home_nproc=4, home_capacity=2.0), 3.0)

    def test_a_unit_ends_when_its_cpu_is_spent_and_the_rest_speed_up(self):
        # O = 1.5, demands 1 and 2: rates 0.5 and 1.0. The 2-CPU-s unit ends at
        # t = 4; the other has 2 CPU s left, alone at min(1.5, 2) = 1.5.
        pair = [[wide(2.0, 1.0), wide(6.0, 2.0)]]
        self.assertAlmostEqual(home(pair, home_nproc=4, home_capacity=1.5), 4.0 + 2.0 / 1.5)

    def test_a_build_script_run_loads_home_and_holds_no_slot(self):
        run = (6.0, 1.0, False, [], [], False)
        bin_ = (6.0, 1.0, False, [], [], True, 1.0)
        case = ps.Case(toy([[run, bin_]]), with_(home_nproc=2, home_capacity=1.0))
        # Pool home has 1 slot. The run and the bin (demand 1 each) share O = 1:
        # each at 0.5 for 12 s.
        self.assertAlmostEqual(ps.pool(case)[0], 12.0)

    def test_worker_speed_scales_the_rate(self):
        case = ps.Case(toy([[wide(6.0, 2.0)]]), with_(sigma=0.5, worker_nproc=4, worker_capacity=4.0))
        self.assertAlmostEqual(ps.worker_alone(case), 6.0)

    def test_the_critical_path_is_time_at_full_grant(self):
        self.assertAlmostEqual(ps.critical_path(toy([[wide(6.0, 2.0)]]))[0], 3.0)

    def test_a_short_unit_is_short_by_its_time_not_its_cpu(self):
        p = with_(short_rule="on", c=0.15)
        self.assertTrue(p.stays_home_as_short(Unit(0, "u", 1.5, demand=2.0)))
        self.assertFalse(p.stays_home_as_short(Unit(0, "u", 1.5, demand=1.0)))


class RateModel(unittest.TestCase):
    def test_idle_slots_do_not_slow_a_lone_unit(self):
        # The refuted slot model ran this at capacity / slots = 0.25.
        self.assertAlmostEqual(home([[SIX]], home_nproc=4, home_capacity=1.0), 6.0)

    def test_busy_slots_share_the_capacity(self):
        self.assertAlmostEqual(home([[SIX, SIX, SIX]], home_nproc=3, home_capacity=1.5), 12.0)

    def test_rate_rises_when_a_neighbour_finishes(self):
        long = (12.0, 1.0, True, [], [])
        # Both at 0.5 until t = 12, then the long one alone: 6 left at rate 1.
        self.assertAlmostEqual(home([[SIX], [long]], home_nproc=2, home_capacity=1.0), 18.0)

    def test_slots_bound_concurrency(self):
        self.assertAlmostEqual(home([[SIX, SIX, SIX]], home_nproc=2, home_capacity=2.0), 12.0)

    def test_chain(self):
        chain = [[(2.0, 1.0, True, [], []), (3.0, 1.0, True, [0], [])]]
        self.assertAlmostEqual(home(chain), 5.0)

    def test_rmeta_edge_starts_the_dependent_at_the_frontend_end(self):
        piped = [[(4.0, 0.25, True, [], []), (3.0, 1.0, True, [], [0])]]
        self.assertAlmostEqual(home(piped), 4.0)

    def test_rmeta_milestone_moves_with_the_rate(self):
        piped = [[(4.0, 0.25, True, [], []), (3.0, 1.0, True, [], [0])]]
        # The first is alone at rate 1 and its metadata is out at t = 1. Then
        # both run at 0.5 with 3 work left each, and both end at t = 7.
        self.assertAlmostEqual(home(piped, home_nproc=2, home_capacity=1.0), 7.0)

    def test_worker_alone_uses_worker_speed_and_capacity(self):
        case = ps.Case(toy([[SIX]]), with_(sigma=0.5, worker_nproc=2, worker_capacity=1.0))
        self.assertAlmostEqual(ps.worker_alone(case), 12.0)


class Placement(unittest.TestCase):
    def test_tie_stays_home(self):
        self.assertEqual(ps.choose_box((True, 1.0), [("w", True, 1.0)]), ps.HOME)

    def test_full_home_goes_to_a_free_worker(self):
        self.assertEqual(ps.choose_box((False, 2.0), [("w", True, 0.5)]), "w")

    def test_faster_free_worker_beats_free_home(self):
        self.assertEqual(ps.choose_box((True, 0.5), [("w", True, 0.8)]), "w")

    def test_a_busy_faster_worker_is_not_waited_for(self):
        self.assertEqual(ps.choose_box((True, 0.5), [("w", False, 1.0)]), ps.HOME)

    def test_nothing_free_waits(self):
        self.assertIsNone(ps.choose_box((False, 1.0), [("w", False, 1.0)]))

    def test_fastest_free_worker_wins(self):
        free = [("a", False, 3.0), ("b", True, 1.0), ("c", True, 2.0)]
        self.assertEqual(ps.choose_box((False, 0.1), free), "c")

    def test_pool_places_by_rate_after_one_more(self):
        # Home has 2 slots and capacity 1: after one unit its next slot would
        # give 0.5, under the worker's 1 / 1.2. The second unit goes out.
        case = ps.Case(toy([[SIX, SIX]]), with_(home_nproc=3, home_capacity=1.0))
        t, placed = ps.pool(case)
        self.assertEqual(placed, 1)
        self.assertAlmostEqual(t, 7.2)

    def test_pool_keeps_home_when_it_is_the_fastest_after_one_more(self):
        case = ps.Case(toy([[SIX, SIX]]), with_(home_nproc=3, home_capacity=2.0))
        self.assertEqual(ps.pool(case)[1], 0)

    def test_pool_waits_only_when_no_box_has_a_slot(self):
        case = ps.Case(toy([[SIX, SIX, SIX]]), BASE)
        t, placed = ps.pool(case)
        # Home runs one unit, the worker one (7.2 s); the third waits for home.
        self.assertEqual(placed, 1)
        self.assertAlmostEqual(t, 12.0)

    def test_pool_home_has_one_slot_less(self):
        self.assertEqual(ps.pool_boxes(BASE)[ps.HOME].slots, 1)

    def test_ineligible_units_need_a_home_slot(self):
        bin_ = (6.0, 1.0, False, [], [])
        case = ps.Case(toy([[bin_], [bin_]]), BASE)
        self.assertAlmostEqual(ps.pool(case)[0], 12.0)

    def test_build_script_runs_take_no_slot(self):
        run = (6.0, 1.0, False, [], [], False)
        case = ps.Case(toy([[run], [run]]), BASE)
        self.assertAlmostEqual(ps.pool(case)[0], 6.0)

    def test_short_rule_keeps_a_short_unit_home(self):
        short = [[(0.1, 1.0, True, [], [])], [(0.1, 1.0, True, [], [])]]
        self.assertEqual(ps.pool(ps.Case(toy(short), with_(short_rule="on", c=0.03, home_nproc=3)))[1], 0)
        self.assertEqual(ps.pool(ps.Case(toy(short), with_(home_nproc=3, home_capacity=0.5)))[1], 1)

    def test_short_rule_bar_is_c_over_015(self):
        p = with_(short_rule="on", c=0.15)
        self.assertTrue(p.stays_home_as_short(Unit(0, "u", 0.99)))
        self.assertFalse(p.stays_home_as_short(Unit(0, "u", 1.01)))


class PlacedCost(unittest.TestCase):
    # One placed unit: home has no slot (1 thread under xcom), so it goes out.
    ONE = dict(home_nproc=1, worker_nproc=2, worker_capacity=2.0)

    def test_a_placed_unit_takes_c_plus_one_plus_slope_times_work(self):
        t, placed = ps.pool(ps.Case(toy([[SIX]]), with_(c=0.5, **self.ONE)))
        self.assertEqual(placed, 1)
        self.assertAlmostEqual(t, 0.5 + 1.2 * 6.0)

    def test_tau_is_not_applied_to_the_rate(self):
        t, _ = ps.pool(ps.Case(toy([[SIX]]), with_(c=0.5, tau=9.9, **self.ONE)))
        self.assertAlmostEqual(t, 0.5 + 1.2 * 6.0)

    def test_the_c_seconds_hold_a_slot_but_draw_no_capacity(self):
        # Both start at once and wait c = 0.5. Then both run at 0.5 of a
        # thread: the 1-unit ends at 2.5, the 5-unit has 4 left and runs alone.
        two = [[(1.0, 1.0, True, [], []), (5.0, 1.0, True, [], [])]]
        t, _ = ps.pool(ps.Case(toy(two), with_(c=0.5, slope=0.0, home_nproc=1, worker_nproc=2, worker_capacity=1.0)))
        self.assertAlmostEqual(t, 6.5)

    def test_the_slot_is_held_through_c(self):
        t, _ = ps.pool(ps.Case(toy([[SIX, SIX]]), with_(c=1.0, slope=0.0, home_nproc=1, worker_nproc=1,
                                                         worker_capacity=1.0)))
        self.assertAlmostEqual(t, 2 * (1.0 + 6.0))


class CapacitySeries(unittest.TestCase):
    def test_a_series_is_a_step_function(self):
        box = ps.Box(4, ((0, 6.0), (30, 2.0)), 1.0)
        self.assertEqual((box.capacity_at(0), box.capacity_at(29.9), box.capacity_at(30), box.capacity_at(99)),
                         (6.0, 6.0, 2.0, 2.0))

    def test_the_first_step_holds_before_its_own_time(self):
        self.assertEqual(ps.Box(4, ((10, 3.0),), 1.0).capacity_at(0), 3.0)

    def test_next_change(self):
        box = ps.Box(4, ((0, 6.0), (30, 2.0)), 1.0)
        self.assertEqual((box.next_change(0), box.next_change(30), ps.Box(4, 2.0, 1.0).next_change(0)),
                         (30.0, float("inf"), float("inf")))

    def test_a_series_must_be_positive(self):
        with self.assertRaises(ps.GraphError):
            ps.Box(4, ((0, 0.0),), 1.0).capacity_at(0)

    def test_the_rate_follows_the_step(self):
        # Two units of 6, each at 1 until t = 3; then O = 1 shares to 0.5 each,
        # 3 left at 0.5 takes 6 s more.
        self.assertAlmostEqual(home([[SIX, SIX]], home_capacity=((0, 2.0), (3, 1.0))), 9.0)

    def test_a_constant_series_equals_the_constant(self):
        self.assertAlmostEqual(home([[SIX, SIX, SIX]], home_nproc=3, home_capacity=((0, 1.5),)), 12.0)

    def test_the_worker_has_its_own_series(self):
        case = ps.Case(toy([[SIX]]), with_(sigma=1.0, worker_nproc=2, worker_capacity=((0, 1.0), (4, 0.5))))
        # Alone it runs at min(1, O): 1 for 4 s, then 0.5 for the last 2 work.
        self.assertAlmostEqual(ps.worker_alone(case), 4.0 + 2.0 / 0.5)

    def test_the_placement_reads_the_capacity_at_the_time(self):
        # At O = 0.5 the second unit would get 0.25 at home against 1 / 1.2
        # on the worker: it goes out.
        case = ps.Case(toy([[SIX, SIX]]), with_(home_nproc=3, home_capacity=((0, 0.5),)))
        self.assertEqual(ps.pool(case)[1], 1)


class OneBoxCheck(unittest.TestCase):
    def test_ten_percent_is_valid(self):
        self.assertTrue(ps.one_box_check(110.0, 100.0)["valid"])
        self.assertTrue(ps.one_box_check(90.0, 100.0)["valid"])

    def test_over_ten_percent_is_not(self):
        self.assertFalse(ps.one_box_check(110.5, 100.0)["valid"])
        self.assertFalse(ps.one_box_check(89.0, 100.0)["valid"])

    def test_error_is_predicted_over_measured(self):
        self.assertAlmostEqual(ps.one_box_check(95.0, 100.0)["error"], -0.05)


class Params(unittest.TestCase):
    def test_the_short_rule_is_on_by_default(self):
        self.assertTrue(ps.Params().short_rule_on())

    def test_tax_for_the_ceiling_follows_the_short_rule(self):
        p = ps.Params(c=0.161, short_rule="auto")
        self.assertTrue(p.short_rule_on())
        self.assertAlmostEqual(p.tax(), ps.FIT_TAX_SHORT_RULE)
        self.assertAlmostEqual(ps.Params(short_rule="off").tax(), ps.FIT_TAX_ALL)

    def test_defaults_are_the_recorded_fit(self):
        import json
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "data", "m7", "tax-fit.json")
        with open(path) as f:
            fit = json.load(f)
        self.assertEqual((ps.FIT_C, ps.FIT_SLOPE), (fit["c"], fit["slope"]))
        self.assertEqual((ps.FIT_TAX_ALL, ps.FIT_TAX_SHORT_RULE), (fit["tax_all"], fit["tax_short_rule"]))

    def test_auto_rule_is_off_at_a_small_c(self):
        self.assertFalse(ps.Params(c=0.05, short_rule="auto").short_rule_on())

    def test_fixed_tax_overrides(self):
        self.assertEqual(ps.Params(tau=1.5).tax(), 1.5)

    def test_round_series_replace_the_defaults(self):
        series = ((0.0, 5.0), (30.0, 6.0))
        p = ps.with_capacities(ps.Params(), ({"nproc": 12, "capacity": series}, {"nproc": 16, "capacity": 2.0}))
        self.assertEqual((p.home_capacity, p.worker_capacity), (series, 2.0))

    def test_round_capacities_replace_the_defaults(self):
        p = ps.with_capacities(ps.Params(), ({"nproc": 12, "capacity": 3.13}, {"nproc": 16, "capacity": 6.34}))
        self.assertEqual((p.home_capacity, p.worker_capacity), (3.13, 6.34))

    def test_t_one_is_the_smaller_of_home_measured_and_worker_simulated(self):
        self.assertEqual(ps.t_one_measured(2000.0, 1500.0), 1500.0)
        self.assertEqual(ps.t_one_measured(1200.0, 1500.0), 1200.0)


class Graph(unittest.TestCase):
    def test_critical_path_of_a_chain(self):
        self.assertAlmostEqual(ps.critical_path(toy([[(2.0, 1.0, True, [], []), (3.0, 1.0, True, [0], [])]]))[0], 5.0)

    def test_cycle_is_an_error(self):
        w = toy([[(1.0, 1.0, True, [], []), (1.0, 1.0, True, [], [])]])
        w.units[0].full_deps, w.units[1].full_deps = [1], [0]
        with self.assertRaises(ps.GraphError):
            ps.topo_order(w.units)

    def test_ceiling_takes_the_smallest_term(self):
        case = ps.Case(toy([[SIX], [SIX]]), BASE)
        self.assertAlmostEqual(ps.ceiling(case, 12.0)["ceiling"], 1 + 1.0 / 1.2)

    def test_fastest_split_may_keep_every_build_home(self):
        case = ps.Case(toy([[SIX], [SIX]]), with_(sigma=0.5))
        self.assertAlmostEqual(ps.best_split(case, both_boxes=False)[0], 6.0)

    def test_predict_reports_t_one_as_the_smaller_alone_time(self):
        r = ps.predict(ps.Case(toy([[SIX], [SIX]]), with_(sigma=2.0)), ["a", "b"])
        self.assertAlmostEqual(r["t_one_s"], min(r["one_box_s"], r["worker_alone_s"]))
        self.assertAlmostEqual(r["ratio_one"], r["pool_s"] / r["t_one_s"])


class PlacedCostWithDemand(unittest.TestCase):
    def test_a_placed_wide_unit_takes_c_plus_one_plus_slope_times_its_time(self):
        # 6 CPU s at demand 2 is 3 s at full grant; placed: 0.5 + 1.2 x 3.
        case = ps.Case(toy([[wide(6.0, 2.0)]]), with_(c=0.5, home_nproc=1, worker_nproc=2, worker_capacity=2.0))
        t, placed = ps.pool(case)
        self.assertEqual(placed, 1)
        self.assertAlmostEqual(t, 0.5 + 1.2 * 3.0)

    def test_placement_weighs_the_unit_by_its_own_demand(self):
        # Home has 2 slots and O = 2 with a demand-2 unit already on it. A second
        # demand-2 unit would get 1 of 2 there (rate 1.0); on the worker it gets 2 / 1.2.
        case = ps.Case(toy([[wide(6.0, 2.0), wide(6.0, 2.0)]]),
                       with_(home_nproc=3, home_capacity=2.0, worker_nproc=2, worker_capacity=2.0))
        self.assertEqual(ps.pool(case)[1], 1)


def toy_loader(names, _ctx):
    """Each build is one unit of 60 CPU s at demand 2: 30 s at full grant."""
    return toy([[wide(60.0, 2.0)] for _ in names])


class RoundFixture(unittest.TestCase):
    """A round directory the sampler filled, and a simulator whose workload
    loader is the toy one."""

    def setUp(self):
        import json
        import tempfile
        from unittest import mock
        import m7_sim
        self.m7_sim, self.json = m7_sim, json
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        patch = mock.patch.object(m7_sim, "load_workload", toy_loader)
        patch.start()
        self.addCleanup(patch.stop)
        self.ctx = m7_sim.Context(m7_sim.Sources("", "", {}), ps.Params(), m7_sim.Profile({}, {}))

    def write(self, name, rows):
        with open(os.path.join(self.dir.name, name), "w") as f:
            f.writelines(self.json.dumps(r) + "\n" for r in rows)

    def series(self, name, nproc, o):
        self.write(name, [{"t": 30.0 * k, "O": x, "nproc": nproc} for k, x in enumerate(o)])

    def sampled(self, arm, home, worker):
        self.series(f"{arm}.O.home.jsonl", 12, home)
        self.series(f"{arm}.O.worker.jsonl", 16, worker)

    def write_arms(self, one_s):
        self.write("arms.jsonl", [{"arm": "one", "makespan_s": one_s}])
        return self.dir.name


class RoundCheck(RoundFixture):
    """bench/m7_sim.py --check-round on a round directory the sampler filled."""

    def test_reads_a_series(self):
        self.sampled("one", [6.0, 7.5], [4.0])
        series, nproc = self.m7_sim.read_series(os.path.join(self.dir.name, "one.O.home.jsonl"))
        self.assertEqual((series, nproc), (((0.0, 6.0), (30.0, 7.5)), 12))

    def test_an_empty_series_is_an_error(self):
        self.write("one.O.home.jsonl", [])
        with self.assertRaises(ValueError):
            self.m7_sim.read_series(os.path.join(self.dir.name, "one.O.home.jsonl"))

    def test_the_round_is_valid_when_the_one_box_arm_is_replayed_within_ten_percent(self):
        self.sampled("one", [6.9] * 30, [4.8] * 30)
        predicted = self.m7_sim.check_round(self.ctx, self.write_arms(1.0))["one_box_check"]["predicted_s"]
        self.write_arms(1.05 * predicted)
        check = self.m7_sim.check_round(self.ctx, self.dir.name)["one_box_check"]
        self.assertTrue(check["valid"])
        self.assertAlmostEqual(check["error"], 1 / 1.05 - 1)
        self.write_arms(1.2 * predicted)
        self.assertFalse(self.m7_sim.check_round(self.ctx, self.dir.name)["one_box_check"]["valid"])

    def test_a_round_without_a_sampled_one_box_arm_cannot_be_checked(self):
        self.write_arms(800.0)
        with self.assertRaises(ValueError):
            self.m7_sim.check_round(self.ctx, self.dir.name)

    def test_the_record_keeps_the_series_of_every_arm_sampled(self):
        self.sampled("one", [6.9], [4.8])
        self.sampled("pool", [3.0, 4.0], [5.0, 6.0])
        self.write_arms(800.0)
        out = self.m7_sim.check_round(self.ctx, self.dir.name)
        self.assertEqual(out["capacity_series"]["pool"]["home"], [[0.0, 3.0], [30.0, 4.0]])
        self.assertEqual(sorted(out["capacity_series"]), ["one", "pool"])

    def test_a_series_that_drops_slows_the_prediction(self):
        # Three units of 2 threads need 6; O = 12 gives 30 s, and a drop to 1 at t = 10 s does not.
        self.sampled("one", [12.0] * 60, [4.8] * 60)
        high = self.m7_sim.check_round(self.ctx, self.write_arms(800.0))["one_box_check"]["predicted_s"]
        self.write("one.O.home.jsonl", [{"t": 0.0, "O": 12.0, "nproc": 12}, {"t": 10.0, "O": 1.0, "nproc": 12}])
        low = self.m7_sim.check_round(self.ctx, self.dir.name)["one_box_check"]["predicted_s"]
        self.assertAlmostEqual(high, 30.0)
        # Until t = 10 each unit runs at 2 (20 of 60 done); then O = 1 is 1/3 each: 40 / (1/3) = 120 s more.
        self.assertAlmostEqual(low, 130.0)


class GateRound(RoundFixture):
    """bench/m7_sim.py --gate: one box, and each split half at its own series.
    Fixture: three builds of 30 s at full grant. Home alone: 30 s. The two-build
    worker half at speed 0.78: 30 / 0.78 = 38.46 s."""

    def fixture(self, one_s, home_s, worker_s):
        self.sampled("one", [12.0] * 3, [16.0] * 3)
        self.sampled("split", [12.0] * 3, [16.0] * 3)
        self.write_arms(one_s)
        self.write("split.home.json", [{"projects": ["nushell"], "makespan_s": home_s}])
        self.write("split.worker.json", [{"projects": ["rust-analyzer", "tracker"], "makespan_s": worker_s}])

    def test_each_replay_is_compared_with_its_own_measured_time(self):
        self.fixture(31.0, 30.0, 39.0)
        rows = self.m7_sim.gate_round(self.ctx, self.dir.name)["rows"]
        self.assertEqual([round(r["predicted_s"], 2) for r in rows], [30.0, 30.0, 38.46])
        self.assertEqual([r["measured_s"] for r in rows], [31.0, 30.0, 39.0])

    def test_the_gate_passes_when_all_three_are_within_ten_percent(self):
        self.fixture(31.0, 30.0, 39.0)
        self.assertTrue(self.m7_sim.gate_round(self.ctx, self.dir.name)["pass"])

    def test_one_half_outside_ten_percent_fails_the_gate(self):
        self.fixture(31.0, 30.0, 50.0)
        result = self.m7_sim.gate_round(self.ctx, self.dir.name)
        self.assertEqual([r["valid"] for r in result["rows"]], [True, True, False])
        self.assertFalse(result["pass"])

    def test_the_worker_half_is_replayed_at_the_worker_series(self):
        self.fixture(31.0, 30.0, 39.0)
        self.series("split.O.worker.jsonl", 16, [1.0] * 3)
        self.assertFalse(self.m7_sim.gate_round(self.ctx, self.dir.name)["rows"][2]["valid"])

    def test_the_home_half_is_replayed_at_the_home_series(self):
        self.fixture(31.0, 30.0, 39.0)
        self.series("split.O.home.jsonl", 12, [1.0] * 3)
        rows = self.m7_sim.gate_round(self.ctx, self.dir.name)["rows"]
        self.assertEqual([r["valid"] for r in rows], [True, False, True])

    def test_the_halves_come_from_the_split_records(self):
        self.fixture(31.0, 30.0, 39.0)
        labels = [r["label"] for r in self.m7_sim.gate_round(self.ctx, self.dir.name)["rows"]]
        self.assertIn("split, home half: nushell on home", labels[1])
        self.assertIn("rust-analyzer, tracker on the worker", labels[2])

    def test_the_gate_arithmetic_on_bare_numbers(self):
        result = ps.gate([("a", 109.0, 100.0), ("b", 91.0, 100.0), ("c", 100.0, 100.0)])
        self.assertTrue(result["pass"])
        self.assertFalse(ps.gate([("a", 100.0, 100.0), ("b", 111.0, 100.0)])["pass"])
        self.assertAlmostEqual(ps.gate([("a", 95.0, 100.0)])["rows"][0]["error"], -0.05)


class ProfileLoading(unittest.TestCase):
    def setUp(self):
        import tempfile
        import m7_sim
        self.m7_sim = m7_sim
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)

    def lib(self, duration, features=("x",), target="", name="a"):
        return {"name": name, "version": "1.0.0", "target": target, "features": list(features), "duration": duration}

    def row(self, wall, key="a 1.0.0 lib x o3", cpu=1.0):
        return {"key": key, "wall_s": wall, "cpu_s": cpu, "wrapper_cpu_s": 0.0}

    def test_the_key_is_package_version_class_features_and_opt_level(self):
        self.assertEqual(self.m7_sim.unit_key(self.lib(1.0, ("y", "x")), "3"), "a 1.0.0 lib x,y o3")
        self.assertEqual(self.m7_sim.unit_key(self.lib(1.0, (), " build-script"), "0"), "a 1.0.0 bs  o0")

    def test_a_row_pairs_with_the_unit_of_its_key(self):
        units = [self.lib(1.0), self.lib(2.0, name="b")]
        keyed = self.m7_sim.profile_keys(units, {0: "3", 1: "3"})
        matched = self.m7_sim.match_profile(keyed, [self.row(5.0, "b 1.0.0 lib x o3"), self.row(1.5)])
        self.assertEqual({k: r["wall_s"] for k, r in matched.items()}, {0: 1.5, 1: 5.0})

    def test_one_key_twice_pairs_by_order_of_time(self):
        units = [self.lib(9.0), self.lib(1.0)]
        keyed = self.m7_sim.profile_keys(units, {0: "3", 1: "3"})
        matched = self.m7_sim.match_profile(keyed, [self.row(8.0), self.row(0.5)])
        self.assertEqual({k: r["wall_s"] for k, r in matched.items()}, {0: 8.0, 1: 0.5})

    def test_a_unit_without_a_row_is_an_error(self):
        keyed = self.m7_sim.profile_keys([self.lib(1.0), self.lib(2.0)], {0: "3", 1: "3"})
        with self.assertRaisesRegex(self.m7_sim.ProfileError, "1 units, 0 profile rows|2 units, 1 profile rows"):
            self.m7_sim.match_profile(keyed, [self.row(1.0)])

    def test_a_row_without_a_unit_is_an_error(self):
        keyed = self.m7_sim.profile_keys([self.lib(1.0)], {0: "3"})
        with self.assertRaisesRegex(self.m7_sim.ProfileError, "0 units, 1 profile rows"):
            self.m7_sim.match_profile(keyed, [self.row(1.0), self.row(1.0, "z 1.0.0 lib  o3")])

    def test_build_script_runs_are_not_keyed(self):
        keyed = self.m7_sim.profile_keys([self.lib(1.0), self.lib(1.0, (), " build-script (run)")], {0: "3", 1: "0"})
        self.assertEqual(list(keyed), [0])

    def test_the_build_script_cpu_is_the_cargo_tree_less_rustc_and_the_wrapper(self):
        rows = [{"cpu_s": 40.0, "wrapper_cpu_s": 0.5}, {"cpu_s": 20.0, "wrapper_cpu_s": 0.5}]
        self.assertAlmostEqual(self.m7_sim.build_script_cpu_s(100.0, rows), 39.0)

    def test_rustc_over_the_cargo_tree_is_an_error(self):
        with self.assertRaises(self.m7_sim.ProfileError):
            self.m7_sim.build_script_cpu_s(10.0, [{"cpu_s": 40.0, "wrapper_cpu_s": 0.0}])

    def test_build_script_runs_share_the_rest_by_wall_time(self):
        shares = self.m7_sim.run_unit_cpu(40.0, [1.0, 3.0])
        self.assertEqual(shares, [10.0, 30.0])
        self.assertEqual(self.m7_sim.run_unit_cpu(40.0, [0.0, 0.0]), [20.0, 20.0])

    def write(self, name, rows):
        import json
        with open(os.path.join(self.dir.name, name), "w") as f:
            f.writelines(json.dumps(r) + "\n" for r in rows)

    def test_the_profile_groups_rows_by_the_target_dir_name(self):
        self.write("units.jsonl", [{"target_dir": "/r/nushell", "key": "k", "metadata": "a1", "exit": 0},
                                   {"target_dir": "/r/tracker/", "key": "j", "metadata": "b2", "exit": 0}])
        self.write("builds.jsonl", [{"target_dir": "/r/nushell", "cpu_s": 9.0, "exit": 0},
                                    {"target_dir": "/r/tracker", "cpu_s": 3.0, "exit": 0}])
        profile = self.m7_sim.load_profile(self.dir.name)
        self.assertEqual(sorted(profile.rustc), sorted(["tracker", "nushell"]))
        self.assertEqual(profile.cargo["tracker"]["cpu_s"], 3.0)
        self.assertTrue(profile.has("nushell"))

    def test_a_missing_profile_says_how_to_make_one(self):
        with self.assertRaisesRegex(self.m7_sim.ProfileError, "bench/m7_profile.sh"):
            self.m7_sim.load_profile(self.dir.name)

    def test_a_nested_cargo_record_gives_way_to_the_build_s_own(self):
        self.write("units.jsonl", [])
        self.write("builds.jsonl", [{"target_dir": "/r/a", "cpu_s": 0.6, "wall_s": 2.7, "exit": 0},
                                    {"target_dir": "/r/a", "cpu_s": 900.0, "wall_s": 500.0, "exit": 0}])
        self.assertEqual(self.m7_sim.load_profile(self.dir.name).cargo["a"]["cpu_s"], 900.0)

    def test_a_build_script_probe_is_not_a_unit_even_when_it_fails(self):
        self.write("units.jsonl", [{"key": "k o0", "target_dir": "/r/a", "metadata": "", "exit": 1, "cpu_s": 0.03},
                                   {"key": "k o3", "target_dir": "/r/a", "metadata": "ab12", "exit": 0, "cpu_s": 2.0}])
        self.write("builds.jsonl", [{"target_dir": "/r/a", "cpu_s": 5.0, "wall_s": 3.0, "exit": 0}])
        profile = self.m7_sim.load_profile(self.dir.name)
        self.assertEqual([r["key"] for r in profile.rustc["a"]], ["k o3"])

    def test_a_failed_build_is_not_a_profile(self):
        self.write("units.jsonl", [])
        self.write("builds.jsonl", [{"target_dir": "/r/a", "cpu_s": 1.0, "exit": 101}])
        with self.assertRaises(self.m7_sim.ProfileError):
            self.m7_sim.load_profile(self.dir.name)


if __name__ == "__main__":
    unittest.main()
