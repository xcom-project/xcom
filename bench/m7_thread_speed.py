"""CPU seconds one rustc needs for a fixed crate on this box.

usage: python3 -I m7_thread_speed.py OUT_DIR [RUNS]

Wall time on a loaded box mixes hardware speed with the share of the CPU a
process gets. CPU seconds (user + system of the child) leave out the waiting,
so the ratio of two boxes' CPU seconds for the same compile is their speed
per thread. The crate is memchr 2.8.3 from the cargo registry, compiled with
-O and one codegen unit, so codegen runs on one thread. Runs at nice 10.
The toolchain is $M7_TOOLCHAIN (default stable), the one the M7 builds use.
Prints one JSON line: {"host", "crate", "runs", "cpu_s": [...], "median_cpu_s"}.
"""
import glob
import json
import os
import socket
import statistics
import subprocess
import sys

CRATE = "memchr-2.8.3"


def crate_root():
    hits = glob.glob(os.path.expanduser(f"~/.cargo/registry/src/*/{CRATE}/src/lib.rs"))
    if not hits:
        sys.exit(f"{CRATE} is not in ~/.cargo/registry/src; run cargo fetch in nushell first")
    return hits[0]


def one_compile(src, out_dir):
    argv = ["nice", "-n", "10", "rustc", "--edition", "2021", "--crate-type", "lib",
            "--crate-name", "memchr_probe", "-O", "-C", "codegen-units=1", "--cap-lints", "allow",
            "--cfg", 'feature="std"', "--cfg", 'feature="alloc"',
            "--out-dir", out_dir, src]
    before = os.times()
    subprocess.run(argv, check=True, env=dict(os.environ, RUSTUP_TOOLCHAIN=os.environ.get("M7_TOOLCHAIN", "stable")))
    after = os.times()
    return (after.children_user - before.children_user
            + after.children_system - before.children_system)


def main(argv):
    out_dir = argv[0]
    runs = int(argv[1]) if len(argv) > 1 else 3
    src = crate_root()
    cpu = []
    for k in range(runs):
        run_dir = os.path.join(out_dir, f"r{k}")
        os.makedirs(run_dir, exist_ok=True)
        cpu.append(round(one_compile(src, run_dir), 2))
    print(json.dumps({"host": socket.gethostname(), "crate": CRATE, "runs": runs,
                      "cpu_s": cpu, "median_cpu_s": statistics.median(cpu)}))


if __name__ == "__main__":
    main(sys.argv[1:])
