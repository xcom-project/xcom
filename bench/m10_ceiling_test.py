"""Hand-worked cases for bench/m10_ceiling.py. Run: python3 -I bench/m10_ceiling_test.py"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import m10_ceiling as c


def boxes(**kw):
    return {k: {"slots": s, "times": t} for k, (s, t) in kw.items()}


class Ceiling(unittest.TestCase):
    def test_one_slot_is_the_sum(self):
        self.assertEqual(c.makespan([[1.0, 2.0, 3.0]], 3, "finish"), 6.0)

    def test_two_equal_boxes_halve_the_time(self):
        b = boxes(a=(1, [2.0] * 4), b=(1, [2.0] * 4))
        r = c.analyse(b, {"ab": ["a", "b"]})
        self.assertEqual(r["per_box"]["a"]["replay_one_box_s"], 8.0)
        self.assertEqual(r["pools"]["ab"]["ceiling"], 0.5)

    def test_slow_box_is_used_only_when_it_finishes_first(self):
        # fast: 1 s a unit; slow: 3 s a unit. 4 units, one slot each. By earliest
        # finish: u0 fast (1), u1 fast (2), u2 fast (3) or slow (3): fast frees at 2 so
        # finish 3 ties slow 3; min picks fast (first). u3 fast (4) vs slow (3): slow.
        b = boxes(fast=(1, [1.0] * 4), slow=(1, [3.0] * 4))
        r = c.analyse(b, {"p": ["fast", "slow"]})
        self.assertEqual(r["pools"]["p"]["finish"]["pool_s"], 3.0)
        self.assertEqual(r["pools"]["p"]["finish"]["best_one_box_s"], 4.0)
        self.assertAlmostEqual(r["pools"]["p"]["ceiling"], 0.75)

    def test_free_first_pays_for_a_slow_slot(self):
        # same boxes: earliest-free gives u0 fast, u1 slow (both free at 0), u2 fast (t1),
        # u3 fast (t2): makespan max(3, 3) = 3 too; a longer list shows the loss.
        b = boxes(fast=(1, [1.0] * 2), slow=(1, [10.0] * 2))
        r = c.analyse(b, {"p": ["fast", "slow"]})
        self.assertEqual(r["pools"]["p"]["free"]["pool_s"], 10.0)
        self.assertEqual(r["pools"]["p"]["finish"]["pool_s"], 2.0)

    def test_above_go_line(self):
        b = boxes(a=(1, [1.0] * 4), b=(1, [100.0] * 4))
        r = c.analyse(b, {"ab": ["a", "b"]})
        self.assertTrue(r["pools"]["ab"]["above_go_line"])

    def test_best_one_box_is_the_smaller_makespan(self):
        b = boxes(a=(2, [1.0] * 4), b=(1, [1.0] * 4))
        self.assertEqual(c.analyse(b, {})["best_one_box"], "a")

    def test_round_replay_takes_each_box_at_its_one_box_arm(self):
        # a and b: 1 slot, 1 s a unit, 4 units: gate replay 2 s pooled, 4 s alone, 0.5.
        # The round measured a at 8 s alone (2 s a unit) and b at 4 s: pooled by earliest
        # finish u0 b (1), u1 a (2), u2 b (2), u3 b (3), so 3 s against b's 4 s.
        b = boxes(a=(1, [1.0] * 4), b=(1, [1.0] * 4))
        self.assertAlmostEqual(c.round_replay(b, ["a", "b"], 4, {"a": 8.0, "b": 4.0}), 0.75)
        self.assertAlmostEqual(c.round_replay(b, ["a", "b"], 4, {"a": 4.0, "b": 4.0}), 0.5)


if __name__ == "__main__":
    unittest.main()
