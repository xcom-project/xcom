#!/usr/bin/env bash
# M9 gate A, placement cost, from the home box (workstation-a) with workstation-c as worker:
#   bench/m9_gate_a.sh WORKER_IP OUT_DIR [RUNS]
# Three series of RUNS (default 200), each with median and p90 wall time:
#   run_true    `xcom run --workers IP -- true`, one whole run per sample, as the
#               M9 plan words the gate. xcom places only rustc (src/eligibility.rs
#               Ineligible::NotRustc), so `true` stays at home; the series is the
#               session cost (ssh master check, agent start) and the last run's log
#               (xcom truncates --log per run) shows what was placed.
#   placed      one `xcom run --place remote` that places a trivial rustc RUNS
#               times in sequence through $RUSTC_WRAPPER, the probe of
#               bench/m3_session.sh. Wall time per call, and xcom's own start_us.
#   ssh_true    `ssh -o ControlPath=... IP true`, the floor of any placement
#               that goes over the master.
# Needs the master open at $XCOM_SSH_CONTROL_PATH (default ~/.xcom-ssh/workstation-c)
# and the binary at $XCOM (default the M7 build). Prints one JSON object and
# keeps it in OUT_DIR/gate_a.json. Deletes nothing.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}
[ $# -ge 2 ] || { sed -n 2,3p "$0" >&2; exit 2; }
worker=$1 out=$2 runs=${3:-200}
xcom=${XCOM:-$HOME/xcom-bench/m7/xcom-target/x86_64-unknown-linux-musl/release/xcom}
ctl=${XCOM_SSH_CONTROL_PATH:-$HOME/.xcom-ssh/workstation-c}
toolchain=${M9_TOOLCHAIN:-1.99.1}
[ -x "$xcom" ] || { echo "no xcom at $xcom; set XCOM" >&2; exit 2; }
[ -S "$ctl" ] || { echo "no ssh master at $ctl; open it from a session that holds a key to $worker" >&2; exit 2; }
mkdir -p "$out" || exit 2
export XCOM_SSH_CONTROL_PATH=$ctl RUSTUP_TOOLCHAIN=$toolchain

probe=$out/probe
mkdir -p "$probe/target"
echo 'pub fn f() -> u32 { 7 }' >"$probe/lib.rs"
[ -d "$probe/.git" ] || git -C "$probe" init -q
rustc_path=$(rustup which rustc)

ms_now() { python3 -I -c 'import time; print(time.monotonic_ns())'; }

# Wall time per call needs no python fork per sample: EPOCHREALTIME is in bash 5.
time_series() { # time_series FILE COMMAND...: append one wall time (ms) per call
    local file=$1; shift
    : >"$file"
    local i t0 t1
    for ((i = 0; i < runs; i++)); do
        t0=$EPOCHREALTIME; "$@" >/dev/null 2>&1; t1=$EPOCHREALTIME
        echo "${t1/./} ${t0/./}" | awk '{printf "%.3f\n", ($1 - $2) / 1000}' >>"$file"
    done
}

time_series "$out/run_true.ms" "$xcom" run --workers "$worker" --log "$out/run_true.jsonl" -- true
time_series "$out/ssh_true.ms" ssh -o ControlPath="$ctl" -o BatchMode=yes "$worker" true

# One run, RUNS placed rustc calls; the loop times each call.
(cd "$probe" && "$xcom" run --workers "$worker" --place remote --log "$out/placed.jsonl" -- \
    bash -c 'for ((i = 0; i < $1; i++)); do
        t0=$EPOCHREALTIME
        "$RUSTC_WRAPPER" "$2" --crate-name "s$i" --crate-type lib --emit=metadata --out-dir target lib.rs || exit 1
        t1=$EPOCHREALTIME
        echo "${t1/./} ${t0/./}" | awk "{printf \"%.3f\\n\", (\$1 - \$2) / 1000}" >&3
    done' bash "$runs" "$rustc_path" 3>"$out/placed.ms")
placed_exit=$?

python3 -I - "$out" "$runs" "$placed_exit" "$worker" <<'PY' | tee "$out/gate_a.json"
import json, sys
out, runs, placed_exit, worker = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]

def stats(xs):
    xs = sorted(xs)
    if not xs:
        return {"n": 0, "median_ms": None, "p90_ms": None}
    return {"n": len(xs), "median_ms": round(xs[len(xs) // 2], 1),
            "p90_ms": round(xs[min(len(xs) - 1, int(0.9 * len(xs)))], 1)}

def column(name):
    return [float(l) for l in open(f"{out}/{name}") if l.strip()]

def log_rows(name):
    return [json.loads(l) for l in open(f"{out}/{name}") if l.strip()]

placements = {}
for r in log_rows("run_true.jsonl"):
    placements[r["placement"]] = placements.get(r["placement"], 0) + 1
placed = [r for r in log_rows("placed.jsonl") if r["placement"] == "remote" and r.get("start_us") is not None]
print(json.dumps({
    "worker": worker, "runs": runs,
    "run_true": stats(column("run_true.ms")),
    "run_true_placements_in_last_run_log": placements,
    "placed_wall": stats(column("placed.ms")),
    "placed_start_us": stats([r["start_us"] / 1000 for r in placed]),
    "placed_exit": placed_exit,
    "ssh_true": stats(column("ssh_true.ms")),
}, indent=1))
PY
