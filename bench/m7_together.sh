#!/usr/bin/env bash
# Cold release builds of several projects, started together on this box:
#   bench/m7_together.sh [--timings] TARGET_ROOT [PROJECT...]
# PROJECT defaults to the M7 workload: nushell rust-analyzer tracker. Each
# source tree is $M7_SRC/PROJECT (default M7_SRC: ~/xcom-bench/m7/src), and
# each build gets TARGET_ROOT/PROJECT as CARGO_TARGET_DIR and
# CARGO_BUILD_BUILD_DIR, so two boxes that run the same command build at the
# same absolute paths. TARGET_ROOT/PROJECT must not exist: a cold build starts
# empty, and this script never deletes anything.
# All work runs at nice 10. Prints one JSON line on stdout:
#   {"host", "root", "projects", "makespan_s", "builds": {P: {"exit", "wall_s"}},
#    "own_cpu_s", "box_cpu_s", "foreign_cpu_s"}
# own_cpu_s is the CPU of every waited descendant (bash `times`), box_cpu_s the
# busy time of the whole box from /proc/stat, foreign_cpu_s the difference.
# Under `xcom run` own_cpu_s counts only the processes that ran at home.
# Exits 0 when every build exits 0.
set -uo pipefail

timings=()
if [ "${1:-}" = "--timings" ]; then timings=(--timings); shift; fi
[ $# -ge 1 ] || { echo "usage: $0 [--timings] TARGET_ROOT [PROJECT...]" >&2; exit 2; }
root=$1; shift
projects=("$@")
[ ${#projects[@]} -gt 0 ] || projects=(nushell rust-analyzer tracker)

# nushell pins rustc 1.97.1, which workstation-b does not have. Every build of the
# workload runs on $M7_TOOLCHAIN (default stable, 1.99.1 on both boxes; a worker
# whose stable is newer needs M7_TOOLCHAIN=1.99.1 installed on both), and rustup
# may not install.
export RUSTUP_TOOLCHAIN=${M7_TOOLCHAIN:-stable} RUSTUP_AUTO_INSTALL=0
unset CARGO_INCREMENTAL
# shadow-rs in nushell's nu-cmd-lang writes the build time into shadow.rs,
# so without this every build of nu-cmd-lang, its dependents and the nu
# binary differs from every other (identity pair, 2026-11-13). shadow-rs
# reads SOURCE_DATE_EPOCH instead of the clock. 2026-11-12T00:00:00Z.
export SOURCE_DATE_EPOCH=1794441600
# The sources sit in a parent of their own: `xcom run` exports the
# directory it starts in, and that must hold the three trees and little else.
src=${M7_SRC:-${M7_ROOT:-$HOME/xcom-bench/m7}/src}

for p in "${projects[@]}"; do
    [ -d "$src/$p" ] || { echo "m7_together: no source tree $src/$p; copy it from the home box" >&2; exit 2; }
    [ -e "$root/$p" ] && { echo "m7_together: $root/$p exists; a cold build needs a new TARGET_ROOT" >&2; exit 2; }
done
mkdir -p "$root"

busy_ticks() { awk '/^cpu /{print $2+$3+$4+$7+$8+$9}' /proc/stat; }
now() { date +%s.%N; }

build() { # build PROJECT: runs in a subshell, writes PROJECT.wall and PROJECT.exit
    local p=$1 s e
    s=$(now)
    (cd "$src/$p" && CARGO_TARGET_DIR="$root/$p" CARGO_BUILD_BUILD_DIR="$root/$p" \
        nice -n 10 cargo build --release --locked --offline "${timings[@]}") >"$root/$p.log" 2>&1
    echo $? >"$root/$p.exit"
    e=$(now)
    awk "BEGIN{printf \"%.1f\", $e-$s}" >"$root/$p.wall"
}

t0=$(now)
b0=$(busy_ticks)
for p in "${projects[@]}"; do build "$p" & done
wait
t1=$(now)
b1=$(busy_ticks)
# Second line of `times`: user and system CPU of all waited children. It runs
# in this shell, not in a $( ) subshell, which would report its own workstation-b.
times >"$root/.times"
own=$(sed -n 2p "$root/.times")
python3 -I -c '
import json, re, socket, sys
root, t0, t1, b0, b1, tck, own = sys.argv[1:8]
projects = sys.argv[8:]
def secs(field):
    m, s = re.match(r"(\d+)m([\d.]+)s", field).groups()
    return int(m) * 60 + float(s)
own_cpu = sum(secs(f) for f in own.split())
box_cpu = (int(b1) - int(b0)) / int(tck)
builds = {p: {"exit": int(open(f"{root}/{p}.exit").read()),
              "wall_s": float(open(f"{root}/{p}.wall").read())} for p in projects}
print(json.dumps({"host": socket.gethostname(), "root": root, "projects": projects,
                  "makespan_s": round(float(t1) - float(t0), 1), "builds": builds,
                  "own_cpu_s": round(own_cpu, 1), "box_cpu_s": round(box_cpu, 1),
                  "foreign_cpu_s": round(box_cpu - own_cpu, 1)}))
sys.exit(0 if all(b["exit"] == 0 for b in builds.values()) else 1)
' "$root" "$t0" "$t1" "$b0" "$b1" "$(getconf CLK_TCK)" "$own" "${projects[@]}"
