#!/usr/bin/env python3
"""Checks m9_gate_b's math on small inputs worked out by hand. Run: python3 -I bench/m9_gate_b_test.py"""
import json
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import m9_gate_b as g  # noqa: E402


def events(times):
    lines = [json.dumps({"type": "suite", "event": "started", "test_count": len(times)}),
             "not json noise"]
    lines += [json.dumps({"type": "test", "event": "started", "name": f"t{i}"}) for i, _ in enumerate(times)]
    lines += [json.dumps({"type": "test", "event": "ok", "name": f"t{i}", "exec_time": t})
              for i, t in enumerate(times)]
    lines.append(json.dumps({"type": "test", "event": "ignored", "name": "x"}))
    return lines


class GateB(unittest.TestCase):
    def test_reads_only_finished_tests(self):
        self.assertEqual(g.read_durations(events([1.0, 0.5])), [1.0, 0.5])

    def test_shape_share_of_long_tests(self):
        # cutoff 10 * 100 ms = 1 s: tests of 2 s and 3 s are long; 0.5 s x 5 is not.
        row = g.shape([2.0, 3.0] + [0.5] * 5, 100)
        self.assertEqual(row["tests"], 7)
        self.assertAlmostEqual(row["test_time_s"], 7.5)
        self.assertEqual(row["tests_over_cutoff"], 2)
        self.assertAlmostEqual(row["long_share"], 5.0 / 7.5)

    def test_makespan_one_slot_is_the_sum(self):
        self.assertAlmostEqual(g.makespan([1, 2, 3], [1.0]), 6)

    def test_makespan_two_slots_in_order(self):
        # 3 -> slot0 (3); 3 -> slot1 (3); 2 -> slot0 (5); 2 -> slot1 (5)
        self.assertAlmostEqual(g.makespan([3, 3, 2, 2], [1.0, 1.0]), 5)

    def test_makespan_slow_slot(self):
        # slot1 runs at 2x: 4 -> slot0 (4); 4 -> slot1 finishes 8 vs slot0 8: tie takes slot0 -> 8
        self.assertAlmostEqual(g.makespan([4, 4], [1.0, 2.0]), 8)
        # 2 tests of 1: slot0 gets first, second goes to slot1 (finish 2) vs slot0 (2): tie slot0 -> 2
        self.assertAlmostEqual(g.makespan([1, 1, 1], [1.0, 2.0]), 2)

    def test_ceiling_equal_boxes_halves_when_pool_doubles_slots(self):
        # 8 tests of 1 s; home 2 threads (slowdown 1), worker 2 threads: one box 4 s, pool 2 s.
        c = g.ceiling([1.0] * 8, 2, 2, 1.0)
        self.assertAlmostEqual(c["one_home_s"], 4)
        self.assertAlmostEqual(c["pool_s"], 2)
        self.assertAlmostEqual(c["ratio"], 0.5)

    def test_ceiling_one_giant_test_gives_ratio_one(self):
        # One 10 s test bounds every arm; the pool cannot beat the worker.
        c = g.ceiling([10.0, 0.1, 0.1], 12, 32, 1.2)
        self.assertAlmostEqual(c["one_worker_s"], 10)
        self.assertAlmostEqual(c["ratio"], 1.0)

    def test_ceiling_home_slowdown_picks_worker_as_best(self):
        # 4 tests of 1 s, home 2 threads at 1.5x (3 s), worker 2 threads (2 s), pool 4 slots.
        c = g.ceiling([1.0] * 4, 2, 2, 1.5)
        self.assertAlmostEqual(c["one_home_s"], 3)
        self.assertAlmostEqual(c["one_worker_s"], 2)
        self.assertAlmostEqual(c["best_one_box_s"], 2)
        # pool: t0 -> w0 (1), t1 -> w1 (1), t2 -> home0 (1.5 beats w0 at 2), t3 -> home1 (1.5)
        self.assertAlmostEqual(c["pool_s"], 1.5)
        self.assertAlmostEqual(c["ratio"], 0.75)

    def test_verdict_thresholds(self):
        row = {"long_share": 0.6}
        self.assertTrue(g.verdict(row, 180, {"ratio": 0.87})["passes_b"])
        self.assertFalse(g.verdict({"long_share": 0.59}, 300, {"ratio": 0.5})["passes_b"])
        self.assertFalse(g.verdict(row, 179, {"ratio": 0.5})["passes_b"])
        self.assertFalse(g.verdict(row, 300, {"ratio": 0.88})["ceiling_ok"])


if __name__ == "__main__":
    unittest.main()
