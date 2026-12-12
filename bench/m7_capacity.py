"""Capacity O of this box for xcom's processes: thread-equivalents they get.

usage: python3 -I m7_capacity.py [--slots N] [--nice 10] [--secs 0.2] [--pids P,P --window 5]
       python3 -I m7_capacity.py --series STOP_FILE --slots N [--every 30] [--root-file FILE | --agents]
       python3 -I m7_capacity.py --self-test

Design rule 5: when the running processes wait (run time below 0.9 of run
plus wait in /proc/PID/schedstat), O is the thread-equivalents they received.
Otherwise O is the larger of k and the last probe, where the probe is one
spinner per slot for 200 ms at the work's niceness.

Without --pids this runs the probe: SLOTS spinners (default: nproc) at
niceness NICE for SECS. Each spinner reads its own schedstat at both ends of
the window. A spinner that never waited means the box has room for every
slot, so O is SLOTS; otherwise O is the sum of the CPU seconds the spinners
got over the window (what a placed process at that niceness would get).
With --pids it reads those processes' schedstat over --window seconds and
applies the rule, falling back to the probe when they did not wait.

Prints one JSON line:
  {"host", "nproc", "slots", "nice", "secs", "capacity", "source", "run_share",
   "waiting", "probe_capacity", "running": {"k", "received", "run_share"} | null}

--series is the sampler of bench/m7_arms.sh: until STOP_FILE exists it takes a
sample at once and then every 30 s, and prints one JSON line per sample:
  {"t", "O", "nproc", "slots", "spin", "own", "run_share"}
t is seconds since the sampler started. A sample runs the 200 ms probe, one
nice-10 spinner per slot (home nproc - 1, worker nproc). spin is the
thread-equivalents the spinners received and own the thread-equivalents our
own builds received over the same window. O is spin + own, at most nproc:
what the work family gets at nice 10 with the builds on the box.
Our builds are the process trees of the roots: the one pid in --root-file
(read at each sample; the file may appear late), or with --agents the xcom
agents of the `agents` user that started after the sampler (the worker's
placed processes). A tree's CPU is the growth of its members' utime + stime
and cutime + cstime between samples, from /proc/PID/stat in ticks
(growth(), copied from bench/m7_agent_cpu.py), so a process that exits inside the window
still counts. Measured on workstation-a: a 0.1 s orphan burn counted 0.000 s by
two snapshots 0.2 s apart and 0.080 s median by samples 50 ms apart. A
member's CPU after its last sample is lost if it leaves before the next one.
With neither option own is 0.
Overhead: the spinners run 200 ms every 30 s, 0.67 % of one slot-second per
slot-second. The sampler takes one /proc pass at the start, one every 50 ms
during the window (about 0.1 s apart under load, since a pass takes a median
38.5 ms on 473 processes), and one at the end.
"""
import argparse
import json
import os
import pwd
import socket
import sys
import threading
import time
from collections import namedtuple

WAIT_SHARE = 0.9
TICK = os.sysconf("SC_CLK_TCK")
STOP_POLL_S = 0.25
# A 0.1 s orphan burn gets a median 0.080 s from samples this far apart; see the docstring.
SAMPLE_PERIOD_S = 0.05
ORPHAN_WAIT_S = 0.4

Spin = namedtuple("Spin", "slots nice secs")
Owner = namedtuple("Owner", "uid since")
Outcome = namedtuple("Outcome", "good shown")


# Copied from m7_agent_cpu.py: the worker runs this file from stdin, with no sibling to import.
def read_stat(pid):
    try:
        text = open(f"/proc/{pid}/stat").read()
        uid = os.stat(f"/proc/{pid}").st_uid
    except OSError:
        return None
    comm = text[text.index("(") + 1:text.rindex(")")]
    f = text[text.rindex(")") + 2:].split()
    return {"pid": pid, "comm": comm, "ppid": int(f[1]), "uid": uid,
            "own": int(f[11]) + int(f[12]), "reaped": int(f[13]) + int(f[14]),
            "nice": int(f[16]), "start": int(f[19])}


def snapshot():
    procs = {}
    for name in os.listdir("/proc"):
        if name.isdigit():
            s = read_stat(int(name))
            if s:
                procs[s["pid"]] = s
    return procs


def tree(procs, root):
    children = {}
    for p in procs.values():
        children.setdefault(p["ppid"], []).append(p["pid"])
    out, todo = [], [root]
    while todo:
        pid = todo.pop()
        out.append(pid)
        todo.extend(children.get(pid, []))
    return out


def keyed(members):
    """Members by (pid, start), so a reused pid is a new member."""
    return {(m["pid"], m["start"]): m for m in members}


def live_ancestor(prev, now, key):
    """The nearest ancestor of a departed member that is still in the tree."""
    by_pid = {k[0]: k for k in prev}
    while key in prev:
        key = by_pid.get(prev[key]["ppid"])
        if key in now:
            return key
    return None


def growth(prev, now):
    """CPU ticks a tree gained from sample prev to sample now."""
    owed = {}
    for key in prev.keys() - now.keys():
        ancestor = live_ancestor(prev, now, key)
        owed[ancestor] = owed.get(ancestor, 0) + prev[key]["own"] + prev[key]["reaped"]
    total = 0
    for key, m in now.items():
        before = prev.get(key, {"own": 0, "reaped": 0})
        reaped = m["reaped"] - before["reaped"]
        total += m["own"] - before["own"] + max(0, reaped - owed.get(key, 0))
    return total


def burn(cpu_s):
    end = time.process_time() + cpu_s
    while time.process_time() < end:
        pass


def fork_burner(cpu_s):
    """A child that burns cpu_s and exits. Its parent must reap it or exit."""
    pid = os.fork()
    if pid == 0:
        burn(cpu_s)
        os._exit(0)
    return pid


def reap_a_burner():
    os.waitpid(fork_burner(0.6), 0)
    time.sleep(2 * ORPHAN_WAIT_S)


def orphan_a_burner():
    """bwrap --unshare-pid in small: a middle process waits for its child to
    exit but exits without reaping it, so init reaps the child and its CPU
    never reaches the root's cutime."""
    middle = os.fork()
    if middle == 0:
        os.waitid(os.P_PID, fork_burner(0.6), os.WEXITED | os.WNOWAIT)
        os._exit(0)
    os.waitpid(middle, 0)
    time.sleep(2 * ORPHAN_WAIT_S)


def read_schedstat(pid="self"):
    """(run_ns, wait_ns) of a process, or None if it is gone."""
    try:
        with open(f"/proc/{pid}/schedstat") as f:
            run, wait, _slices = f.read().split()
        return int(run), int(wait)
    except (OSError, ValueError):
        return None


def received(window, wall_s):
    """window: [(run_ns, wait_ns) before, (run_ns, wait_ns) after] per process.
    Returns (thread-equivalents received, run share)."""
    run = sum(after[0] - before[0] for before, after in window) / 1e9
    wait = sum(after[1] - before[1] for before, after in window) / 1e9
    share = run / (run + wait) if run + wait > 0 else 1.0
    return run / wall_s, share


def rule(running, probe):
    """O by design rule 5. running is watch()'s dict: what the waiting processes
    got, else the larger of k and the last probe."""
    if running["run_share"] < WAIT_SHARE:
        return running["received"], "running"
    return max(float(running["k"]), probe), "probe"


def probe_capacity(slots, spun):
    """The probe's O from spun = (thread-equivalents, run share) of the spinners.
    If they did not wait, every slot has a thread to itself."""
    got, share = spun
    return (got, "spinners") if share < WAIT_SHARE else (float(slots), "spinners, none waited")


def spin(deadline, out_fd):
    before, t0 = read_schedstat(), time.monotonic()
    while time.monotonic() < deadline:
        pass
    after, wall = read_schedstat(), time.monotonic() - t0
    os.write(out_fd, json.dumps({"before": before, "after": after, "wall": wall}).encode() + b"\n")
    os._exit(0)


def wait_until(done):
    while not done():
        time.sleep(SAMPLE_PERIOD_S)


def run_spinners(plan, meanwhile):
    """One spinner per slot at plan.nice for plan.secs. meanwhile(done) runs while they
    spin and returns once done() is true. Returns the sum of per-spinner (CPU s / own
    wall s) and the run share, both from schedstat."""
    r, w = os.pipe()
    deadline = time.monotonic() + plan.secs
    for _ in range(plan.slots):
        if os.fork() == 0:
            os.close(r)
            os.nice(plan.nice)
            spin(deadline, w)
    os.close(w)
    meanwhile(lambda: time.monotonic() >= deadline)
    for _ in range(plan.slots):
        os.wait()
    with os.fdopen(r) as f:
        rows = [json.loads(line) for line in f if line.strip()]
    got = sum(received([(x["before"], x["after"])], x["wall"])[0] for x in rows)
    share = received([(x["before"], x["after"]) for x in rows], 1.0)[1]
    return got, share


def watch(pids, window_s):
    """What running processes received over the window, from their schedstat."""
    before = {p: read_schedstat(p) for p in pids}
    t0 = time.monotonic()
    time.sleep(window_s)
    wall = time.monotonic() - t0
    pairs = [(before[p], read_schedstat(p)) for p in pids if before[p] and read_schedstat(p)]
    if not pairs:
        return None
    got, share = received(pairs, wall)
    return {"k": len(pairs), "received": round(got, 2), "run_share": round(share, 3)}


def file_roots(path, procs):
    try:
        with open(path) as f:
            pid = int(f.read().strip())
    except (OSError, ValueError):
        return []
    return [pid] if pid in procs else []


def agent_roots(procs, owner):
    """xcom agents of owner.uid that started at or after owner.since, whose parent is
    not xcom (bench/m7_agent_cpu.py picks them the same way)."""
    return [p["pid"] for p in procs.values()
            if p["uid"] == owner.uid and p["comm"] == "xcom" and p["start"] >= owner.since
            and procs.get(p["ppid"], {}).get("comm") != "xcom"]


def sample_capacity(parts, nproc):
    """O of one sample from parts = (spinners' thread-equivalents, builds' CPU s, window s),
    at most nproc."""
    spun, own_s, wall_s = parts
    return min(float(nproc), spun + own_s / wall_s)


def series_roots(args, since):
    if args.root_file:
        return lambda procs: file_roots(args.root_file, procs)
    if args.agents:
        owner = Owner(uid=pwd.getpwnam("agents").pw_uid, since=since)
        return lambda procs: agent_roots(procs, owner)
    return lambda procs: []


def tree_members(procs, root):
    """The members of root's tree that are in procs, as read_stat dicts."""
    return [procs[m] for m in tree(procs, root) if m in procs]


class TreeCpu:
    """CPU ticks of the process trees under find_roots(procs), summed over samples.

    baseline() records the trees without counting them. Each sample() adds
    growth() since the previous one, so a member that leaves between samples
    keeps what it had added. A root that a sample sees for the first time
    counts its whole tree so far.
    """

    def __init__(self, find_roots):
        self.find_roots = find_roots
        self.members = {}
        self.ticks = 0

    def baseline(self):
        procs = snapshot()
        self.members = {root: keyed(tree_members(procs, root)) for root in self.find_roots(procs)}

    def sample(self):
        procs = snapshot()
        for root in self.find_roots(procs):
            now = keyed(tree_members(procs, root))
            self.ticks += growth(self.members.get(root, {}), now)
            self.members[root] = now

    def watch(self, done):
        """Samples every SAMPLE_PERIOD_S until done() is true. The caller takes the last sample."""
        while not done():
            time.sleep(SAMPLE_PERIOD_S)
            self.sample()

    def seconds(self):
        return self.ticks / TICK


def take_sample(plan, tree):
    """One sample: the builds' CPU over the spinners' window."""
    nproc = os.cpu_count()
    t0 = time.monotonic()
    tree.baseline()
    spun, share = run_spinners(plan, tree.watch)
    tree.sample()
    wall = time.monotonic() - t0
    own_s = tree.seconds()
    capacity = sample_capacity((spun, own_s, wall), nproc)
    return {"O": round(capacity, 2), "nproc": nproc, "slots": plan.slots, "spin": round(spun, 2),
            "own": round(own_s / wall, 2), "run_share": round(share, 3)}


def series(args):
    find_roots = series_roots(args, read_stat(os.getpid())["start"])
    plan = Spin(args.slots, args.nice, args.secs)
    start = time.monotonic()
    n = 0
    while not os.path.exists(args.series):
        t = round(time.monotonic() - start, 1)
        print(json.dumps({"t": t, **take_sample(plan, TreeCpu(find_roots))}), flush=True)
        n += 1
        while time.monotonic() - start < n * args.every:
            if os.path.exists(args.series):
                return 0
            time.sleep(min(STOP_POLL_S, max(0.0, start + n * args.every - time.monotonic())))
    return 0


def measure(args):
    nproc = os.cpu_count()
    plan = Spin(args.slots or nproc, args.nice, args.secs)
    got, share = run_spinners(plan, wait_until)
    probe, source = probe_capacity(plan.slots, (got, share))
    out = {"host": socket.gethostname(), "nproc": nproc, "slots": plan.slots, "nice": args.nice, "secs": args.secs,
           "capacity": round(probe, 2), "source": source, "run_share": round(share, 3),
           "waiting": share < WAIT_SHARE, "probe_capacity": round(probe, 2), "running": None}
    pids = [int(p) for p in args.pids.split(",") if p]
    running = watch(pids, args.window) if pids else None
    if running:
        out["running"] = running
        capacity, source = rule(running, probe)
        out["capacity"], out["source"] = round(capacity, 2), source
    return out


def burn_thread(cpu_s):
    end = time.thread_time() + cpu_s
    while time.thread_time() < end:
        pass


def exited(pid):
    """True once pid has exited. It is not reaped, so its last CPU stays readable."""
    return bool(os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT | os.WNOHANG))


def cpu_while(root_body):
    """CPU seconds TreeCpu counts for a forked root that runs root_body and exits."""
    root = os.fork()
    if root == 0:
        root_body()
        os._exit(0)
    tree = TreeCpu(lambda procs: [root])
    tree.baseline()
    tree.watch(lambda: exited(root))
    tree.sample()
    os.waitpid(root, 0)
    return tree.seconds()


def thread_body():
    """Burns 0.3 s in a thread that exits before the root does."""
    worker = threading.Thread(target=burn_thread, args=(0.3,))
    worker.start()
    worker.join()


def same(got, want):
    return Outcome(got == want, f"got {got!r}, want {want!r}")


def within(got, span):
    lo, hi = span
    return Outcome(lo <= got <= hi, f"got {got:.2f} s, want {lo}..{hi}")


def received_checks():
    one_sec = 10 ** 9
    got, share = received([((0, 0), (one_sec, 0)), ((0, 0), (one_sec // 2, one_sec // 2))], 1.0)
    return [
        ("received sums run seconds over the window", same(got, 1.5)),
        ("run share is run over run plus wait", same(share, 1.5 / 2.0)),
        ("an idle process is not waiting", same(received([((5, 5), (5, 5))], 1.0)[1], 1.0)),
    ]


def rule_checks():
    return [
        ("waiting processes: O is what they got",
         same(rule({"k": 8, "received": 3.1, "run_share": 0.6}, 5.0), (3.1, "running"))),
        ("not waiting: the larger of k and the probe, k",
         same(rule({"k": 8, "received": 8.0, "run_share": 0.99}, 5.0), (8.0, "probe"))),
        ("not waiting: the larger of k and the probe, probe",
         same(rule({"k": 2, "received": 2.0, "run_share": 0.99}, 5.0), (5.0, "probe"))),
        ("spinners that waited: O is what they got",
         same(probe_capacity(12, (6.9, 0.5)), (6.9, "spinners"))),
        ("spinners that never waited: O is the slots",
         same(probe_capacity(12, (11.9, 0.99)), (12.0, "spinners, none waited"))),
        ("series O adds the builds to the spinners", same(sample_capacity((4.0, 1.0, 0.5), 12), 6.0)),
        ("series O is at most nproc", same(sample_capacity((11.0, 3.0, 1.0), 12), 12.0)),
    ]


def tree_checks():
    toy = {1: {"pid": 1, "ppid": 0}, 2: {"pid": 2, "ppid": 1}, 3: {"pid": 3, "ppid": 2}, 4: {"pid": 4, "ppid": 1},
           5: {"pid": 5, "ppid": 9}}
    agents = {7: {"pid": 7, "ppid": 1, "comm": "xcom", "uid": 5, "start": 100},
              8: {"pid": 8, "ppid": 7, "comm": "xcom", "uid": 5, "start": 100},
              9: {"pid": 9, "ppid": 1, "comm": "xcom", "uid": 5, "start": 50},
              10: {"pid": 10, "ppid": 1, "comm": "xcom", "uid": 6, "start": 100},
              1: {"pid": 1, "ppid": 0, "comm": "init", "uid": 0, "start": 1}}
    gone = TreeCpu(lambda procs: [2 ** 22 + 1])
    gone.baseline()
    gone.sample()
    return [
        ("a tree is the root and its live descendants",
         same(sorted(m["pid"] for m in tree_members(toy, 2)), [2, 3])),
        ("a root with no children is its own tree", same([m["pid"] for m in tree_members(toy, 4)], [4])),
        ("a root that is gone has no CPU", same(gone.seconds(), 0.0)),
        ("agents: the agents' user, started after us, parent not xcom",
         same(agent_roots(agents, Owner(uid=5, since=100)), [7])),
    ]


def cpu_checks():
    # bwrap --unshare-pid shape: the burner's parent exits without reaping it, so init reaps it.
    # The two-snapshot difference this replaced read 0.000 s here.
    return [
        ("a process's CPU counts: it burns 0.3 s", within(cpu_while(lambda: burn(0.3)), (0.25, 0.8))),
        ("a thread that exits keeps its CPU: it spent 0.3 s", within(cpu_while(thread_body), (0.25, 0.8))),
        ("a child its parent reaps counts once: it spent 0.6 s",
         within(cpu_while(reap_a_burner), (0.55, 0.8))),
        ("a child orphaned to pid 1 still counts: it spent 0.6 s",
         within(cpu_while(orphan_a_burner), (0.35, 0.8))),
    ]


def self_test():
    rows = [*received_checks(), *rule_checks(), *tree_checks(), *cpu_checks()]
    for name, outcome in rows:
        print(f'{"PASS" if outcome.good else "FAIL"} {name}: {outcome.shown}')
    ok = all(outcome.good for _, outcome in rows)
    print("self-test", "PASS" if ok else "FAIL")
    return 0 if ok else 1


def main(argv):
    a = argparse.ArgumentParser(description="Measure a box's capacity O for xcom's processes.")
    a.add_argument("--slots", type=int, default=0, help="spinners, one per slot (default nproc)")
    a.add_argument("--nice", type=int, default=10, help="the work's niceness (default 10)")
    a.add_argument("--secs", type=float, default=0.2, help="probe length (default 0.2)")
    a.add_argument("--pids", default="", help="running xcom processes whose schedstat to read")
    a.add_argument("--window", type=float, default=5.0, help="schedstat window for --pids (default 5)")
    a.add_argument("--series", metavar="STOP_FILE", help="sample until STOP_FILE exists; see the docstring")
    a.add_argument("--every", type=float, default=30.0, help="seconds between samples for --series (default 30)")
    roots = a.add_mutually_exclusive_group()
    roots.add_argument("--root-file", help="--series: file holding the pid of the arm's process tree")
    roots.add_argument("--agents", action="store_true", help="--series: the xcom agents' trees (worker, pool arm)")
    a.add_argument("--self-test", action="store_true")
    args = a.parse_args(argv)
    if args.self_test:
        return self_test()
    if not os.path.exists("/proc/self/schedstat"):
        sys.exit("m7_capacity: no /proc/self/schedstat; run it on a Linux box with CONFIG_SCHEDSTATS")
    if args.series:
        if not args.slots:
            sys.exit("m7_capacity: --series needs --slots, one spinner per slot (home nproc - 1, worker nproc)")
        return series(args)
    print(json.dumps(measure(args)))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
