"""Run the xcom "grant" conformance profile against an issuer.

Usage: python3 -I conformance/grant/run_profile.py --issuer CMD --xcom PATH
           [--only NAME] [--keep] [SCENARIO_DIR]
       python3 -I conformance/grant/run_profile.py --validate [SCENARIO_DIR]

SCENARIO_DIR defaults to conformance/scenarios/grant of this checkout.

docs/spec/grant-profile.md defines the issuer contract and the scenario
files. The runner starts CMD once for each call, writes one JSON object to
its stdin and reads one from its stdout. It then plays each scenario with the
real `xcom` at PATH: the homes are real xcom identities, each in its own
XCOM_STATE_DIR, and the workers are whatever the issuer returned. The runner
is the holder of every grant it issues: it renews each one every ttl_s/3 until
the scenario stops it.

Linux only: a placed process needs bwrap and FUSE on the worker. Prints one
PASS or FAIL line for each scenario and ends with `N cases: P passed, F
failed`. Exits 0 only if every case passed, and 2 with no case run if the
issuer does not speak xcom_grant 2.
"""

import argparse
import base64
import binascii
import datetime
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_DIR = os.path.join(HERE, "..", "scenarios", "grant")
UNIT = os.path.join(HERE, "unit.sh")

CONTRACT = 2
IDENTITIES = ("home", "other_home", "stranger")
LINK_LOSS = {"agent_exit", "heartbeat_timeout", "decode_error", "ssh_dead", "link_dead"}
GRANT_KEYS = {"grant_id", "state", "expires_at", "workers"}
WORKER_KEYS = {"name", "addresses", "tls_port", "device_id", "arch", "cores"}
STATE_KEYS = {"state"}
RENEW_KEYS = {"state", "expires_at"}
ERROR_KEYS = {"error"}
REVOKE_STATES = {"stopping", "stopped", "stop_unknown"}
ISSUER_TIMEOUT_S = 60
SETTLE_S = 15
PLACED_TIMEOUT_S = 120
# How far a renewed expires_at may fall short of ttl_s after the renew was sent,
# or pass ttl_s after its answer: whole seconds in RFC 3339, and the clocks of two boxes.
RENEW_SLACK_S = 2
# DER prefix of an Ed25519 PrivateKeyInfo (RFC 8410): the start of every
# PKCS#8 key this suite could be handed.
PKCS8_ED25519 = bytes.fromhex("302e020100300506032b657004220420")

STEP_KEYS = {
    "issue": {"issue", "home", "cores", "ttl_s"},
    "connect": {"connect", "to", "worker", "until_refused_s"},
    "run": {"run", "on", "parallel", "unit_s", "background"},
    "await": {"await"},
    "revoke": {"revoke"},
    "status": {"status"},
    "wait_s": {"wait_s"},
    "wait_placed": {"wait_placed", "timeout_s"},
    "edit_source": {"edit_source", "on"},
    "stop_renewing": {"stop_renewing"},
    "await_lapse": {"await_lapse"},
}
OUTCOME_KEYS = {"issues", "connects", "runs", "revokes", "lapses", "replies"}


class Failure(Exception):
    """A scenario failed; the message says what differed."""


def load_scenarios(root):
    scenarios = []
    for entry in sorted(os.listdir(root)):
        if not entry.endswith(".json"):
            continue
        with open(os.path.join(root, entry)) as f:
            doc = json.load(f)
        problem = scenario_problem(entry, doc)
        scenarios.append((doc.get("name", entry), doc, problem))
    return scenarios


def scenario_problem(entry, doc):
    if doc.get("name") != entry[:-5]:
        return f"name {doc.get('name')!r} differs from the file name"
    for key in ("why", "grant", "steps", "outcome"):
        if key not in doc:
            return f"no '{key}'"
    if not isinstance(doc["grant"].get("cores"), int) or not isinstance(doc["grant"].get("ttl_s"), int):
        return "grant needs integer cores and ttl_s"
    for step in doc["steps"]:
        kind = next((k for k in STEP_KEYS if k in step), None)
        if kind is None:
            return f"step {step} is of no known kind"
        extra = set(step) - STEP_KEYS[kind]
        if extra:
            return f"step {step} has unknown keys {sorted(extra)}"
    extra = set(doc["outcome"]) - OUTCOME_KEYS
    if extra:
        return f"outcome has unknown keys {sorted(extra)}"
    return None


class Issuer:
    def __init__(self, command, state_dir, xcom):
        self.argv = shlex.split(command)
        self.env = dict(os.environ, XCOM_GRANT_STATE_DIR=state_dir, XCOM_GRANT_XCOM=xcom)
        self.replies = []

    def call(self, request):
        request = dict(request, xcom_grant=CONTRACT)
        try:
            done = subprocess.run(
                self.argv,
                input=json.dumps(request),
                capture_output=True,
                text=True,
                env=self.env,
                timeout=ISSUER_TIMEOUT_S,
            )
        except subprocess.TimeoutExpired:
            raise Failure(f"the issuer gave no answer to {request['op']} in {ISSUER_TIMEOUT_S} s")
        if done.returncode != 0:
            raise Failure(
                f"the issuer failed on {request['op']} (exit {done.returncode}): {done.stderr.strip()[-300:]}"
            )
        try:
            reply = json.loads(done.stdout)
        except ValueError:
            raise Failure(f"the issuer's reply to {request['op']} is not JSON: {done.stdout[:200]!r}")
        if not isinstance(reply, dict):
            raise Failure(f"the issuer's reply to {request['op']} is not an object")
        self.replies.append((request["op"], reply))
        return reply


def parse_utc(text):
    """Seconds since the epoch of an RFC 3339 UTC time with a `Z`, or None."""
    match = re.fullmatch(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(\.\d+)?Z", text) if isinstance(text, str) else None
    if match is None:
        return None
    try:
        moment = datetime.datetime.strptime(match.group(1), "%Y-%m-%dT%H:%M:%S")
    except ValueError:  # the shape of a time with no such date, as month 13
        return None
    return moment.replace(tzinfo=datetime.timezone.utc).timestamp() + float(match.group(2) or 0)


def renew_problem(reply, asked, ttl_s, previous):
    """What is wrong with a `renew` answer to a holder that still holds the grant, or None.

    `asked` is the (sent, answered) epoch times of the renew: the issuer set
    expires_at at some instant between them."""
    sent, answered = asked
    if "error" in reply:
        return f"renew answered an error while the holder held the grant: {reply['error']}"
    if reply.get("state") != "granted":
        return f"renew answered state {reply.get('state')!r} while the holder held the grant"
    extra, missing = set(reply) - RENEW_KEYS, RENEW_KEYS - set(reply)
    if extra or missing:
        return f"renew reply keys: extra {sorted(extra)}, missing {sorted(missing)}"
    expires = parse_utc(reply["expires_at"])
    if expires is None:
        return f"renew answered expires_at {reply['expires_at']!r}, not RFC 3339 UTC with a Z"
    if previous is not None and expires < previous:
        return f"renew moved expires_at earlier, to {reply['expires_at']}"
    if expires < sent + ttl_s - RENEW_SLACK_S:
        return (f"renew answered expires_at {reply['expires_at']}, {expires - sent:.0f} s after it was sent; "
                f"the lease is {ttl_s} s")
    if expires > answered + ttl_s + RENEW_SLACK_S:
        return (f"renew answered expires_at {reply['expires_at']}, {expires - answered:.0f} s after its answer; "
                f"the lease is {ttl_s} s")
    return None


class Holder:
    """The runner as the holder of one grant: a renew every ttl_s/3 until stopped.

    The first wrong answer ends the renewing and is kept as the problem, which
    fails the scenario when it is checked."""

    def __init__(self, issuer, grant_id, ttl_s, expires_at):
        self.issuer, self.grant_id, self.ttl_s = issuer, grant_id, ttl_s
        self.expires_at = expires_at
        self.problem = None
        self.renewals = 0
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self.renew_until_stopped, daemon=True)
        self.thread.start()

    def renew_until_stopped(self):
        # An error here ends only this thread, so every one is kept as the
        # problem; otherwise the scenario passes with nobody renewing.
        try:
            self.renew_each_interval()
        except Failure as e:
            self.problem = f"renew {self.renewals + 1}: {e}"
        except Exception as e:  # noqa: BLE001
            self.problem = f"renew {self.renewals + 1}: the runner failed on the answer: {e!r}"

    def renew_each_interval(self):
        # Each renew is due ttl_s/3 after the one before was sent, however long
        # its answer took, so a slow issuer still gets every try before the lapse.
        due = time.monotonic() + self.ttl_s / 3
        while not self.stopping.wait(max(0.0, due - time.monotonic())):
            due = time.monotonic() + self.ttl_s / 3
            sent = time.time()
            reply = self.issuer.call({"op": "renew", "grant_id": self.grant_id})
            problem = renew_problem(reply, (sent, time.time()), self.ttl_s, self.expires_at)
            if problem:
                raise Failure(problem)
            self.expires_at = parse_utc(reply["expires_at"])
            self.renewals += 1

    def stop(self):
        """Stop renewing. A renew already sent is waited for, so expires_at is the last one answered."""
        self.stopping.set()
        self.thread.join()

    @property
    def renewing(self):
        return self.thread.is_alive()


class Xcom:
    """The xcom under test, run as one identity."""

    def __init__(self, binary, work):
        self.binary = binary
        self.work = work
        self.config = os.path.join(work, "config")
        os.makedirs(self.config, exist_ok=True)

    def state(self, who):
        return os.path.join(self.work, "id", who)

    def env(self, who):
        env = {k: v for k, v in os.environ.items() if k != "XCOM_WORKER_SOURCE"}
        env.update(XCOM_STATE_DIR=self.state(who), XDG_CONFIG_HOME=self.config)
        return env

    def command(self, who, *args, timeout=30):
        return subprocess.run(
            [self.binary, *args], capture_output=True, text=True, env=self.env(who), timeout=timeout
        )

    def device_id(self, who):
        done = self.command(who, "id")
        if done.returncode != 0:
            raise Failure(f"xcom id as {who} failed: {done.stderr.strip()}")
        return done.stdout.strip()

    def trust_worker(self, who, device_id):
        name = "w-" + re.sub(r"[^A-Za-z0-9]", "", device_id)[:12]
        # The issuer under test supplies device_id, so options go first and `--` ends them.
        done = self.command(who, "trust", "add", "--name", name, "--role", "worker", "--", device_id)
        if done.returncode != 0:
            raise Failure(f"xcom trust add as {who} failed: {done.stderr.strip()}")

    def doctor(self, who, endpoint):
        done = self.command(who, "doctor", f"tls:{endpoint}", "--json")
        try:
            checks = json.loads(done.stdout)["hosts"][0]["checks"]
        except (ValueError, KeyError, IndexError):
            raise Failure(f"xcom doctor gave no report: {done.stdout[:200]!r} {done.stderr.strip()[-200:]}")
        return {c["check"]: c for c in checks}


def classify(checks):
    """What a `connect` came to, from the checks of `xcom doctor tls:...`."""
    if checks["tls_reachable"]["status"] != "pass":
        return "unreachable"
    session = checks["tls_session"]
    if session["status"] == "pass":
        return "accepted"
    if "refused this machine" in session["detail"]:
        return "access_denied"
    return f"error ({session['detail'][:120]})"


def digest_of(lines):
    return hashlib.sha256("\n".join(sorted(lines)).encode()).hexdigest()[:16]


class Scenario:
    def __init__(self, doc, issuer, xcom, work):
        self.doc, self.issuer, self.xcom, self.work = doc, issuer, xcom, work
        self.grants = {}
        self.holders = {}
        self.issues, self.connects, self.runs, self.revokes, self.lapses = [], [], [], [], []
        self.background = {}
        self.edits = {}
        self.baselines = {}
        self.ws = os.path.join(work, "ws")
        os.makedirs(self.ws)
        self.unit = os.path.join(self.ws, "unit.sh")
        shutil.copy(UNIT, self.unit)

    def play(self):
        try:
            for step in self.doc["steps"]:
                kind = next(k for k in STEP_KEYS if k in step)
                getattr(self, "step_" + kind)(step)
        finally:
            self.end_grants()
        self.check_outcome()

    def first_grant(self):
        if not self.grants:
            raise Failure(f"no issue granted, so the step has no grant: issues {self.issues}")
        return next(iter(self.grants))

    def grant_named(self, name):
        name = name or self.first_grant()
        if name not in self.grants:
            raise Failure(f"the scenario uses grant '{name}' before it is issued")
        return self.grants[name]

    def step_issue(self, step):
        name = step["issue"]
        previous = self.grants.get(name)
        body = {
            "home_device_id": self.xcom.device_id(step["home"]),
            "cores": step.get("cores", self.doc["grant"]["cores"]),
            "ttl_s": step.get("ttl_s", self.doc["grant"]["ttl_s"]),
        }
        request_id = previous["request_id"] if previous else f"{self.doc['name']}-{name}-{uuid.uuid4().hex[:8]}"
        reply = self.issuer.call(dict(body, op="issue", request_id=request_id))
        if "error" in reply:
            error = reply["error"]
            self.issues.append({"error": error.get("code") if isinstance(error, dict) else None})
            return
        check_grant_reply(reply)
        self.issues.append({"ok": True, "grant_id": reply["grant_id"]})
        self.grants[name] = {
            "request_id": request_id,
            "grant_id": reply["grant_id"],
            "home": step["home"],
            "reply": reply,
        }
        if name not in self.holders:
            self.holders[name] = Holder(self.issuer, reply["grant_id"], body["ttl_s"], parse_utc(reply["expires_at"]))

    def endpoint(self, grant, index):
        try:
            worker = grant["reply"]["workers"][index]
        except IndexError:
            raise Failure(f"the grant has no worker {index}")
        return worker, f"{worker['addresses'][0]}:{worker['tls_port']}"

    def step_connect(self, step):
        grant = self.grant_named(step.get("to"))
        worker, endpoint = self.endpoint(grant, step.get("worker", 0))
        who = step["connect"]
        self.xcom.trust_worker(who, worker["device_id"])
        deadline = time.monotonic() + step.get("until_refused_s", 0)
        while True:
            result = classify(self.xcom.doctor(who, endpoint))
            if result != "accepted" or time.monotonic() >= deadline:
                break
            time.sleep(0.5)
        self.connects.append(result)

    def source_workers(self, grant):
        workers = json.loads(json.dumps(grant["reply"]["workers"]))
        for edit in self.edits.get(id(grant), []):
            workers[edit["worker"]]["device_id"] = self.xcom.device_id(edit["device_id"])
        return workers

    def step_edit_source(self, step):
        grant = self.grant_named(step.get("on"))
        self.edits.setdefault(id(grant), []).append(step["edit_source"])

    def baseline(self, units, seconds):
        """The sorted lines of a home-only run; the digest does not depend on the wait."""
        done = subprocess.run(
            ["bash", "-c", RUN_SCRIPT, "bash", str(units), str(units), self.unit, "0"],
            capture_output=True,
            text=True,
            env=dict(os.environ, RUSTC_WRAPPER="/usr/bin/env"),
            cwd=self.ws,
        )
        if done.returncode != 0:
            raise Failure(f"the home-only run failed: {done.stderr.strip()[-200:]}")
        return digest_of(done.stdout.splitlines())

    def step_run(self, step):
        grant = self.grant_named(step.get("on"))
        units = step["run"]
        parallel = step.get("parallel", units)
        seconds = step.get("unit_s", 2)
        who = grant["home"]
        workers = self.source_workers(grant)
        for device_id in [w["device_id"] for w in workers] + [w["device_id"] for w in grant["reply"]["workers"]]:
            self.xcom.trust_worker(who, device_id)
        n = len(self.runs) + len(self.background)
        source = os.path.join(self.work, f"workers-{n}.json")
        with open(source, "w") as f:
            json.dump({"workers": workers, "pending": False}, f)
        log = os.path.join(self.work, f"run-{n}.jsonl")
        out = os.path.join(self.work, f"run-{n}.out")
        err = os.path.join(self.work, f"run-{n}.err")
        events = os.path.join(self.work, f"run-{n}.events")
        argv = [
            self.xcom.binary, "run", "--source", f"cat {shlex.quote(source)}", "--place", "remote", "--fallback-home",
            "--log", log, "--events", events, "--program", self.unit, "--",
            "bash", "-c", RUN_SCRIPT, "bash", str(units), str(parallel), self.unit, str(seconds),
        ]
        process = subprocess.Popen(
            argv, cwd=self.ws, env=self.xcom.env(who), stdout=open(out, "w"), stderr=open(err, "w")
        )
        run = {"process": process, "out": out, "err": err, "log": log, "events": events, "units": units, "seconds": seconds,
               "expect": self.baseline(units, seconds)}
        if "background" in step:
            self.background[step["background"]] = run
        else:
            self.runs.append(self.finish(run))

    def step_await(self, step):
        name = step["await"]
        if name not in self.background:
            raise Failure(f"await '{name}': no such background run")
        self.runs.append(self.finish(self.background.pop(name)))

    def finish(self, run):
        try:
            code = run["process"].wait(timeout=300)
        except subprocess.TimeoutExpired:
            run["process"].kill()
            raise Failure("xcom run did not end in 300 s")
        with open(run["out"]) as f:
            lines = f.read().splitlines()
        with open(run["err"]) as f:
            stderr = f.read()
        return {"exit": code, "digest": digest_of(lines), "expect": run["expect"], "lines": len(lines),
                "units": run["units"], "log": read_log(run["log"]), "stderr": stderr}

    def holder_of(self, name):
        self.grant_named(name)
        if name not in self.holders:
            raise Failure(f"the runner holds no grant '{name}'")
        return self.holders[name]

    def step_stop_renewing(self, step):
        self.holder_of(step["stop_renewing"]).stop()

    def step_await_lapse(self, step):
        """Wait for a grant nobody renews to end, up to SETTLE_S + RENEW_SLACK_S after its last expires_at.

        after_s is taken when the status that answered `stopped` was sent, so a
        slow answer does not count against the issuer's stop."""
        name = step["await_lapse"]
        holder = self.holder_of(name)
        if holder.renewing:
            raise Failure(f"await_lapse '{name}': the runner still renews it; put a stop_renewing first")
        if holder.expires_at is None:
            raise Failure(f"await_lapse '{name}': the issuer answered no expires_at that the runner can read")
        grant = self.grants[name]
        deadline = holder.expires_at + SETTLE_S + RENEW_SLACK_S
        while True:
            sent = time.time()
            reply = self.issuer.call({"op": "status", "grant_id": grant["grant_id"]})
            if reply.get("state") == "stopped" or time.time() >= deadline:
                self.lapses.append({"final": reply.get("state"), "after_s": sent - holder.expires_at})
                return
            time.sleep(max(0.0, min(0.5, deadline - time.time())))

    def step_revoke(self, step):
        name = step["revoke"]
        grant = self.grant_named(name)
        if name in self.holders:
            self.holders[name].stop()
        reply = self.issuer.call({"op": "revoke", "grant_id": grant["grant_id"]})
        if "error" in reply:
            raise Failure(f"revoke gave an error: {reply['error']}")
        state = reply.get("state")
        if state not in REVOKE_STATES:
            raise Failure(f"revoke gave state {state!r}; the contract allows {sorted(REVOKE_STATES)}")
        self.revokes.append({"state": state, "final": self.settle(grant)})

    def settle(self, grant):
        """The state `status` gives once it stops changing, within SETTLE_S."""
        deadline = time.monotonic() + SETTLE_S
        while True:
            reply = self.issuer.call({"op": "status", "grant_id": grant["grant_id"]})
            if reply.get("state") == "stopped" or time.monotonic() >= deadline:
                return reply.get("state")
            time.sleep(0.5)

    def step_status(self, step):
        grant = self.grant_named(step["status"])
        reply = self.issuer.call({"op": "status", "grant_id": grant["grant_id"]})
        if "state" not in reply:
            raise Failure(f"status gave no state: {reply}")

    def step_wait_placed(self, step):
        """Wait until the background run has a process running on a worker."""
        name = step["wait_placed"]
        if name not in self.background:
            raise Failure(f"wait_placed '{name}': no such background run")
        run = self.background[name]
        limit = step.get("timeout_s", PLACED_TIMEOUT_S)
        deadline = time.monotonic() + limit
        while not started_remote(run["events"]):
            if run["process"].poll() is not None:
                raise Failure(f"the run '{name}' ended before any process was placed")
            if time.monotonic() >= deadline:
                raise Failure(f"nothing was placed within {limit} s of the start of run '{name}'")
            time.sleep(0.2)

    def step_wait_s(self, step):
        time.sleep(step["wait_s"])

    def end_grants(self):
        for holder in self.holders.values():
            holder.stop()
        for name, run in list(self.background.items()):
            run["process"].kill()
        for grant in self.grants.values():
            try:
                self.issuer.call({"op": "revoke", "grant_id": grant["grant_id"]})
            except Failure:
                pass

    def check_outcome(self):
        outcome = self.doc["outcome"]
        for name, holder in self.holders.items():
            if holder.problem:
                raise Failure(f"grant '{name}': {holder.problem}")
        for key, got in (("issues", self.issues), ("connects", self.connects), ("runs", self.runs), ("revokes", self.revokes),
                         ("lapses", self.lapses)):
            if key in outcome:
                expect_list(key, outcome[key], got)
        if outcome.get("replies") == "contract_only":
            check_replies(self.issuer.replies)


def expect_list(key, wanted, got):
    if len(wanted) != len(got):
        raise Failure(f"{key}: the scenario wants {len(wanted)}, the run made {len(got)}")
    for i, (want, have) in enumerate(zip(wanted, got)):
        problem = {"issues": issue_problem, "connects": connect_problem, "runs": run_problem, "revokes": revoke_problem,
                   "lapses": lapse_problem}[key](want, have, got)
        if problem:
            raise Failure(f"{key}[{i}]: {problem}")


def issue_problem(want, have, all_):
    if "error" in want:
        return None if have.get("error") == want["error"] else f"wanted error {want['error']!r}, got {have}"
    if not have.get("ok"):
        return f"wanted a grant, got {have}"
    if "same_grant_as" in want and have["grant_id"] != all_[want["same_grant_as"]].get("grant_id"):
        return f"wanted the grant of issue {want['same_grant_as']}, got a different one"
    if "distinct_grant_from" in want and have["grant_id"] == all_[want["distinct_grant_from"]].get("grant_id"):
        return "wanted a grant of its own, got one already issued"
    return None


def connect_problem(want, have, _all):
    ok = have in ("access_denied", "unreachable") if want == "refused" else have == want
    return None if ok else f"wanted {want}, got {have}"


def run_problem(want, have, _all):
    if have["exit"] != want["exit"]:
        return f"exit {have['exit']}, wanted {want['exit']}: {have['stderr'].strip()[-300:]}"
    if want.get("digest") == "home_only" and have["digest"] != have["expect"]:
        return f"output digest {have['digest']} differs from the home-only run's {have['expect']} ({have['lines']} of {have['units']} lines)"
    log = have["log"]
    remote = [l for l in log if l["placement"] == "remote" and not l["rerun"]]
    reruns = [l for l in log if l["rerun"]]
    placed = [l for l in log if l["placement"] == "remote"]
    if len(placed) < want.get("placed_min", 0):
        # A rerun needs a placed unit to lose. Without one the rerun count is
        # 0 whatever the issuer did at the end, and blaming it is misleading.
        if not placed:
            return f"nothing was placed before the {want.get('ended_by', 'grant ended')}"
        return f"{len(placed)} placed processes, wanted at least {want['placed_min']}"
    for key, count in (("remote", len(remote)), ("rerun", len(reruns))):
        if count < want.get(key + "_min", 0):
            return f"{count} {key} processes, wanted at least {want[key + '_min']}"
        if count > want.get(key + "_max", count):
            return f"{count} {key} processes, wanted at most {want[key + '_max']}"
    if want.get("rerun_reasons") == "link_loss":
        wrong = sorted({l["rerun_reason"] for l in reruns} - LINK_LOSS)
        if wrong:
            return f"rerun reasons {wrong} are not link losses"
    return None


def revoke_problem(want, have, all_):
    if have["final"] != want["final"]:
        return f"ended as {have['final']!r}, wanted {want['final']!r} within {SETTLE_S} s"
    if "same_final_as" in want and have["final"] != all_[want["same_final_as"]]["final"]:
        return "ended differently from the first revoke"
    return None


def lapse_problem(want, have, _all):
    if have["after_s"] < -RENEW_SLACK_S:
        return f"the grant was {have['final']!r} {-have['after_s']:.0f} s before its expires_at, with no revoke"
    if have["final"] == "stopped" and have["after_s"] > SETTLE_S + RENEW_SLACK_S:
        return f"the grant was 'stopped' {have['after_s']:.0f} s after its expires_at, wanted within {SETTLE_S} s"
    if have["final"] != want["final"]:
        return f"ended as {have['final']!r} {SETTLE_S} s after its expires_at, wanted {want['final']!r} by then"
    return None


def started_remote(path):
    """True once the events file holds a `process_started` on a worker (docs/spec/events.md)."""
    try:
        with open(path) as f:
            text = f.read()
    except FileNotFoundError:
        return False
    for raw in text.splitlines():
        try:
            event = json.loads(raw)
        except ValueError:
            continue  # a line still being written
        if event.get("event") == "process_started" and event.get("placement") == "remote":
            return True
    return False


def read_log(path):
    lines = []
    with open(path) as f:
        for text in f:
            line = json.loads(text)
            if line.get("v") != 1:
                raise Failure(f"a run log line has v={line.get('v')!r}, wanted 1 (docs/spec/run-log.md)")
            lines.append(line)
    return lines


def check_grant_reply(reply):
    if "error" in reply:
        return
    extra = set(reply) - GRANT_KEYS
    missing = GRANT_KEYS - set(reply)
    if extra or missing:
        raise Failure(f"issue reply keys: extra {sorted(extra)}, missing {sorted(missing)}")
    if reply["state"] != "granted":
        raise Failure(f"issue gave state {reply['state']!r}, wanted 'granted'")
    if not reply["workers"]:
        raise Failure("a granted reply holds no workers")
    for worker in reply["workers"]:
        extra, missing = set(worker) - WORKER_KEYS, WORKER_KEYS - set(worker)
        if extra or missing:
            raise Failure(f"worker keys: extra {sorted(extra)}, missing {sorted(missing)}")


def allowed_keys(op, reply):
    """The keys the contract allows in this op's reply, chosen by the op and not by what the reply holds."""
    if "error" in reply:
        return ERROR_KEYS
    if op == "issue":
        return GRANT_KEYS
    if op == "renew" and reply.get("state") == "granted":
        return RENEW_KEYS
    return STATE_KEYS


def check_replies(replies):
    """`replies` holds (op, reply) for every call of the scenario."""
    for op, reply in replies:
        extra = set(reply) - allowed_keys(op, reply)
        if extra:
            raise Failure(f"a {op} reply holds keys outside the contract: {sorted(extra)}")
        for worker in reply.get("workers", []):
            if set(worker) - WORKER_KEYS:
                raise Failure(f"a worker holds keys outside the contract: {sorted(set(worker) - WORKER_KEYS)}")
        for text in strings(reply):
            if holds_pkcs8(text):
                raise Failure(f"a reply value decodes as a PKCS#8 private key: {text[:40]!r}")


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


def holds_pkcs8(text):
    if "PRIVATE KEY" in text:
        return True
    candidates = []
    for decode in (bytes.fromhex, base64.b64decode, base64.urlsafe_b64decode):
        try:
            candidates.append(decode(text + "=" * (-len(text) % 4) if decode is not bytes.fromhex else text))
        except (ValueError, binascii.Error):
            pass
    return any(PKCS8_ED25519 in raw for raw in candidates)


RUN_SCRIPT = 'seq 0 $(($1 - 1)) | xargs -P "$2" -I{} "$RUSTC_WRAPPER" "$3" {} "$4"'


def contract_problem(issuer):
    """Why the issuer cannot be tested for CONTRACT, or None.

    It asks `status` of a grant no issuer has: an issuer of CONTRACT answers
    not_found, and one that does not know the number answers refused. Without
    this, an issuer of contract 1 fails every scenario with its first issue."""
    try:
        reply = issuer.call({"op": "status", "grant_id": "xcom-grant-contract-probe"})
    except Failure as e:
        return f"the issuer failed the contract probe: {e}"
    error = reply.get("error")
    if isinstance(error, dict) and error.get("code") == "refused":
        return (f"the issuer refuses xcom_grant {CONTRACT} ({error.get('message')!r}); this profile tests contract "
                f"{CONTRACT}, which adds renew (docs/spec/grant-profile.md, \"Contract versions\")")
    return None


def probe_issuer(args, root):
    """The issuer, with a state directory of its own, for contract_problem."""
    probe = os.path.join(root, "contract-probe")
    os.makedirs(probe, exist_ok=True)
    return Issuer(args.issuer, probe, os.path.abspath(args.xcom))


def run_all(args):
    scenarios = load_scenarios(args.scenarios)
    if args.only:
        scenarios = [s for s in scenarios if s[0] in args.only]
    if not scenarios:
        print("no scenario to run", file=sys.stderr)
        return 2
    if args.validate:
        failed = 0
        for name, _doc, problem in scenarios:
            print(("PASS " if problem is None else "FAIL ") + name + ("" if problem is None else f": {problem}"))
            failed += problem is not None
        print(f"{len(scenarios)} cases: {len(scenarios) - failed} passed, {failed} failed")
        return 0 if failed == 0 else 1
    if sys.platform != "linux":
        print("the grant profile runs on Linux only: a placed process needs bwrap and FUSE", file=sys.stderr)
        return 2
    root = args.work or tempfile.mkdtemp(prefix="xcom-grant-")
    problem = contract_problem(probe_issuer(args, root))
    if problem:
        print(problem, file=sys.stderr)
        if not args.keep and not args.work:
            shutil.rmtree(root, ignore_errors=True)
        return 2
    failed = 0
    for name, doc, problem in scenarios:
        started = time.monotonic()
        try:
            if problem:
                raise Failure(problem)
            play_scenario(doc, args, os.path.join(root, name))
            print(f"PASS {name} ({time.monotonic() - started:.1f} s)", flush=True)
        except Failure as e:
            failed += 1
            print(f"FAIL {name}: {e}", flush=True)
    print(f"{len(scenarios)} cases: {len(scenarios) - failed} passed, {failed} failed")
    if not args.keep and not args.work:
        shutil.rmtree(root, ignore_errors=True)
    return 0 if failed == 0 else 1


def play_scenario(doc, args, work):
    os.makedirs(work, exist_ok=True)
    xcom = Xcom(os.path.abspath(args.xcom), os.path.dirname(work))
    for who in IDENTITIES:
        xcom.device_id(who)
    issuer_state = os.path.join(work, "issuer")
    os.makedirs(issuer_state)
    issuer = Issuer(args.issuer, issuer_state, xcom.binary)
    Scenario(doc, issuer, xcom, work).play()


def main(argv):
    parser = argparse.ArgumentParser(description="Run the xcom grant conformance profile.")
    parser.add_argument("--issuer", help="the issuer command; it reads one request on stdin and writes one reply")
    parser.add_argument("--xcom", help="the xcom binary under test")
    parser.add_argument("--only", action="append", help="run only the scenario of this name; repeat for more")
    parser.add_argument("--keep", action="store_true", help="keep the work directory")
    parser.add_argument("--work", help="a work directory to use and keep; the identities are in WORK/id")
    parser.add_argument("--validate", action="store_true", help="check the scenario files and run nothing")
    parser.add_argument("scenarios", nargs="?", default=DEFAULT_DIR)
    args = parser.parse_args(argv)
    if not args.validate and not (args.issuer and args.xcom):
        parser.error("--issuer and --xcom are required")
    return run_all(args)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
