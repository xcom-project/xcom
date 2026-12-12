#!/usr/bin/env python3
"""Records the live view of a real run, on a pseudo-terminal.

    bench/live_view_capture.py XCOM OUT_DIR [--lose-after SECONDS]

Makes a workspace of small path crates in a neutral directory, runs
`XCOM run --workers loopback:lab-1,loopback:lab-2 -- cargo build` on a
terminal of 100 columns by 28 rows, with the command's own output on the same
terminal, and writes to OUT_DIR:

  loopback-two-workers.cast    asciicast v2; plays with `asciinema play`
  screen-mid-run.txt           the whole screen a third of the way in
  status-block-mid-run.txt     the pinned block of that screen
  top-mid-run.txt              `xcom top` at the same moment
  screen-after-loss.txt        the screen after an agent was killed
  screen-final.txt             the screen when the run had ended

With --lose-after one agent is killed that many seconds in, so the loud
line and the reruns are on the record. Nothing here is simulated: the cast
holds the bytes the terminal received, and cast_screen.py replays them.
"""
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time
from dataclasses import dataclass, field

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from cast_screen import Screen, violations  # noqa: E402

ROWS, COLS = 28, 100
WORK = "/tmp/lv-demo"
LAYERS = (("a", 12, 0), ("b", 8, 3), ("c", 4, 2))
FUNCTIONS = 1500


def crate_deps():
    """Crates of three layers; each depends on a few of the layer below."""
    deps, below = {}, []
    for prefix, count, fan_in in LAYERS:
        names = [f"{prefix}{n}" for n in range(count)]
        for n, name in enumerate(names):
            deps[name] = [below[(n * fan_in + k) % len(below)] for k in range(fan_in)]
        below = names
    return deps


def crate_source(deps):
    body = ["#![allow(dead_code)]"]
    for i in range(FUNCTIONS):
        body.append(
            f"pub fn f{i}(x: u64) -> u64 {{ let mut a = x ^ {i}; for k in 0..{i % 7 + 2} "
            f"{{ a = a.wrapping_mul(6364136223846793005).wrapping_add(k as u64 + {i}); }} a }}"
        )
    calls = "".join(f" s = s.wrapping_add({d}::total(x));" for d in deps)
    mutable = "mut " if deps else ""
    body.append(f"pub fn total(x: u64) -> u64 {{ let {mutable}s = f0(x);{calls} s }}")
    return "\n".join(body) + "\n"


@dataclass
class Crate:
    name: str
    deps: list
    lib: bool = True


def write_crate(root, crate):
    name, deps, lib = crate.name, crate.deps, crate.lib
    os.makedirs(f"{root}/{name}/src", exist_ok=True)
    manifest = f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\n'
    manifest += "".join(f'{d} = {{ path = "../{d}" }}\n' for d in deps)
    with open(f"{root}/{name}/Cargo.toml", "w") as f:
        f.write(manifest)
    source = crate_source(deps) if lib else (
        "fn main() { println!(\"{}\", %s); }\n" % " + ".join(f"{d}::total(1)" for d in deps))
    with open(f"{root}/{name}/src/{'lib' if lib else 'main'}.rs", "w") as f:
        f.write(source)


def make_workspace(root):
    deps = crate_deps()
    top = [name for name in deps if name.startswith("c")]
    members = ", ".join(f'"{m}"' for m in [*deps, "app"])
    os.makedirs(root, exist_ok=True)
    with open(f"{root}/Cargo.toml", "w") as f:
        f.write(f'[workspace]\nresolver = "2"\nmembers = [{members}]\n')
        f.write("[profile.dev]\nopt-level = 1\ndebug = 0\n")
    for name, ds in deps.items():
        write_crate(root, Crate(name, ds))
    write_crate(root, Crate("app", top, lib=False))


def agent_pids(parent):
    """The worker agents that `parent` started, oldest first."""
    found = []
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/stat") as f:
                stat = f.read().rsplit(")", 1)[1].split()
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                cmdline = f.read().replace(b"\0", b" ")
        except OSError:
            continue
        if int(stat[1]) == parent and b" worker --stdio" in cmdline:
            found.append(int(pid))
    return sorted(found)


def run_environment():
    # The repository sits beside the project, so the job's output is one
    # directory that `scratch-clean` can remove.
    env = dict(os.environ, TERM="xterm-256color", XCOM_STATE_DIR=f"{WORK}/state",
               CARGO_TARGET_DIR=f"{WORK}/target", HOME=f"{WORK}/home",
               GIT_DIR=f"{WORK}/gitdir", GIT_WORK_TREE=f"{WORK}/proj")
    os.makedirs(env["HOME"], exist_ok=True)
    for name in ("NO_COLOR", "XCOM_WORKER_SOURCE", "RUSTC_WRAPPER", "CARGO_BUILD_JOBS"):
        env.pop(name, None)
    env["CARGO_HOME"] = os.path.expanduser("~/.cargo")
    env["RUSTUP_HOME"] = os.environ.get("RUSTUP_HOME", os.path.expanduser("~/.rustup"))
    return env


def start_on_terminal(rec):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    cwd = f"{WORK}/proj"
    subprocess.run(["git", "init", "-q"], cwd=cwd, env=rec.env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=cwd, env=rec.env, check=True)
    cmd = [rec.xcom, "run", "--workers", "loopback:lab-1,loopback:lab-2", "--",
           "cargo", "build", "--offline"]
    child = subprocess.Popen(cmd, cwd=cwd, env=rec.env, stdin=slave, stdout=slave,
                             stderr=slave, start_new_session=True)
    os.close(slave)
    return master, child


@dataclass
class Recording:
    """One run on a terminal: how it was started, what it wrote, and when."""
    xcom: str
    env: dict
    lose_after: float
    master: int = 0
    child: object = None
    chunks: list = field(default_factory=list)
    started: float = 0.0
    top_at: float = None
    top_text: str = None
    lost_at: float = None


def watch(rec):
    """Copies the terminal until the run ends."""
    rec.started = time.time()
    while True:
        now = time.time() - rec.started
        ready, _, _ = select.select([rec.master], [], [], 0.05)
        if ready:
            try:
                data = os.read(rec.master, 65536)
            except OSError:
                break
            if not data:
                break
            rec.chunks.append((now, data.decode("utf-8", "replace")))
        act(rec, now)
        if rec.child.poll() is not None and not ready:
            break


def act(rec, now):
    if rec.top_text is None and now > 4:
        top = subprocess.run([rec.xcom, "top"], env=rec.env, capture_output=True, text=True)
        if "lab-1" in top.stdout:
            rec.top_text, rec.top_at = top.stdout, now
    if rec.lose_after and rec.lost_at is None and now > rec.lose_after:
        pids = agent_pids(rec.child.pid)
        if len(pids) == 2:
            os.kill(pids[1], signal.SIGKILL)
            rec.lost_at = now


def write_cast(path, rec):
    header = {"version": 2, "width": COLS, "height": ROWS, "timestamp": int(rec.started),
              "env": {"TERM": "xterm-256color"}, "title": "xcom run over two loopback workers"}
    with open(path, "w") as f:
        f.write(json.dumps(header) + "\n")
        for t, data in rec.chunks:
            f.write(json.dumps([round(t, 3), "o", data]) + "\n")


def screen_at(rec, moment):
    screen = Screen(ROWS, COLS)
    for t, data in rec.chunks:
        if moment is not None and t > moment:
            break
        screen.feed(data)
    return screen.lines()


def write_text(path, lines):
    with open(path, "w") as f:
        f.write("\n".join(lines).rstrip("\n") + "\n")


def block_of(lines):
    """The rows from the block's header line down."""
    start = next(i for i, line in enumerate(lines) if line.startswith("xcom 2"))
    return lines[start:]


def write_outputs(out, rec):
    write_cast(f"{out}/loopback-two-workers.cast", rec)
    mid = screen_at(rec, rec.top_at or rec.chunks[-1][0] / 3)
    write_text(f"{out}/screen-mid-run.txt", mid)
    write_text(f"{out}/status-block-mid-run.txt", block_of(mid))
    if rec.top_text:
        write_text(f"{out}/top-mid-run.txt", rec.top_text.splitlines())
    if rec.lost_at:
        write_text(f"{out}/screen-after-loss.txt", screen_at(rec, rec.lost_at + 1.5))
    write_text(f"{out}/screen-final.txt", screen_at(rec, None))


def main():
    xcom, out = sys.argv[1], sys.argv[2]
    lose_after = None
    if "--lose-after" in sys.argv:
        lose_after = float(sys.argv[sys.argv.index("--lose-after") + 1])
    if os.path.exists(WORK):
        sys.exit(f"{WORK} exists from an earlier capture; remove it with scratch-clean")
    os.makedirs(out, exist_ok=True)
    make_workspace(f"{WORK}/proj")
    rec = Recording(xcom, run_environment(), lose_after)
    rec.master, rec.child = start_on_terminal(rec)
    watch(rec)
    code = rec.child.wait()
    write_outputs(out, rec)
    bad = violations(f"{out}/loopback-two-workers.cast")
    sys.stderr.write(f"xcom exit {code}; {len(rec.chunks)} writes; {len(bad)} block rows on the output\n")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
