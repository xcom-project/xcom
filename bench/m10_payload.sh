#!/usr/bin/env bash
# M10, one run of one workload on this box with plain xargs -P, the command xcom pools:
#   m10_payload.sh WORKLOAD N P LABEL [times]
# Runs units 0..N-1 as `seq | xargs -P P -n1 m10_unit.sh WORKLOAD`. With `times`
# every unit's wall time goes to $root/out/LABEL/times.txt. Prints one JSON line:
# makespan, digest of the sorted results, units finished, and the CPU this box
# spent on anything but this run (busy ticks of /proc/stat minus the CPU of the
# children of this script), the foreign-load check of the plan.
# With M10_POOL_SOURCE set (a worker source command), the same `seq | xargs` runs
# under `xcom run --source ...` with the unit reached as `$RUSTC_WRAPPER UNIT`, so
# xcom places it; the placement log is OUT/xcom.jsonl. The xcom binary is
# $root/bin/xcom (or $M10_XCOM) and XCOM_PLACE names the unit script.
# Env: M10_ROOT, M10_ROUNDS (sweep only), M10_POOL_SOURCE, XCOM_SSH_CONTROL_DIR.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}
[ $# -ge 4 ] || { sed -n 2,9p "$0" >&2; exit 2; }
workload=$1 n=$2 p=$3 label=$4 mode=${5:-plain}
root=${M10_ROOT:-/work/xcom-m10}
out=$root/out/$label
mkdir -p "$out"
: >"$out/results.txt"
if [ "$mode" = times ]; then export M10_TIMES=$out/times.txt; : >"$M10_TIMES"; fi
export M10_ROOT=$root

busy() { awk '/^cpu /{print $2+$3+$4+$7+$8+$9}' /proc/stat; }
# bash `times` reads zero inside $(...), so the main shell writes it to a file first.
children_ticks_of() { # user+system of waited children, in ticks (line 2 of `times`)
    sed -n 2p "$1" | tr 'ms' '  ' | awk '{printf "%d\n", ($1*60+$2+$3*60+$4)*100}'
}
load_before=$(cut -d' ' -f1 /proc/loadavg)
b0=$(busy); times >"$out/times.raw"; c0=$(children_ticks_of "$out/times.raw")
t0=$EPOCHREALTIME
unit=$root/bin/m10_unit.sh
if [ -n "${M10_POOL_SOURCE:-}" ]; then
    (cd "$root" && XCOM_PLACE=$unit CARGO_TARGET_DIR=$root/out RUSTUP_TOOLCHAIN=${M10_TOOLCHAIN:-1.99.1} \
        "${M10_XCOM:-$root/bin/xcom}" run --source "$M10_POOL_SOURCE" --log "$out/xcom.jsonl" -- \
        bash -c 'seq 0 $(($1 - 1)) | xargs -P "$2" -n1 "$RUSTC_WRAPPER" "$3" "$4"' bash "$n" "$p" "$unit" "$workload") \
        >"$out/results.txt" 2>"$out/stderr.txt"
else
    bash -c 'seq 0 $(($1 - 1)) | xargs -P "$2" -n1 "$3" "$4"' bash "$n" "$p" "$unit" "$workload" \
        >"$out/results.txt" 2>"$out/stderr.txt"
fi
code=$?
t1=$EPOCHREALTIME
b1=$(busy); times >"$out/times.raw"; c1=$(children_ticks_of "$out/times.raw")
units=$(grep -c . "$out/results.txt")
digest=$(sort -n "$out/results.txt" | sha256sum | cut -c1-16)
awk -v t0="${t0/./}" -v t1="${t1/./}" -v b0="$b0" -v b1="$b1" -v c0="$c0" -v c1="$c1" \
    -v code="$code" -v units="$units" -v digest="$digest" -v n="$n" -v p="$p" \
    -v w="$workload" -v label="$label" -v host="$(hostname)" -v ld="$load_before" 'BEGIN {
    printf "{\"label\":\"%s\",\"box\":\"%s\",\"workload\":\"%s\",\"n\":%d,\"p\":%d,\"t0\":%.3f,\"t1\":%.3f,", label, host, w, n, p, t0/1e6, t1/1e6
    printf "\"makespan_s\":%.3f,\"exit\":%d,\"units\":%d,\"digest\":\"%s\",", (t1-t0)/1e6, code, units, digest
    printf "\"busy_cpu_s\":%.2f,\"own_cpu_s\":%.2f,\"foreign_cpu_s\":%.2f,\"load1_before\":%s}\n", (b1-b0)/100, (c1-c0)/100, ((b1-b0)-(c1-c0))/100, ld }'
