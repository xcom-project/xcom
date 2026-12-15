"""The reference issuer of the xcom grant profile.

Usage: python3 -I local_issuer.py        (one request on stdin, one reply on stdout)
       python3 -I local_issuer.py --watch STATE_DIR GRANT_ID   (started by issue)

It grants workers on this box and needs no broker: for each grant it starts
`xcom serve` on a loopback port, with a state directory of its own whose trust
store holds the grant's home and no other device. Each call is a process of
its own, so an issue also starts a watchdog that stops the workers when the
grant lapses, `ttl_s` after the issue or the last renew. `timeout` ends a
worker at LIMIT_S whatever happens. docs/spec/grant-profile.md defines the
contract.

Env: XCOM_GRANT_STATE_DIR (where it keeps its records), XCOM_GRANT_XCOM (the
xcom binary). Linux only.
"""

import contextlib
import fcntl
import hashlib
import json
import os
import platform
import signal
import subprocess
import sys
import time
import uuid

CONTRACTS = (1, 2)
TTL_RANGE = range(60, 3601)
CORES_MAX = 32
CORES_PER_WORKER = 8
WORKERS_MAX = 4
START_S = 10
STOP_TERM_S = 5
STOP_KILL_S = 2
GRACE_S = 15
# This issuer's own limit on a grant's whole life; a renew does not pass it.
LIMIT_S = 3600
# How often the watchdog looks at the record when the lapse is not yet near.
WATCH_EVERY_S = 1.0


def homes_to_trust(home_device_id):
    """The devices a grant's workers admit. The grant's home, and nobody else."""
    return [home_device_id]


def utc(epoch):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))


def refusal(code, message):
    return {"error": {"code": code, "message": message}}


class Store:
    """The records, under two locks.

    `records()` guards the grant records and is held only for short work, so a
    watchdog's look at its grant never waits on an issue that starts workers.
    `requests()` lets one issue run at a time, so one request_id gives one grant.
    A call that takes both takes `requests()` first."""

    def __init__(self, root):
        self.root = root
        os.makedirs(os.path.join(root, "requests"), exist_ok=True)
        os.makedirs(os.path.join(root, "grants"), exist_ok=True)

    @contextlib.contextmanager
    def locked(self, name):
        with open(os.path.join(self.root, name), "w") as f:
            fcntl.flock(f, fcntl.LOCK_EX)
            yield

    def records(self):
        return self.locked("lock")

    def requests(self):
        return self.locked("issue.lock")

    def request_path(self, request_id):
        return os.path.join(self.root, "requests", hashlib.sha256(request_id.encode()).hexdigest())

    def grant_dir(self, grant_id):
        return os.path.join(self.root, "grants", grant_id)

    def load(self, grant_id):
        try:
            with open(os.path.join(self.grant_dir(grant_id), "record.json")) as f:
                return json.load(f)
        except (FileNotFoundError, ValueError):
            return None

    def save(self, record):
        path = os.path.join(self.grant_dir(record["grant_id"]), "record.json")
        with open(path + ".tmp", "w") as f:
            json.dump(record, f)
        os.replace(path + ".tmp", path)


def group_alive(pid):
    try:
        os.killpg(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def wait_gone(pids, seconds):
    deadline = time.monotonic() + seconds
    while any(group_alive(p) for p in pids):
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.1)
    return True


def signal_groups(pids, signo):
    for pid in pids:
        try:
            os.killpg(pid, signo)
        except ProcessLookupError:
            pass


def current_state(record):
    """The grant's state from what is running now."""
    if record["state"] in ("unplaced", "stopped"):
        return record["state"]
    alive = any(group_alive(p) for p in record["pids"])
    if not alive:
        return "stopped"
    if time.time() < record["expires_epoch"]:
        return "granted"
    return "stopping"


def observed_state(store, record):
    """current_state, saving `stopped` once it is seen.

    A group id can be reused once every process of the group is gone, so no
    call may signal the recorded ids after that; a saved `stopped` stops them."""
    state = current_state(record)
    if state == "stopped" and record["state"] != "stopped":
        record["state"] = "stopped"
        store.save(record)
    return state


def worker_reply(record):
    return {
        "grant_id": record["grant_id"],
        "state": current_state(record),
        "expires_at": utc(record["expires_epoch"]),
        "workers": record["workers"],
    }


def read_listening(path, process):
    """The first line `xcom serve --json` prints, or None if it does not come."""
    deadline = time.monotonic() + START_S
    while time.monotonic() < deadline:
        with open(path) as f:
            line = f.readline()
        if line.endswith("\n"):
            return json.loads(line)
        if process.poll() is not None:
            return None
        time.sleep(0.05)
    return None


def start_worker(xcom, folder, home_ids):
    os.makedirs(folder, mode=0o700)
    state = os.path.join(folder, "state")
    env = dict(os.environ, XCOM_STATE_DIR=state)
    for n, home in enumerate(home_ids):
        subprocess.run(
            [xcom, "trust", "add", "--name", f"home{n}", "--role", "home", "--", home],
            env=env, check=True, capture_output=True,
        )
    out = os.path.join(folder, "serve.out")
    process = subprocess.Popen(
        ["timeout", "-s", "INT", "-k", str(GRACE_S), str(LIMIT_S),
         xcom, "serve", "--listen", "127.0.0.1:0", "--json", "--no-mdns", "--max-sessions", "4"],
        env=env, stdin=subprocess.DEVNULL, stdout=open(out, "w"),
        stderr=open(os.path.join(folder, "serve.err"), "w"), start_new_session=True,
    )
    listening = read_listening(out, process)
    if listening is None:
        signal_groups([process.pid], signal.SIGKILL)
        return None
    return process.pid, listening


def issue(store, request, xcom):
    body = {k: request.get(k) for k in ("home_device_id", "cores", "ttl_s")}
    request_id = request.get("request_id")
    if not isinstance(request_id, str) or not request_id:
        return refusal("refused", "request_id must be a non-empty string")
    if not isinstance(body["home_device_id"], str) or not body["home_device_id"]:
        return refusal("refused", "home_device_id must be a device ID")
    if not isinstance(body["cores"], int) or not 1 <= body["cores"] <= CORES_MAX:
        return refusal("refused", f"cores must be 1 to {CORES_MAX}")
    if not isinstance(body["ttl_s"], int) or body["ttl_s"] not in TTL_RANGE:
        return refusal("refused", f"ttl_s must be {TTL_RANGE.start} to {TTL_RANGE.stop - 1}")
    seen = store.request_path(request_id)
    if os.path.exists(seen):
        with open(seen) as f:
            earlier = json.load(f)
        if earlier["body"] != body:
            return refusal("conflict", "request_id was used with other cores, ttl_s or home_device_id")
        with store.records():
            return worker_reply(store.load(earlier["grant_id"]))
    return start_grant(store, request_id, body, xcom, seen)


def start_grant(store, request_id, body, xcom, seen):
    grant_id = "lg-" + uuid.uuid4().hex[:12]
    folder = store.grant_dir(grant_id)
    count = min(-(-body["cores"] // CORES_PER_WORKER), WORKERS_MAX)
    each = -(-body["cores"] // count)
    homes = homes_to_trust(body["home_device_id"])
    started, workers, pids = [], [], []
    now = time.time()
    for i in range(count):
        result = start_worker(xcom, os.path.join(folder, f"w{i + 1}"), homes)
        if result is None:
            continue
        pid, listening = result
        pids.append(pid)
        workers.append({
            "name": f"w{i + 1}",
            "addresses": [listening["listening"].rsplit(":", 1)[0]],
            "tls_port": int(listening["listening"].rsplit(":", 1)[1]),
            "device_id": listening["device_id"],
            "arch": platform.machine(),
            "cores": each,
        })
    record = {
        "grant_id": grant_id, "request_id": request_id, "body": body, "pids": pids,
        "workers": workers, "expires_epoch": now + body["ttl_s"], "limit_epoch": now + LIMIT_S,
        "state": "granted" if workers else "unplaced",
    }
    with store.records():
        store.save(record)
    if pids:
        watch_or_stop(store, record)
    # Only a grant with a watchdog is recorded under its request_id; a retry
    # after a failure above starts a new grant.
    with open(seen, "w") as f:
        json.dump({"grant_id": grant_id, "body": body}, f)
    return worker_reply(record)


def watch_or_stop(store, record):
    """Start the grant's watchdog; if it cannot start, stop the workers and fail the call."""
    try:
        start_watchdog(store.root, record["grant_id"])
    except OSError:
        stop_workers(record["pids"])
        record["state"] = "stopped"
        with store.records():
            store.save(record)
        raise


def start_watchdog(root, grant_id):
    # Its own session and no inherited pipe: the runner reads this call's stdout
    # to the end, and the watchdog lives past the call.
    subprocess.Popen(
        [sys.executable, "-I", os.path.abspath(__file__), "--watch", root, grant_id],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        start_new_session=True,
    )


def lapse_due(root, grant_id):
    """The seconds until the grant lapses, 0 if it has, or None once its workers or records are gone.

    It reads under the store's lock, so a renew either lands before this look
    or finds the grant past its expires_at and does not extend it."""
    if not os.path.isdir(root):
        return None
    store = Store(root)
    with store.records():
        record = store.load(grant_id)
        if record is None or observed_state(store, record) in ("stopped", "unplaced"):
            return None
        return max(0.0, record["expires_epoch"] - time.time())


def stop_workers(pids):
    signal_groups(pids, signal.SIGTERM)
    if not wait_gone(pids, STOP_TERM_S):
        signal_groups(pids, signal.SIGKILL)
    return wait_gone(pids, STOP_KILL_S)


def watch(root, grant_id):
    """Stop the grant's workers when it lapses; end once they are gone."""
    while True:
        due = lapse_due(root, grant_id)
        if due is None:
            return 0
        if due > 0:
            time.sleep(min(due, WATCH_EVERY_S))
            continue
        store = Store(root)
        with store.records():
            pids = store.load(grant_id)["pids"]
        stop_workers(pids)


def revoke(store, request):
    record = store.load(request.get("grant_id"))
    if record is None:
        return refusal("not_found", "no such grant")
    if current_state(record) in ("stopped", "unplaced"):
        return {"state": "stopped"}
    # A revoke ends the lease now, before the stop: a renew cannot extend it,
    # and the watchdog keeps stopping the workers if this stop is not confirmed.
    record["expires_epoch"] = min(record["expires_epoch"], time.time())
    store.save(record)
    if stop_workers(record["pids"]):
        record["state"] = "stopped"
        store.save(record)
        return {"state": "stopped"}
    return {"state": "stop_unknown"}


def status(store, request):
    record = store.load(request.get("grant_id"))
    if record is None:
        return refusal("not_found", "no such grant")
    return {"state": observed_state(store, record)}


def renew(store, request):
    record = store.load(request.get("grant_id"))
    if record is None:
        return refusal("not_found", "no such grant")
    state = current_state(record)
    if state != "granted":
        return {"state": "stopped" if state == "unplaced" else state}
    # A record of the contract 1 issuer has no limit_epoch, and was never renewed.
    limit = record.get("limit_epoch", record["expires_epoch"] - record["body"]["ttl_s"] + LIMIT_S)
    extended = min(time.time() + record["body"]["ttl_s"], limit)
    record["expires_epoch"] = max(record["expires_epoch"], extended)
    store.save(record)
    return {"state": "granted", "expires_at": utc(record["expires_epoch"])}


def handle(request, store, xcom):
    # Contract 1 is contract 2 with no renew, so one set of rules answers both.
    if request.get("xcom_grant") not in CONTRACTS:
        return refusal("refused", "this issuer speaks xcom_grant 1 and 2")
    op = request.get("op")
    if op == "issue":
        with store.requests():
            return issue(store, request, xcom)
    on_record = {"revoke": revoke, "status": status, "renew": renew}.get(op)
    if on_record is None:
        return refusal("refused", f"unknown op {op!r}")
    with store.records():
        return on_record(store, request)


def main():
    if sys.argv[1:2] == ["--watch"]:
        return watch(sys.argv[2], sys.argv[3])
    request = json.load(sys.stdin)
    store = Store(os.environ["XCOM_GRANT_STATE_DIR"])
    print(json.dumps(handle(request, store, os.environ["XCOM_GRANT_XCOM"])))
    return 0


if __name__ == "__main__":
    sys.exit(main())
