"""Tests for the reference issuer, conformance/grant/local_issuer.py, with no xcom.

Usage: python3 -I conformance/grant/local_issuer_test.py

A worker here is a `sleep` in a process group of its own whose leader has
exited, as a `timeout` leader can: the issuer only signals and probes groups.
"""

import fcntl
import os
import signal
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import local_issuer  # noqa: E402

REQUEST = {"xcom_grant": 2, "op": "issue", "request_id": "r1", "home_device_id": "HOME", "cores": 8, "ttl_s": 60}


def worker_group():
    """The id of a live process group that is not this process's child."""
    leader = subprocess.Popen(["sh", "-c", "sleep 60 >/dev/null 2>&1 &"], start_new_session=True)
    leader.wait()
    return leader.pid


def kill_group(pgid):
    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        pass


class IssuerTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.store = local_issuer.Store(directory.name)
        self.groups, self.watchdogs = [], []
        self.patch("start_worker", self.fake_worker)
        self.patch("start_watchdog", lambda root, grant_id: self.watchdogs.append(grant_id))

    def patch(self, name, value):
        original = getattr(local_issuer, name)
        setattr(local_issuer, name, value)
        self.addCleanup(setattr, local_issuer, name, original)

    def fake_worker(self, xcom, folder, home_ids):
        os.makedirs(folder)
        pgid = worker_group()
        self.groups.append(pgid)
        self.addCleanup(kill_group, pgid)
        return pgid, {"listening": "127.0.0.1:4000", "device_id": "DEV"}

    def call(self, request):
        return local_issuer.handle(dict(request), self.store, "xcom")


class Watchdog(IssuerTest):
    def test_a_retry_after_the_watchdog_failed_to_start_does_not_report_a_grant_with_no_watchdog(self):
        def fork_fails(root, grant_id):
            raise BlockingIOError(11, "Resource temporarily unavailable")

        self.patch("start_watchdog", fork_fails)
        with self.assertRaises(OSError):
            self.call(REQUEST)
        self.assertFalse(local_issuer.group_alive(self.groups[0]), "the unwatched worker still runs")
        self.patch("start_watchdog", lambda root, grant_id: self.watchdogs.append(grant_id))
        reply = self.call(REQUEST)
        self.assertEqual(reply["state"], "granted")
        self.assertEqual(self.watchdogs, [reply["grant_id"]])


class Revoke(IssuerTest):
    def test_a_renew_after_a_revoke_that_could_not_confirm_the_stop_does_not_extend_the_grant(self):
        grant = self.call(REQUEST)
        self.patch("stop_workers", lambda pids: False)
        self.assertEqual(self.call({"op": "revoke", "grant_id": grant["grant_id"], "xcom_grant": 2}),
                         {"state": "stop_unknown"})
        renewed = self.call({"op": "renew", "grant_id": grant["grant_id"], "xcom_grant": 2})
        self.assertNotEqual(renewed["state"], "granted")
        self.assertNotIn("expires_at", renewed)


class Reuse(IssuerTest):
    def test_once_the_watchdog_saw_the_workers_gone_no_call_signals_their_group_ids(self):
        grant = self.call(REQUEST)
        kill_group(self.groups[0])
        self.assertTrue(local_issuer.wait_gone(self.groups[0:1], 2))
        self.assertEqual(local_issuer.watch(self.store.root, grant["grant_id"]), 0)
        # The id comes back as another session's group, as a reused id would.
        stranger = worker_group()
        self.addCleanup(kill_group, stranger)
        with self.store.records():
            record = self.store.load(grant["grant_id"])
            record["pids"] = [stranger]
            self.store.save(record)
        self.assertEqual(self.call({"op": "revoke", "grant_id": grant["grant_id"], "xcom_grant": 2}),
                         {"state": "stopped"})
        self.assertTrue(local_issuer.group_alive(stranger), "revoke signalled a group that is not the grant's")


class Renew(IssuerTest):
    def test_a_grant_recorded_by_the_contract_1_issuer_renews_within_its_limit(self):
        # Contract 1 records had no limit_epoch; their issue time is expires_epoch - ttl_s.
        grant = self.call(REQUEST)
        with self.store.records():
            record = self.store.load(grant["grant_id"])
            issued = record["expires_epoch"] - REQUEST["ttl_s"]
            del record["limit_epoch"]
            self.store.save(record)
        renewed = self.call({"op": "renew", "grant_id": grant["grant_id"], "xcom_grant": 2})
        self.assertEqual(renewed["state"], "granted")
        self.assertLessEqual(self.store.load(grant["grant_id"])["expires_epoch"], issued + local_issuer.LIMIT_S)


class Locks(IssuerTest):
    def records_free(self):
        """True if another process could take the records lock now (flock locks per open file)."""
        with open(os.path.join(self.store.root, "lock"), "w") as f:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
            return True

    def test_a_watchdog_can_read_its_record_while_an_issue_starts_workers(self):
        # A start takes up to START_S per worker; a watchdog that waited on it
        # stopped an earlier grant late, past its 15 s.
        seen = []

        def slow_worker(xcom, folder, home_ids):
            seen.append(self.records_free())
            return self.fake_worker(xcom, folder, home_ids)

        self.patch("start_worker", slow_worker)
        self.call(dict(REQUEST, cores=16))
        self.assertEqual(seen, [True, True])


if __name__ == "__main__":
    unittest.main()
