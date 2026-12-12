#!/usr/bin/env bash
# The profiling build for the M7 simulator, on the home box (workstation-a), from
# the repository root, when no M7 round is running:
#   bench/m7_profile.sh PROFILE_DIR
# PROFILE_DIR is a path that does not exist yet. It must hold 4 GB more than
# the build leaves (about 3.7 GB, cold); the script deletes nothing.
#
# It runs bench/m7_together.sh, so the env, the nice 10 and the three
# projects are the one-box arm's, with two additions that change no compile:
# RUSTC_WRAPPER (bench/m7_record_wrapper.py) and a `cargo` shim first on PATH
# (bench/m7_record_cargo.sh). The bench/m7_capacity.py --series sampler runs
# beside it, home slots as in bench/m7_arms.sh, on the build tree.
#
# Writes to PROFILE_DIR:
#   units.jsonl      one line per rustc compile: CPU, demand, wall, key
#   builds.jsonl     one line per cargo: the CPU of its whole process tree
#   profile.O.home.jsonl   O every 30 s during the build
#   together.json    bench/m7_together.sh's own record (own_cpu_s is the check)
#   target/          the builds' target dirs
# Then `python3 -I bench/m7_sim.py --profile PROFILE_DIR --profile-summary`
# prints each build's CPU split. A unit cargo runs itself (a build-script run)
# gets the build's CPU less the rustc sum and the wrapper's own, shared out by
# the unit's wall time, with demand 1.
# Exits 0 when the three builds exit 0 and both record files are not empty.
set -uo pipefail

[ $# -eq 1 ] || { sed -n 2,5p "$0" >&2; exit 2; }
out=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
die() { echo "m7_profile: $*" >&2; exit 2; }
# M7_PROJECTS replaces the workload for a smoke test on small trees, with
# M7_SRC as in bench/m7_arms.sh; the real profile sets neither.
read -r -a projects <<<"${M7_PROJECTS:-nushell rust-analyzer tracker}"

[ -e "$out" ] && die "$out exists; the profile needs a new directory"
[ -f /proc/self/schedstat ] || die "no /proc/self/schedstat; run it on a Linux box with CONFIG_SCHEDSTATS"
command -v python3 >/dev/null || die "no python3 on PATH"
parent=$(dirname "$out")
free_kb=$(df -Pk "$parent" | awk 'NR==2{print $4}')
[ "${free_kb:-0}" -ge $((8 * 1024 * 1024)) ] || die "less than 8 GB free under $parent"
mkdir -p "$out/shim" || die "cannot create $out"

# The wrapper runs as `python3 -IS`: no site import, about 10 ms to start.
cat >"$out/shim/rustc-wrapper" <<EOF
#!/bin/sh
exec python3 -IS "$repo/bench/m7_record_wrapper.py" "\$@"
EOF
chmod +x "$out/shim/rustc-wrapper"
ln -s "$repo/bench/m7_record_cargo.sh" "$out/shim/cargo"

export RUSTC_WRAPPER=$out/shim/rustc-wrapper
export M7_RECORD_FILE=$out/units.jsonl M7_BUILD_FILE=$out/builds.jsonl
export PATH=$out/shim:$PATH

stop=$out/sampler-stop
"$repo/bench/m7_together.sh" "$out/target" "${projects[@]}" >"$out/together.json" 2>"$out/together.err" &
build=$!
echo "$build" >"$out/together.pid"
python3 -I "$repo/bench/m7_capacity.py" --series "$stop" --every 30 --slots "$(($(nproc) - 1))" \
    --root-file "$out/together.pid" >"$out/profile.O.home.jsonl" 2>"$out/profile.O.home.err" &
sampler=$!
wait "$build"
code=$?
touch "$stop"
wait "$sampler"

units=$(wc -l <"$out/units.jsonl" 2>/dev/null || echo 0)
builds=$(wc -l <"$out/builds.jsonl" 2>/dev/null || echo 0)
echo "m7_profile: together exit $code, $units rustc records, $builds cargo records, $(wc -l <"$out/profile.O.home.jsonl") O samples" >&2
[ "$code" -eq 0 ] && [ "$units" -gt 0 ] && [ "$builds" -gt 0 ]
