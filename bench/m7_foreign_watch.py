"""Watch a worker for CPU that is neither xcom's nor the bench's, and judge a round by it.

usage: python3 -I - sample STOP_FILE [EVERY_S] [CGROUP_DIR] <m7_foreign_watch.py   on the worker
       python3 -I m7_foreign_watch.py window SAMPLES_FILE T0 T1                   at home
       python3 -I m7_foreign_watch.py quiet SAMPLES_FILE SECONDS                  at home

workstation-c runs a batch service (batch-service.service, a systemd user service of the
login user) that runs gates with cargo, outside any jobsched lease. A gate that
runs during an arm takes CPU from it. The batch's cgroup holds the batch and
its gates and nothing xcom starts: xcom's agent and the bench's builds start
over ssh, in a session scope. So the CPU the batch's cgroup used in a window is
the gates' CPU.

sample  every EVERY_S (default 5) seconds until STOP_FILE exists, one JSON line:
        {"t", "load1", "busy_ticks", "batch_cpu_s", "batch_procs"}; the batch
        fields are null on a box whose cgroup is missing (home).
        t is epoch seconds, busy_ticks the box's busy jiffies (user, nice,
        system, irq, softirq, steal), batch_cpu_s the cgroup's CPU seconds since
        boot of the cgroup, batch_procs its process count.
window  the samples from T0 to T1 (epoch seconds): prints one JSON line
        {"samples", "batch_cpu_s", "max_batch_procs", "mean_load1", "overlap"}.
        overlap is true when the batch's cgroup used GATE_CPU_S or more CPU
        seconds in the window. The batch alone, idle, uses about 2 ms a second
        (measured on workstation-c, 2026-11-15: 37 ms in 20 s), 3 s in a 25 minute
        round; the smallest gate is far above 15 s.
"""
import json
import os
import sys
import time
from typing import NamedTuple

GATE_CPU_S = 15.0
DEFAULT_CGROUP = "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/batch-service.service"


def busy_ticks():
    with open("/proc/stat") as f:
        v = [int(x) for x in f.readline().split()[1:]]
    return v[0] + v[1] + v[2] + v[5] + v[6] + v[7]


def cgroup_cpu_s(path):
    with open(os.path.join(path, "cpu.stat")) as f:
        for line in f:
            if line.startswith("usage_usec"):
                return int(line.split()[1]) / 1e6
    raise ValueError(f"no usage_usec in {path}/cpu.stat")


def cgroup_procs(path):
    with open(os.path.join(path, "cgroup.procs")) as f:
        return sum(1 for _ in f)


class Watch(NamedTuple):
    stop_file: str
    every: float
    cgroup: str


def one_sample(cgroup):
    has_batch = os.path.isdir(cgroup)
    return {"t": round(time.time(), 1), "load1": float(open("/proc/loadavg").read().split()[0]),
            "busy_ticks": busy_ticks(),
            "batch_cpu_s": round(cgroup_cpu_s(cgroup), 3) if has_batch else None,
            "batch_procs": cgroup_procs(cgroup) if has_batch else None}


def sample(watch):
    while not os.path.exists(watch.stop_file):
        print(json.dumps(one_sample(watch.cgroup)), flush=True)
        time.sleep(watch.every)


def batch_cpu_used(rows):
    """CPU seconds the batch's cgroup used across the samples. The counter restarts
    when the service restarts (workstation-c, 2026-11-15), so a drop counts from zero."""
    used = 0.0
    for before, after in zip(rows, rows[1:]):
        step = after["batch_cpu_s"] - before["batch_cpu_s"]
        used += step if step >= 0 else after["batch_cpu_s"]
    return used


def window(samples_file, span):
    rows = [json.loads(l) for l in open(samples_file) if l.strip()]
    inside = [r for r in rows if span[0] <= r["t"] <= span[1]]
    load = round(sum(r["load1"] for r in inside) / len(inside), 2) if inside else None
    with_batch = [r for r in inside if r["batch_cpu_s"] is not None]
    if len(with_batch) < 2:
        return {"samples": len(inside), "batch_cpu_s": None, "max_batch_procs": None,
                "mean_load1": load, "overlap": None}
    used = batch_cpu_used(with_batch)
    return {"samples": len(inside), "batch_cpu_s": round(used, 2),
            "max_batch_procs": max(r["batch_procs"] for r in with_batch),
            "mean_load1": load, "overlap": used >= GATE_CPU_S}


def quiet(samples_file, seconds):
    """True when the batch has been idle for the last SECONDS: samples cover the
    span up to now, no sample is older than 15 s, the batch used under 0.5 CPU s
    between any two of them, and its cgroup held 3 processes or fewer. A stopped
    service has no cgroup (null fields): that is quiet too."""
    rows = [json.loads(l) for l in open(samples_file) if l.strip()]
    now = time.time()
    recent = [r for r in rows if r["t"] >= now - seconds]
    if len(recent) < 2 or now - recent[-1]["t"] > 15 or recent[0]["t"] > now - seconds + 15:
        return False
    running = [r for r in recent if r["batch_cpu_s"] is not None]
    steps = [b["batch_cpu_s"] - a["batch_cpu_s"] for a, b in zip(running, running[1:])]
    return all(0 <= d < 0.5 for d in steps) and all(r["batch_procs"] <= 3 for r in running)


def main(argv):
    if argv[:1] == ["sample"] and len(argv) >= 2:
        every = float(argv[2]) if len(argv) > 2 else 5.0
        cgroup = argv[3] if len(argv) > 3 else DEFAULT_CGROUP.format(uid=os.getuid())
        sample(Watch(argv[1], every, cgroup))
    elif argv[:1] == ["window"] and len(argv) == 4:
        print(json.dumps(window(argv[1], (float(argv[2]), float(argv[3])))))
    elif argv[:1] == ["quiet"] and len(argv) == 3:
        sys.exit(0 if quiet(argv[1], float(argv[2])) else 1)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
