#!/usr/bin/env bash
# A `cargo` shim for the profiling build (bench/m7_profile.sh), named `cargo`
# in a directory at the front of PATH. It runs the real cargo with the same
# arguments and environment, and appends one JSON line to $M7_BUILD_FILE:
#   {"target_dir", "cpu_s", "wall_s", "exit"}
# cpu_s is the CPU of the cargo tree: the cutime + cstime of this process after
# cargo exits, from /proc/PID/stat, which count every descendant cargo reaped
# (rustc, the wrapper, linkers, build scripts and what they ran).
# With no M7_BUILD_FILE it only runs cargo. The exit code is cargo's.
set -uo pipefail

shim_dir=$(dirname "$0")
without_shim=$(printf '%s' "$PATH" | tr ':' '\n' | grep -vxF "$shim_dir" | paste -sd: -)
real=$(PATH=$without_shim command -v cargo) || { echo "m7_record_cargo: no cargo on PATH besides the shim" >&2; exit 127; }
[ -n "${M7_BUILD_FILE:-}" ] || exec "$real" "$@"

t0=$EPOCHREALTIME
"$real" "$@"
code=$?
t1=$EPOCHREALTIME
# Past "pid (comm) " the array starts at field 3, so cutime (field 16) and
# cstime (field 17) are elements 13 and 14.
read -r -a stat <<<"$(sed 's/^.*) //' /proc/$$/stat)"
ticks=$((stat[13] + stat[14]))
printf '{"target_dir": "%s", "cpu_s": %s, "wall_s": %s, "exit": %d}\n' \
    "${CARGO_TARGET_DIR:-$PWD/target}" "$(awk -v t="$ticks" -v c="$(getconf CLK_TCK)" 'BEGIN{printf "%.2f", t/c}')" \
    "$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.2f", b-a}')" "$code" >>"$M7_BUILD_FILE"
exit "$code"
