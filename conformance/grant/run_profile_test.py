"""Tests for the run checks of conformance/grant/run_profile.py.

Usage: python3 -I conformance/grant/run_profile_test.py
"""

import json
import os
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import run_profile  # noqa: E402


def have(*lines):
    return {"exit": 0, "digest": "d", "expect": "d", "log": list(lines)}


def line(placement, rerun=False, reason=None):
    return {"placement": placement, "rerun": rerun, "rerun_reason": reason}


REVOKE = {
    "exit": 0,
    "digest": "home_only",
    "placed_min": 1,
    "rerun_min": 1,
    "rerun_reasons": "link_loss",
    "ended_by": "revoke",
}


class RunProblem(unittest.TestCase):
    def test_a_revoke_run_that_placed_nothing_says_so(self):
        # Four units ran at home and none was placed, so none could rerun. The
        # old check said "0 rerun processes", which blamed the revoke.
        problem = run_profile.run_problem(REVOKE, have(*[line("home")] * 4), [])
        self.assertEqual(problem, "nothing was placed before the revoke")

    def test_a_placed_unit_that_never_reran_is_still_a_rerun_problem(self):
        problem = run_profile.run_problem(REVOKE, have(line("remote"), line("home")), [])
        self.assertEqual(problem, "0 rerun processes, wanted at least 1")

    def test_a_placed_unit_that_reran_for_a_link_loss_passes(self):
        log = have(line("remote"), line("home", True, "link_dead"))
        self.assertIsNone(run_profile.run_problem(REVOKE, log, []))

    def test_a_unit_logged_remote_and_rerun_counts_as_placed(self):
        # xcom logs a unit lost with its worker as one line: placement remote, rerun true.
        log = have(*[line("remote", True, "link_dead")] * 4)
        self.assertIsNone(run_profile.run_problem(REVOKE, log, []))

    def test_without_ended_by_the_message_names_the_grant(self):
        want = {k: v for k, v in REVOKE.items() if k != "ended_by"}
        problem = run_profile.run_problem(want, have(line("home")), [])
        self.assertEqual(problem, "nothing was placed before the grant ended")

    def test_remote_min_still_counts_only_units_that_ended_remote(self):
        want = {"exit": 0, "remote_min": 1}
        problem = run_profile.run_problem(want, have(line("remote", True, "link_dead")), [])
        self.assertEqual(problem, "0 remote processes, wanted at least 1")


class StartedRemote(unittest.TestCase):
    def events(self, *kinds):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = os.path.join(directory.name, "events.ndjson")
        with open(path, "w") as f:
            for seq, (event, placement) in enumerate(kinds, 1):
                f.write(json.dumps({"v": 1, "seq": seq, "event": event, "placement": placement}) + "\n")
            f.write('{"v": 1, "seq": 9, "ev')  # a line still being written
        return path

    def test_no_file_yet_is_not_placed(self):
        self.assertFalse(run_profile.started_remote("/nonexistent/events"))

    def test_a_home_start_is_not_a_placement(self):
        self.assertFalse(run_profile.started_remote(self.events(("process_started", "home"))))

    def test_a_remote_placement_that_has_not_started_is_not_enough(self):
        self.assertFalse(run_profile.started_remote(self.events(("process_placed", "remote"))))

    def test_a_remote_start_is_placed(self):
        path = self.events(("process_started", "home"), ("process_started", "remote"))
        self.assertTrue(run_profile.started_remote(path))


def utc(epoch):
    return run_profile.datetime.datetime.fromtimestamp(epoch, run_profile.datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


SENT = 1_800_000_000.0


class RenewProblem(unittest.TestCase):
    def test_a_renew_that_extends_the_lease_by_ttl_s_passes(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 60)}
        self.assertIsNone(run_profile.renew_problem(reply, (SENT, SENT), 60, SENT - 10))

    def test_whole_seconds_and_clock_slack_pass(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 58.5)}
        self.assertIsNone(run_profile.renew_problem(reply, (SENT, SENT), 60, None))

    def test_a_renew_that_does_not_move_the_hard_end_fails(self):
        # The contract 1 reading: ttl_s was a hard end, so a renew gave the issue's expires_at back.
        reply = {"state": "granted", "expires_at": utc(SENT + 20)}
        problem = run_profile.renew_problem(reply, (SENT, SENT), 60, SENT + 20)
        self.assertEqual(problem, f"renew answered expires_at {utc(SENT + 20)}, 20 s after it was sent; the lease is 60 s")

    def test_a_renew_that_extends_past_the_lease_fails(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 300)}
        problem = run_profile.renew_problem(reply, (SENT, SENT + 1), 60, None)
        self.assertEqual(problem, f"renew answered expires_at {utc(SENT + 300)}, 299 s after its answer; "
                                  "the lease is 60 s")

    def test_a_renew_answered_late_may_end_ttl_s_after_its_answer(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 40 + 61)}
        self.assertIsNone(run_profile.renew_problem(reply, (SENT, SENT + 40), 60, None))

    def test_expires_at_may_not_move_earlier(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 60)}
        problem = run_profile.renew_problem(reply, (SENT, SENT), 60, SENT + 90)
        self.assertEqual(problem, f"renew moved expires_at earlier, to {utc(SENT + 60)}")

    def test_an_issuer_that_does_not_know_renew_fails_with_its_answer(self):
        reply = {"error": {"code": "refused", "message": "unknown op 'renew'"}}
        problem = run_profile.renew_problem(reply, (SENT, SENT), 60, None)
        self.assertIn("renew answered an error while the holder held the grant", problem)

    def test_an_ended_grant_while_held_fails(self):
        problem = run_profile.renew_problem({"state": "stopped"}, (SENT, SENT), 60, None)
        self.assertEqual(problem, "renew answered state 'stopped' while the holder held the grant")

    def test_a_key_outside_the_contract_fails(self):
        reply = {"state": "granted", "expires_at": utc(SENT + 60), "renew_within_s": 30}
        self.assertEqual(run_profile.renew_problem(reply, (SENT, SENT), 60, None),
                         "renew reply keys: extra ['renew_within_s'], missing []")

    def test_a_time_without_z_is_not_read(self):
        reply = {"state": "granted", "expires_at": "2027-01-15T08:00:00+00:00"}
        self.assertIn("not RFC 3339 UTC with a Z", run_profile.renew_problem(reply, (SENT, SENT), 60, None))


class FakeIssuer:
    """Answers each call with answer(request) and keeps the time each was sent."""

    def __init__(self, answer):
        self.answer, self.sent = answer, []

    def call(self, request):
        self.sent.append(time.time())
        return self.answer(request)


def hold(answer, ttl_s, calls):
    """Run a Holder until the issuer has had `calls` calls, then stop it."""
    issuer = FakeIssuer(answer)
    holder = run_profile.Holder(issuer, "g", ttl_s, None)
    deadline = time.monotonic() + 10
    while len(issuer.sent) < calls and holder.renewing and time.monotonic() < deadline:
        time.sleep(0.01)
    holder.stop()
    return holder, issuer


class Holding(unittest.TestCase):
    def test_a_time_that_is_not_a_date_fails_the_renew(self):
        reply = {"state": "granted", "expires_at": "2026-13-45T00:00:00Z"}
        self.assertIn("not RFC 3339 UTC with a Z", run_profile.renew_problem(reply, (SENT, SENT), 60, None))

    def test_any_error_while_renewing_is_the_holders_problem(self):
        def broken(request):
            raise KeyError("expires_at")

        holder, _ = hold(broken, 0.3, 1)
        self.assertIn("KeyError", holder.problem or "")

    def test_a_slow_answer_does_not_push_the_next_renew_later(self):
        # The holder renews every ttl_s/3 from each send. Waiting ttl_s/3 from a
        # slow answer instead sent the third renew after the lease had run out.
        def slow(request):
            time.sleep(0.15)
            return {"state": "granted", "expires_at": utc(time.time() + 0.6)}

        holder, issuer = hold(slow, 0.6, 4)
        self.assertIsNone(holder.problem)
        gaps = [b - a for a, b in zip(issuer.sent, issuer.sent[1:])]
        self.assertTrue(all(gap < 0.3 for gap in gaps), f"gaps between renews {gaps}, wanted 0.2 s each")


class LapseProblem(unittest.TestCase):
    def test_stopped_within_the_settle_time_passes(self):
        self.assertIsNone(run_profile.lapse_problem({"final": "stopped"}, {"final": "stopped", "after_s": 6.0}, []))

    def test_still_granted_after_the_settle_time_fails(self):
        problem = run_profile.lapse_problem({"final": "stopped"}, {"final": "granted", "after_s": 15.2}, [])
        self.assertEqual(problem, "ended as 'granted' 15 s after its expires_at, wanted 'stopped' by then")

    def test_stopped_long_after_expires_at_fails(self):
        # A status that took 40 s to answer, or a poll that came late, used to pass.
        problem = run_profile.lapse_problem({"final": "stopped"}, {"final": "stopped", "after_s": 40.0}, [])
        self.assertEqual(problem, "the grant was 'stopped' 40 s after its expires_at, wanted within 15 s")

    def test_stopped_within_the_clock_slack_passes(self):
        self.assertIsNone(run_profile.lapse_problem({"final": "stopped"}, {"final": "stopped", "after_s": 16.5}, []))

    def test_ending_long_before_expires_at_with_no_revoke_fails(self):
        problem = run_profile.lapse_problem({"final": "stopped"}, {"final": "stopped", "after_s": -30.0}, [])
        self.assertEqual(problem, "the grant was 'stopped' 30 s before its expires_at, with no revoke")


class Replies(unittest.TestCase):
    def test_a_renew_reply_has_only_state_and_expires_at(self):
        run_profile.check_replies([("renew", {"state": "granted", "expires_at": utc(SENT)})])
        with self.assertRaises(run_profile.Failure):
            run_profile.check_replies([("renew", {"state": "granted", "expires_at": utc(SENT), "lapses_at": utc(SENT)})])

    def test_a_status_reply_has_only_state(self):
        run_profile.check_replies([("status", {"state": "stopped"})])
        with self.assertRaises(run_profile.Failure) as said:
            run_profile.check_replies([("status", {"state": "granted", "expires_at": utc(SENT)})])
        self.assertEqual(str(said.exception), "a status reply holds keys outside the contract: ['expires_at']")

    def test_a_renew_of_an_ended_grant_has_no_expires_at(self):
        with self.assertRaises(run_profile.Failure):
            run_profile.check_replies([("renew", {"state": "stopped", "expires_at": utc(SENT)})])


CONTRACT_1_ISSUER = """import json, sys
request = json.load(sys.stdin)
if request["xcom_grant"] != 1:
    print(json.dumps({"error": {"code": "refused", "message": "this issuer speaks xcom_grant 1"}}))
else:
    print(json.dumps({"error": {"code": "not_found", "message": "no such grant"}}))
"""


class Contract(unittest.TestCase):
    def issuer(self, program):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        path = os.path.join(directory.name, "issuer.py")
        with open(path, "w") as f:
            f.write(program)
        return run_profile.Issuer(f"{sys.executable} -I {path}", directory.name, "xcom")

    def test_an_issuer_of_contract_1_is_named_before_any_scenario(self):
        problem = run_profile.contract_problem(self.issuer(CONTRACT_1_ISSUER))
        self.assertEqual(problem, "the issuer refuses xcom_grant 2 ('this issuer speaks xcom_grant 1'); this profile "
                                  "tests contract 2, which adds renew (docs/spec/grant-profile.md, \"Contract versions\")")

    def test_an_issuer_that_answers_not_found_speaks_the_contract(self):
        program = CONTRACT_1_ISSUER.replace("!= 1", "!= 2")
        self.assertIsNone(run_profile.contract_problem(self.issuer(program)))


class FirstGrant(unittest.TestCase):
    def test_a_step_after_a_refused_issue_fails_with_the_refusal(self):
        scenario = run_profile.Scenario.__new__(run_profile.Scenario)
        scenario.grants, scenario.issues = {}, [{"error": "refused"}]
        with self.assertRaises(run_profile.Failure) as said:
            scenario.grant_named(None)
        self.assertEqual(str(said.exception), "no issue granted, so the step has no grant: issues [{'error': 'refused'}]")


class TrustWorker(unittest.TestCase):
    def test_the_issuers_device_id_cannot_become_an_option(self):
        calls = []

        class Done:
            returncode, stderr = 0, ""

        with tempfile.TemporaryDirectory() as work:
            xcom = run_profile.Xcom("xcom", work)
            xcom.command = lambda who, *args: calls.append(args) or Done()
            xcom.trust_worker("home", "--role=home")
        self.assertEqual(calls, [("trust", "add", "--name", "w-rolehome", "--role", "worker", "--", "--role=home")])


if __name__ == "__main__":
    unittest.main()
