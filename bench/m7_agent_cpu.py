"""CPU seconds of this session's xcom agents on the worker, and their nice.

usage: python3 -I m7_agent_cpu.py STOP_FILE
       python3 -I m7_agent_cpu.py --self-test

Runs on the worker during a pool arm, started before `xcom run`. Every 0.2 s
it finds the agents: processes of the `agents` user named `xcom` whose parent
is not xcom and that started after this script. The `agents` user also runs
other work on this box; only xcom agents count.

An agent's CPU is the sum of what its tree gains between samples, not the tree's
last total. bwrap --unshare-pid exits without reaping the namespace's pid 1, so
init reaps it, and a placed process's CPU never reaches the agent's cutime: a
last total keeps only the agent's own CPU (68-71 s in M7 rounds 1-3 against
about 2000 s placed). Each member adds its growth in utime + stime and in
cutime + cstime. A member that leaves the tree keeps what it already added; its
last-seen total is taken off its nearest live ancestor's cutime growth, so a
child that its parent reaps counts once. What a member spends in its last
0.2 s before it leaves, if no member reaps it, is lost.

The design runs the agent and its file daemon at nice 0 and each placed
process at its stub's nice (rule 5). The sampler changes nothing; it counts
the placed processes (descendants not named xcom or bwrap) by the nice they
had when first seen, so a round shows whether the split is in place.

When STOP_FILE exists it prints one JSON line and exits:
  {"own_cpu_s", "agents", "samples", "placed_by_nice": {NICE: COUNT}}
"""
import json
import os
import pwd
import sys
import time

TICK = os.sysconf("SC_CLK_TCK")
PERIOD = 0.2
SERVICES = {"xcom", "bwrap"}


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


class Sampler:
    def __init__(self, roots=None):
        self.roots = roots or self.agents
        self.since = read_stat(os.getpid())["start"]
        self.members = {}
        self.cpu = {}
        self.placed_nice = {}
        self.seen = set()
        self.samples = 0

    def agents(self, procs):
        if not hasattr(self, "agents_uid"):
            self.agents_uid = pwd.getpwnam("agents").pw_uid
        return [p["pid"] for p in procs.values()
                if p["uid"] == self.agents_uid and p["comm"] == "xcom" and p["start"] >= self.since
                and procs.get(p["ppid"], {}).get("comm") != "xcom"]

    def sample(self):
        procs = snapshot()
        for root in self.roots(procs):
            members = [procs[m] for m in tree(procs, root) if m in procs]
            now = keyed(members)
            self.cpu[root] = self.cpu.get(root, 0) + growth(self.members.get(root, {}), now)
            self.members[root] = now
            self.note_placed(members)
        self.samples += 1

    def note_placed(self, members):
        for m in members:
            if m["comm"] not in SERVICES and m["pid"] not in self.seen:
                self.seen.add(m["pid"])
                key = str(m["nice"])
                self.placed_nice[key] = self.placed_nice.get(key, 0) + 1

    def result(self):
        return {"own_cpu_s": round(sum(self.cpu.values()) / TICK, 1), "agents": len(self.cpu),
                "samples": self.samples, "placed_by_nice": self.placed_nice}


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


def tree_cpu_s(root_body):
    """CPU seconds the sampler counts for a root process that runs root_body
    and exits. The root is forked, so the sampler's own CPU stays out."""
    root = os.fork()
    if root == 0:
        root_body()
        os._exit(0)
    sampler = Sampler(lambda procs: [root])
    while not os.waitid(os.P_PID, root, os.WEXITED | os.WNOWAIT | os.WNOHANG):
        sampler.sample()
        time.sleep(PERIOD)
    sampler.sample()
    os.waitpid(root, 0)
    return sampler.cpu.get(root, 0) / TICK


def reap_a_burner():
    os.waitpid(fork_burner(0.6), 0)
    time.sleep(2 * PERIOD)


def orphan_a_burner():
    """bwrap --unshare-pid in small: a middle process waits for its child to
    exit but exits without reaping it, so init reaps the child and its CPU
    never reaches the root's cutime."""
    middle = os.fork()
    if middle == 0:
        os.waitid(os.P_PID, fork_burner(0.6), os.WEXITED | os.WNOWAIT)
        os._exit(0)
    os.waitpid(middle, 0)
    time.sleep(2 * PERIOD)


def self_test():
    ok = True

    def check(name, got, want):
        nonlocal ok
        good = want[0] <= got <= want[1]
        ok = ok and good
        print(f'{"PASS" if good else "FAIL"} {name}: got {got:.2f} s, want {want[0]}..{want[1]}')

    check("a child its parent reaps counts once: it spent 0.6 s", tree_cpu_s(reap_a_burner), (0.55, 0.8))
    # Up to one PERIOD of the orphan's CPU falls after the last sample that sees it.
    check("a child reaped outside the tree still counts: it spent 0.6 s", tree_cpu_s(orphan_a_burner), (0.35, 0.8))
    print("self-test", "PASS" if ok else "FAIL")
    return 0 if ok else 1


def main(argv):
    if argv == ["--self-test"]:
        sys.exit(self_test())
    if len(argv) != 1:
        sys.exit(__doc__)
    sampler = Sampler()
    while not os.path.exists(argv[0]):
        sampler.sample()
        time.sleep(PERIOD)
    sampler.sample()
    print(json.dumps(sampler.result()))


if __name__ == "__main__":
    main(sys.argv[1:])
