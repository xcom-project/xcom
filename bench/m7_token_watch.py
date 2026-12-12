"""Run a command and count the jobserver tokens its builds hold on this box.

usage: python3 -I m7_token_watch.py LIMIT -- COMMAND...

Every 20 ms it walks COMMAND's process tree. A rustc that runs at home is
exec'd by xcom's stub in place, so its parent is cargo; a placed rustc's
home side is the stub, named xcom, and the rustc itself runs under the agent.
So the home token holders are the rustc processes whose parent is cargo. Each
holds at least one token (cargo's implicit one or one it took), and more while
its codegen threads run, so their count is a floor on home's tokens and the
count of their running threads is a second estimate.

Prints one JSON line:
  {"exit", "limit", "max_home_rustc", "max_home_running_threads",
   "max_placed_stubs", "samples", "samples_over_limit"}
Exit 0 only when COMMAND exits 0 and max_home_rustc <= LIMIT.
"""
import json
import os
import subprocess
import sys
import time

PERIOD = 0.02


def stat(pid):
    try:
        text = open(f"/proc/{pid}/stat").read()
    except OSError:
        return None
    return text[text.index("(") + 1:text.rindex(")")], int(text[text.rindex(")") + 2:].split()[1])


def running_threads(pid):
    n = 0
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except OSError:
        return 0
    for tid in tids:
        try:
            text = open(f"/proc/{pid}/task/{tid}/stat").read()
        except OSError:
            continue
        n += text[text.rindex(")") + 2] == "R"
    return n


def descendants(root):
    info = {}
    for name in os.listdir("/proc"):
        if name.isdigit():
            s = stat(int(name))
            if s:
                info[int(name)] = s
    children = {}
    for pid, (_comm, ppid) in info.items():
        children.setdefault(ppid, []).append(pid)
    # The root itself is in the result: COMMAND may exec cargo directly.
    out, todo = ({root: info[root]} if root in info else {}), [root]
    while todo:
        pid = todo.pop()
        for c in children.get(pid, []):
            out[c] = info[c]
            todo.append(c)
    return out


def sample(root):
    procs = descendants(root)
    home = [pid for pid, (comm, ppid) in procs.items()
            if comm == "rustc" and procs.get(ppid, ("",))[0] == "cargo"]
    stubs = sum(1 for comm, ppid in procs.values() if comm == "xcom" and procs.get(ppid, ("",))[0] == "cargo")
    return len(home), sum(running_threads(p) for p in home), stubs


def main(argv):
    if len(argv) < 3 or argv[1] != "--":
        sys.exit(__doc__)
    limit, command = int(argv[0]), argv[2:]
    child = subprocess.Popen(command)
    peak = {"rustc": 0, "threads": 0, "stubs": 0}
    samples = over = 0
    while child.poll() is None:
        rustc, threads, stubs = sample(child.pid)
        peak = {"rustc": max(peak["rustc"], rustc), "threads": max(peak["threads"], threads),
                "stubs": max(peak["stubs"], stubs)}
        samples += 1
        over += rustc > limit
        time.sleep(PERIOD)
    print(json.dumps({"exit": child.returncode, "limit": limit, "max_home_rustc": peak["rustc"],
                      "max_home_running_threads": peak["threads"], "max_placed_stubs": peak["stubs"],
                      "samples": samples, "samples_over_limit": over}))
    return 0 if child.returncode == 0 and peak["rustc"] <= limit else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
