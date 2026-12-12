#!/usr/bin/env python3
"""RUSTC_WRAPPER that records each rustc invocation's CPU and thread demand.

usage: M7_RECORD_FILE=FILE RUSTC_WRAPPER=bench/m7_record_wrapper.py cargo build ...

Cargo calls it as `wrapper rustc ARGS...`. It spawns rustc with the same argv,
environment and standard streams, waits with wait4, and exits with rustc's
status (or dies by the same signal), so cargo's JSON diagnostics on stderr
pass through untouched. Without M7_RECORD_FILE, and for a call that compiles
no crate (`rustc -vV`, the `--print` probes), it execs rustc and records
nothing.

For a compile it appends one JSON line to M7_RECORD_FILE:
  {"key", "pkg", "version", "class", "features", "opt_level", "metadata",
   "crate", "crate_type", "out_dir", "target_dir", "wall_s", "cpu_s",
   "demand", "start", "end", "wrapper_cpu_s", "exit"}
- cpu_s is rustc's user + system CPU from wait4, which includes the linker
  and every other child rustc waited for.
- demand is the average runnable threads: every 100 ms the wrapper reads
  /proc/PID/task/*/schedstat, keeps the last (run, wait) of each thread, and
  sums run + wait over the wall time. A thread that ends between two samples
  loses at most its last 100 ms, and the linker's own threads are not read, so
  demand is never below cpu_s / wall_s.
- key matches the unit graph the way bench/m7_sim.py matches it:
  "PKG VERSION CLASS FEATURES oOPT", with FEATURES comma-joined and sorted.
  PKG and VERSION come from the CARGO_PKG_* environment cargo sets.
  CLASS is bs (build-script compile), bin or lib (lib, rlib, proc-macro, ...).
- wrapper_cpu_s is this process's own CPU, which the cargo tree's total also
  counts. bench/m7_sim.py takes it out of the remainder it gives to the
  build-script runs.
- start and end are epoch seconds.

It is Python, not a static program. Measured in an aarch64 Ubuntu VM, 100 calls
around /bin/true: `python3 -IS wrapper` adds 14 ms of wall and 14 ms of CPU
per call, against 0.2 ms without it. That is 2% of a unit's median 0.6 s of
wall and, worked out for about 1500 units, about 21 CPU s of the build's 3268. The
wrapper records its own CPU so the loader subtracts it, and a static program
would only buy back the start-up.
"""
import json
import os
import re
import resource
import signal
import sys
import threading
import time

RECORD_ENV = "M7_RECORD_FILE"
SAMPLE_S = 0.1
FEATURE_CFG = re.compile(r'^feature="(.*)"$')


def option_values(args, names):
    """Every value of an option in args. names is (long,) or (long, short):
    `--long V`, `--long=V`, `-s V` and `-sV`."""
    long_name, short_name = (names + (None,))[:2]
    values = []
    for i, arg in enumerate(args):
        if arg == long_name or arg == short_name:
            if i + 1 < len(args):
                values.append(args[i + 1])
        elif arg.startswith(long_name + "="):
            values.append(arg[len(long_name) + 1:])
        elif short_name and arg.startswith(short_name) and len(arg) > len(short_name):
            values.append(arg[len(short_name):])
    return values


def unit_class(crate_name, crate_types):
    if crate_name.startswith("build_script_") and crate_types == ["bin"]:
        return "bs"
    return "bin" if "bin" in crate_types else "lib"


def codegen_option(args, name):
    """The last `-C name=V` value, or None."""
    found = [v.split("=", 1)[1] for v in option_values(args, ("-C", "-C")) if v.startswith(name + "=")]
    return found[-1] if found else None


def unit_of(args, env):
    """The unit a rustc call compiles, or None for a call that compiles none.
    args: rustc's arguments, without the rustc path."""
    names = option_values(args, ("--crate-name",))
    out_dirs = option_values(args, ("--out-dir",))
    printing = any(a.startswith("--print") for a in args)
    if not names or names[-1] == "___" or not out_dirs or printing:
        return None
    crate_types = option_values(args, ("--crate-type",))
    features = sorted(m.group(1) for v in option_values(args, ("--cfg",)) if (m := FEATURE_CFG.match(v)))
    pkg = env.get("CARGO_PKG_NAME") or names[-1]
    version = env.get("CARGO_PKG_VERSION", "")
    klass = unit_class(names[-1], crate_types)
    opt = codegen_option(args, "opt-level") or "0"
    return {"key": f'{pkg} {version} {klass} {",".join(features)} o{opt}',
            "pkg": pkg, "version": version, "class": klass, "features": features, "opt_level": opt,
            "metadata": codegen_option(args, "metadata"), "crate": names[-1],
            "crate_type": crate_types, "out_dir": out_dirs[-1],
            "target_dir": env.get("CARGO_TARGET_DIR") or out_dirs[-1]}


class ThreadSampler(threading.Thread):
    """Last (run_ns, wait_ns) of every thread of a process, sampled."""

    def __init__(self, pid):
        super().__init__(daemon=True)
        self.pid = pid
        self.last = {}
        self.stopped = threading.Event()

    def sample(self):
        try:
            tids = os.listdir(f"/proc/{self.pid}/task")
        except OSError:
            return
        for tid in tids:
            try:
                with open(f"/proc/{self.pid}/task/{tid}/schedstat") as f:
                    run, wait, _slices = f.read().split()
                self.last[tid] = (int(run), int(wait))
            except (OSError, ValueError):
                continue

    def run(self):
        while True:
            self.sample()
            if self.stopped.wait(SAMPLE_S):
                return

    def runnable_seconds(self):
        return sum(run + wait for run, wait in self.last.values()) / 1e9


def own_cpu_s():
    ru = resource.getrusage(resource.RUSAGE_SELF)
    return ru.ru_utime + ru.ru_stime


def append_line(path, row):
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o644)
    try:
        os.write(fd, (json.dumps(row) + "\n").encode())
    finally:
        os.close(fd)


def forward_signals(pid):
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, lambda s, _frame: os.kill(pid, s))


def run_recorded(argv, unit):
    """Spawn, sample, wait4, append the record to $M7_RECORD_FILE. Returns
    wait4's status."""
    path = os.environ[RECORD_ENV]
    start = time.time()
    t0 = time.monotonic()
    pid = os.posix_spawnp(argv[0], argv, os.environ)
    forward_signals(pid)
    sampler = ThreadSampler(pid)
    sampler.start()
    _pid, status, usage = os.wait4(pid, 0)
    wall = time.monotonic() - t0
    sampler.stopped.set()
    sampler.join()
    cpu = usage.ru_utime + usage.ru_stime
    demand = max(sampler.runnable_seconds() / wall, cpu / wall) if wall > 0 else 0.0
    row = {**unit, "wall_s": wall, "cpu_s": cpu, "demand": demand, "start": start, "end": start + wall,
           "wrapper_cpu_s": own_cpu_s(), "exit": os.waitstatus_to_exitcode(status)}
    try:
        append_line(path, row)
    except OSError as e:
        print(f"m7_record_wrapper: cannot append to {path}: {e}", file=sys.stderr)
    return status


def leave_like(status):
    """Exit with the child's code, or die by the child's signal."""
    code = os.waitstatus_to_exitcode(status)
    if code < 0:
        if -code not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(-code, signal.SIG_DFL)
        os.kill(os.getpid(), -code)
        code = 128 - code
    sys.exit(code)


def main(argv):
    if len(argv) < 2:
        sys.exit("usage: m7_record_wrapper.py RUSTC [ARGS...]  (cargo's RUSTC_WRAPPER convention)")
    path = os.environ.get(RECORD_ENV)
    unit = unit_of(argv[2:], os.environ) if path else None
    if unit is None:
        os.execvp(argv[1], argv[1:])
    leave_like(run_recorded(argv[1:], unit))


if __name__ == "__main__":
    main(sys.argv)
