#!/usr/bin/env bash
# M7, the deciding run, on the home box (workstation-a) from the repository root:
#   bench/m7_decide.sh WORKER_IP [--rounds N] [--dry-run]
# Run it on workstation-a under nohup:
#   nohup bench/m7_decide.sh 192.0.2.201 >~/xcom-bench/m7/decide.out 2>&1 &
# Every ssh to the worker, and xcom's own, goes over one ssh master at
# $XCOM_SSH_CONTROL_PATH (default ~/.xcom-ssh/workstation-b), because workstation-a has no key
# to workstation-b. Someone opens it once from a session that forwards the Mac's agent:
#   mkdir -p -m 700 ~/.xcom-ssh
#   ssh -M -S ~/.xcom-ssh/workstation-b -o ControlPersist=12h -fN 192.0.2.201
# Before each round this script checks it (`ssh -S SOCKET -O check`, then a
# BatchMode command through it). If it is gone the script stops with that
# recipe and exits 3; it never falls back to one box. Finished rounds are
# kept, so a rerun after reopening resumes. After the last round it ends the
# master with `ssh -O exit`.
#
# Each round, in order:
#   0. check the ssh master (above);
#   1. refuse to start with less than 20 GB free in $HOME on either box;
#   2. measure both boxes' capacity O (bench/m7_capacity.py: one spinner per
#      slot for 200 ms at nice 10, with the schedstat reading of design rule 5;
#      home has one slot fewer than threads) and record it;
#   3. predict the arms from those capacities (bench/m7_sim.py --round, the
#      processor-sharing simulation) and record it: home alone, workstation-b alone,
#      T_one (the smaller of the two), split, pool. The split arm uses the
#      predicted fastest split;
#   4. run the arms in rotated order through bench/m7_arms.sh, which records
#      each arm's offers just before it, samples O on both boxes every 30 s
#      through each arm (ARM.O.home.jsonl, ARM.O.worker.jsonl) and checks every
#      pool tree against the one-box tree with bench/m7_identity.py (a file in
#      one tree only fails);
#   5. replay the one-box arm at its sampled O (bench/m7_sim.py --check-round)
#      and mark the round valid when the prediction is within 10% of the
#      measured one-box time;
#   6. `cargo clean` the round's target dirs on both boxes, only dirs this
#      script created under ~/xcom-bench/m7, and keep ROUNDS/round-N.json with
#      the series and the check.
# Then it writes bench/m7-report.md from every kept round. The report's
# ratio_one is T_pool / T_one, T_one being the smaller of the measured one-box
# run and the round's simulated workstation-b alone. The No-go and No spare capacity
# rows use valid rounds only and need 6 of them; with fewer the verdict is
# Marginal.
#
# Round budget: no round starts after 8 h from the first round's start
# ($base/started_at), and a verdict needs at least 5 finished rounds.
#
# Resumable: a round with ROUNDS/round-N.json is skipped. A round that was
# cut off is cleaned and run again in a new attempt directory.
# --rounds N   rounds to reach (default 9, the design's count)
# --dry-run    print the plan and one prediction from live capacities; build nothing.
#              With no ssh master it says so, with the recipe, and exits 3.
#
# Every build runs with RUSTUP_TOOLCHAIN=stable, RUSTUP_AUTO_INSTALL=0 and
# SOURCE_DATE_EPOCH=1794441600 (bench/m7_together.sh sets them too), every
# cargo at nice 10; the pool arm is one `xcom run` around the same script.
#
# Another worker than workstation-b (workstation-c, M7 rerun 2026-11-15) needs these, all
# optional and unset for workstation-b:
#   XCOM_SSH_CONTROL_PATH  the ssh master, one per worker (~/.xcom-ssh/workstation-c)
#   M7_TOOLCHAIN           the toolchain every build and xcom's worker side use,
#                          default stable; 1.99.1 where the worker's stable is
#                          newer (installed on both boxes, and for the agents)
#   M7_WORKER_SPEED        the worker's compile speed per thread against home's
#                          (bench/m7_thread_speed.py), default 0.78, workstation-b's; it
#                          goes to xcom --speed and to the simulator's --sigma
#   M7_WORKER_NAME         the worker's name in the report, default workstation-b
#   M7_DEADLINE            epoch seconds; no round starts that cannot finish by
#                          then (M7_ROUND_S, default 1000 s, is a round's length)
#   M7_WATCH_BATCH=1       sample the worker's batch service cgroup every 5 s
#                          (bench/m7_foreign_watch.py). A round during which a
#                          gate ran (the batch used 15 CPU s or more) is set
#                          aside as round-N.gate-overlap-aK.json and run again,
#                          at most 5 times, then the next round is
#                          taken (the rotation moves on); the report lists them. With it set,
#                          three rounds in a row that are invalid (a build
#                          failed, or the one-box check missed by over 10%)
#                          while home's load averaged above its thread count
#                          stop the run: the report is written and the exit
#                          is 5; the ssh master stays open.
#
# For a smoke test on small trees, as bench/m7_arms.sh: M7_PROJECTS, M7_SRC,
# M7_EXEMPT_DIR, plus M7_SPLIT (the split arm's worker projects, since the
# simulator predicts only the real workload), M7_DECIDE_DIR (default
# ~/xcom-bench/m7/decide) and M7_REPORT (default bench/m7-report.md).
# bench/m7b_decide.sh runs this script on another workload through three more
# variables: M7_ROOT (default ~/xcom-bench/m7: sources, arm root, xcom binary
# and the rounds all live under it), M7_MODEL (default bench/m7_sim.py: the
# program that predicts a round and checks the one-box arm, same arguments)
# and M7_REPORTER (default bench/m7_decide_report.py: ROUNDS_DIR ROUNDS in,
# markdown out).
set -uo pipefail

die() { echo "m7_decide: $*" >&2; exit 2; }
usage() { sed -n 2,3p "$0" >&2; sed -n 30,31p "$0" >&2; exit 2; }

worker="" rounds=9 dry=0
while [ $# -gt 0 ]; do
    case $1 in
        --rounds) [ $# -ge 2 ] || usage; rounds=$2; shift 2 ;;
        --rounds=*) rounds=${1#*=}; shift ;;
        --dry-run) dry=1; shift ;;
        -h | --help) usage ;;
        -*) echo "m7_decide: unknown option $1" >&2; usage ;;
        *) [ -z "$worker" ] || usage; worker=$1; shift ;;
    esac
done
[ -n "$worker" ] || usage
[[ $rounds =~ ^[1-9][0-9]*$ ]] || die "--rounds takes a positive whole number, not '$rounds'"

repo=$(cd "$(dirname "$0")/.." && pwd)
# The simulator's input: the profiling build of bench/m7_profile.sh.
profile=${M7_PROFILE:-$repo/bench/data/m7/profile}
m7=${M7_ROOT:-$HOME/xcom-bench/m7}
model=${M7_MODEL:-$repo/bench/m7_sim.py}
# Only bench/m7_sim.py takes --sigma; the M7b model brings its own.
sigma_args=(); [ -z "${M7_MODEL:-}" ] && sigma_args=(--sigma "${M7_WORKER_SPEED:-0.78}")
reporter=${M7_REPORTER:-$repo/bench/m7_decide_report.py}
read -r -a projects <<<"${M7_PROJECTS:-nushell rust-analyzer tracker}"
src=${M7_SRC:-$m7/src}
base=${M7_DECIDE_DIR:-$m7/decide}
report=${M7_REPORT:-$repo/bench/m7-report.md}
arm_root=$m7/arm
xcom=${XCOM:-$m7/xcom-target/x86_64-unknown-linux-musl/release/xcom}
min_free_gb=20
budget_s=$((8 * 3600))
rotations=(one,split,pool split,pool,one pool,one,split)
case "$base" in "$m7"/?*) ;; *) die "M7_DECIDE_DIR must be a directory under $m7" ;; esac

export RUSTUP_TOOLCHAIN=${M7_TOOLCHAIN:-stable} RUSTUP_AUTO_INSTALL=0 SOURCE_DATE_EPOCH=1794441600
# bench/m7_together.sh and the split arm's remote shell read M7_TOOLCHAIN, not RUSTUP_TOOLCHAIN.
export M7_TOOLCHAIN=$RUSTUP_TOOLCHAIN
export M7_WORKER_SPEED=${M7_WORKER_SPEED:-0.78} M7_WORKER_NAME=${M7_WORKER_NAME:-workstation-b}
unset CARGO_INCREMENTAL

ctl=${XCOM_SSH_CONTROL_PATH:-$HOME/.xcom-ssh/workstation-b}
export XCOM_SSH_CONTROL_PATH=$ctl

on_worker() { ssh -o BatchMode=yes -o ControlPath="$ctl" "$worker" "$@"; }
master_recipe() {
    cat >&2 <<EOF
m7_decide: the ssh master to $worker is gone ($ctl). Reopen it from a session that
holds a key to $worker (ssh -A from the Mac), then rerun this command; finished
rounds are kept and skipped:
    mkdir -p -m 700 ~/.xcom-ssh
    ssh -M -S $ctl -o ControlPersist=12h -fN $worker
EOF
}
# A live master answers -O check, and a BatchMode command goes through it.
master_ok() {
    ssh -S "$ctl" -O check "$worker" >/dev/null 2>&1 && ssh -S "$ctl" -o BatchMode=yes "$worker" true >/dev/null 2>&1
}
require_master() { master_ok || { master_recipe; exit 3; }; }
free_gb() { df -BG --output=avail "$HOME" | tail -1 | tr -dc 0-9; }
worker_free_gb() { on_worker 'df -BG --output=avail "$HOME" | tail -1' | tr -dc 0-9; }
order_of() { echo "${rotations[$(( ($1 - 1) % 3 ))]}"; }
round_json() { echo "$base/round-$1.json"; }

finished_rounds() {
    local n done=()
    for n in $(seq "$rounds"); do [ -f "$(round_json "$n")" ] && done+=("$n"); done
    echo "${done[*]:-none}"
}

disk_ok() { # disk_ok LABEL: prints the free space; fails under the minimum on either box
    local home away
    home=$(free_gb); away=$(worker_free_gb)
    echo "disk free: home ${home:-?} GB, worker ${away:-?} GB (a round needs $min_free_gb on each)" >&2
    [ -n "$home" ] && [ -n "$away" ] && [ "$home" -ge "$min_free_gb" ] && [ "$away" -ge "$min_free_gb" ]
}

measure_capacity() { # measure_capacity PREFIX: PREFIX.capacity.home.json and PREFIX.capacity.worker.json, at once
    local home_slots=$(($(nproc) - 1))
    python3 -I "$repo/bench/m7_capacity.py" --slots "$home_slots" >"$1.capacity.home.json" &
    local home=$!
    on_worker 'python3 -I - --slots "$(nproc)"' <"$repo/bench/m7_capacity.py" >"$1.capacity.worker.json" &
    # Not a bare wait: the foreign-load watchers are background jobs of this shell too.
    wait "$home" "$!"
}

predict() { # predict PREFIX: PREFIX.prediction.json from PREFIX's capacities
    python3 -I "$model" --profile "$profile" "${sigma_args[@]}" --round "$1.capacity.home.json" "$1.capacity.worker.json" --json \
        >"$1.prediction.json" 2>"$1.prediction.err"
}

show_prediction() { # show_prediction FILE
    python3 -I - "$1" <<'PY'
import json, os, sys
name = os.environ.get("M7_WORKER_NAME", "workstation-b")
r = json.load(open(sys.argv[1]))
h, w = r["capacities"]["home"], r["capacities"]["worker"]
print(f'live capacity O: home {h["capacity"]} of {h["nproc"]} threads, worker {w["capacity"]} of {w["nproc"]}')
print(f'prediction: home alone {r["one_box_s"]:.1f} s, {name} alone {r["worker_alone_s"]:.1f} s, '
      f'T_one {r["t_one_s"]:.1f} s')
print(f'prediction: split {r["split_s"]:.1f} s ({",".join(r["split_on_worker"])} on the worker), '
      f'pool {r["pool_s"]:.1f} s ({r["pool_placed"]} placed)')
print(f'prediction: ratio_one {r["ratio_one"]:.3f} (gate 0.87: {"pass" if r["gate_pass"] else "fail"}), '
      f'ratio_split {r["ratio_split"]:.3f}')
PY
}

show_round() { # show_round FILE
    python3 -I - "$1" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
a = r["arms"]
c = r.get("one_box_check")
print(f'round {r["round"]}: ' + (f'one box predicted {c["predicted_s"]:.1f} s at the sampled O against '
      f'{c["measured_s"]:.1f} s measured, error {c["error"]:+.1%}: {"VALID" if c["valid"] else "NOT VALID"}'
      if c else "no one-box check (the O series is missing): NOT VALID"))
one, spl, pool = (a[x]["makespan_s"] for x in ("one", "split", "pool"))
workstation-b = r["prediction"]["worker_alone_s"]
t_one = min(one, workstation-b)
print(f'round {r["round"]}: one {one} s, worker alone (simulated) {workstation-b:.1f} s, T_one {t_one:.1f} s, '
      f'split {spl} s, pool {pool} s, ratio_one {pool / t_one:.3f}, '
      f'ratio_split {pool / spl:.3f}, arms exit {r["arms_exit"]}, '
      f'pool cmp {[c["same"] for c in a["pool"].get("cmp") or []]}, cleaned {r["clean"]}')
PY
}

check_round() { # check_round ATTEMPT: ATTEMPT.check.json; empty when the series are missing
    python3 -I "$model" --profile "$profile" "${sigma_args[@]}" --check-round "$1" --json >"$1.check.json" 2>"$1.check.err" ||
        { : >"$1.check.json"; echo "round check failed: $(cat "$1.check.err")" >&2; }
}

split_for() { # split_for PREDICTION: the split arm's worker projects
    if [ -n "${M7_SPLIT:-}" ]; then echo "$M7_SPLIT"; return; fi
    python3 -I -c 'import json, sys; print(",".join(json.load(open(sys.argv[1]))["split_on_worker"]))' "$1"
}

created() { [ -f "$base/created.txt" ] && grep -qxF "$1" "$base/created.txt"; }

# Both halves of clean_attempt: cargo clean every target dir of one attempt
# on this box. Args: ATTEMPT SRC TOOLCHAIN PROJECT...; prints "CLEANED LEFT".
read -r -d '' clean_loop <<'EOF'
attempt=$1 src=$2 toolchain=$3; shift 3
n=0
for arm in one split pool interrupted; do
    for p in "$@"; do
        t=$attempt/$arm/$p
        [ -f "$t/CACHEDIR.TAG" ] || continue
        (cd "$src/$p" && CARGO_TARGET_DIR="$t" CARGO_BUILD_BUILD_DIR="$t" RUSTUP_TOOLCHAIN=$toolchain \
            RUSTUP_AUTO_INSTALL=0 nice -n 10 cargo clean --offline -q) && n=$((n + 1))
    done
done
left=$(ls -d "$attempt"/*/*/CACHEDIR.TAG 2>/dev/null | wc -l)
echo "$n $left"
EOF

clean_attempt() { # clean_attempt DIR: prints {"home": {"cleaned", "left"}, "worker": {...}}
    local dir=$1 hc hl wc wl
    case "$dir" in "$base"/round-*-a*) ;; *) die "refusing to clean $dir: not a round attempt under $base" ;; esac
    created "$dir" || die "refusing to clean $dir: this script did not create it ($base/created.txt)"
    read -r hc hl < <(bash -c "$clean_loop" clean "$dir" "$src" "$RUSTUP_TOOLCHAIN" "${projects[@]}")
    read -r wc wl < <(on_worker "bash -s -- '$dir' '$src' '$RUSTUP_TOOLCHAIN' ${projects[*]}" <<<"$clean_loop")
    printf '{"home": {"cleaned": %s, "left": %s}, "worker": {"cleaned": %s, "left": %s}}\n' \
        "${hc:-null}" "${hl:-null}" "${wc:-null}" "${wl:-null}"
}

# An attempt without its round JSON was cut off. run_round starts only when
# the arm root is absent on both boxes, so an arm root found here is that
# attempt's: move it into the attempt, then clean the attempt.
recover_cut_rounds() {
    local dir n
    [ -f "$base/created.txt" ] || return 0
    while read -r dir; do
        n=${dir##*/round-}; n=${n%%-a*}
        [ -f "$(round_json "$n")" ] && continue
        grep -qxF "$dir" "$base/recovered.txt" 2>/dev/null && continue
        echo "== recovering cut-off attempt $dir" >&2
        mkdir -p "$dir" && on_worker "mkdir -p '$dir'"
        [ -e "$arm_root" ] && mv "$arm_root" "$dir/interrupted"
        on_worker "test -e '$arm_root' && mv '$arm_root' '$dir/interrupted'; true"
        echo "   cleaned $(clean_attempt "$dir")" >&2
        prune_attempt "$dir"
        echo "$dir" >>"$base/recovered.txt"
    done <"$base/created.txt"
}

# prune_attempt DIR: after a round's results are written, its build output goes
# from both boxes (disks were filling). cleanup removes every
# cargo target under DIR, then each arm's moved tree; the arm's *.log files move
# to DIR/ARM.logs first, so only results stay (json, jsonl, logs, md).
read -r -d '' prune_loop <<'EOP'
dir=$1
scratch-clean --targets-under "$dir" >/dev/null
for arm in one split pool interrupted; do
    [ -d "$dir/$arm" ] || continue
    if ls "$dir/$arm"/*.log >/dev/null 2>&1; then
        mkdir -p "$dir/$arm.logs" && mv "$dir/$arm"/*.log "$dir/$arm.logs/"
    fi
    scratch-clean "$dir/$arm" >/dev/null
done
echo "$(du -sk "$dir" | cut -f1)"
EOP

prune_attempt() { # prune_attempt DIR: prints the KB each box still holds under DIR
    local dir=$1 home_kb worker_kb
    case "$dir" in "$base"/round-*-a*) ;; *) die "refusing to prune $dir: not a round attempt under $base" ;; esac
    created "$dir" || die "refusing to prune $dir: this script did not create it ($base/created.txt)"
    home_kb=$(bash -c "$prune_loop" prune "$dir")
    worker_kb=$(on_worker "bash -s -- '$dir'" <<<"$prune_loop")
    echo "pruned $dir: home ${home_kb:-?} KB left, worker ${worker_kb:-?} KB left" >&2
}

new_attempt() { # new_attempt N: a round directory that exists on neither box
    local k=1
    while [ -e "$base/round-$1-a$k" ] || on_worker "test -e '$base/round-$1-a$k'"; do k=$((k + 1)); done
    echo "$base/round-$1-a$k"
}

elapsed_s() { # seconds since the first round started; 0 before it has
    [ -f "$base/started_at" ] || { echo 0; return; }
    echo $(($(date +%s) - $(cat "$base/started_at")))
}

# M7_DEADLINE (epoch seconds), when set, also ends the run: no round starts that
# would not finish by then, taking a round as M7_ROUND_S (default 1000 s).
within_budget() {
    [ "$(elapsed_s)" -lt "$budget_s" ] || return 1
    [ -z "${M7_DEADLINE:-}" ] || [ $(($(date +%s) + ${M7_ROUND_S:-1000})) -lt "$M7_DEADLINE" ]
}

record_round() { # record_round N ATTEMPT ORDER SPLIT ARMS_EXIT CLEAN FIRST STARTED_S
    python3 -I - "$@" "$(round_json "$1")" <<'PY'
import json, os, sys
n, attempt, order, split, arms_exit, clean, first, started_s, out = sys.argv[1:10]
arms = {}
for line in open(os.path.join(attempt, "arms.jsonl")):
    if line.strip():
        a = json.loads(line)
        arms[a["arm"]] = a
pred = json.load(open(attempt + ".prediction.json"))
check_path = attempt + ".check.json"
check = json.load(open(check_path)) if os.path.exists(check_path) and os.path.getsize(check_path) else {}
if arms.get("split", {}).get("split_on_worker"):
    # The arm chose its own division from a later probe (M7_SPLIT_MODEL).
    split = ",".join(arms["split"]["split_on_worker"])
watch = {box: json.load(open(f"{attempt}.watch.{box}.json")) for box in ("home", "worker")
         if os.path.exists(f"{attempt}.watch.{box}.json")}
pred.pop("split_options", None)
pred.pop("calibration", None)
offers = {box: json.load(open(f"{attempt}.capacity.{box}.json")) for box in ("home", "worker")}
rec = {"round": int(n), "attempt": attempt, "order": order, "split": split, "arms_exit": int(arms_exit),
       "first_in_session": first == "1", "started_s": int(started_s),
       "capacity_before_round": offers, "prediction": pred,
       "one_box_check": check.get("one_box_check"), "capacity_series": check.get("capacity_series"),
       "arms": arms, "clean": json.loads(clean), "foreign_watch": watch}
tmp = out + ".tmp"
with open(tmp, "w") as f:
    json.dump(rec, f)
os.replace(tmp, out)
PY
}

# Foreign-load watch: sampled on both boxes for the whole run, judged per round.
# The worker's batch service runs gates outside any lease; a round one overlapped
# is set aside (set_aside_if_gate) and run again.
foreign_watch=${M7_WATCH_BATCH:-0}
watch_script=$repo/bench/m7_foreign_watch.py
watch_stop=$base/foreign.stop

start_foreign_watch() {
    [ "$foreign_watch" = 1 ] || return 0
    rm -f "$watch_stop"
    on_worker "mkdir -p '$base'; rm -f '$watch_stop'; exec python3 -I - sample '$watch_stop' 5" <"$watch_script" >>"$base/foreign.worker.jsonl" 2>"$base/foreign.worker.err" &
    python3 -I "$watch_script" sample "$watch_stop" 5 /nonexistent >>"$base/foreign.home.jsonl" 2>"$base/foreign.home.err" &
    trap stop_foreign_watch EXIT
}

stop_foreign_watch() {
    [ "$foreign_watch" = 1 ] || return 0
    touch "$watch_stop"; ssh -S "$ctl" -o BatchMode=yes "$worker" "touch '$watch_stop'" 2>/dev/null
}

# batch_quiet_for SECONDS: the worker's batch cgroup has been idle that long.
batch_quiet_for() { python3 -I "$watch_script" quiet "$base/foreign.worker.jsonl" "$1"; }

# Gates cluster, and a round is about 15 minutes, so start one only after the
# batch has been idle for M7_QUIET_S (default 240 s); give up waiting after
# M7_QUIET_WAIT_MAX (default 3600 s) and start anyway, the gate check judges it.
wait_for_quiet_batch() {
    [ "$foreign_watch" = 1 ] || return 0
    local waited=0
    until batch_quiet_for "${M7_QUIET_S:-240}"; do
        [ "$waited" -lt "${M7_QUIET_WAIT_MAX:-3600}" ] || { echo "no ${M7_QUIET_S:-240} s quiet window on $worker in ${M7_QUIET_WAIT_MAX:-3600} s; starting anyway" >&2; return 0; }
        sleep 20; waited=$((waited + 20))
    done
    echo "batch quiet for ${M7_QUIET_S:-240} s after waiting $waited s" >&2
}

judge_foreign() { # judge_foreign ATTEMPT FROM_EPOCH TO_EPOCH: ATTEMPT.watch.{home,worker}.json
    [ "$foreign_watch" = 1 ] || return 0
    local box
    for box in home worker; do
        python3 -I "$watch_script" window "$base/foreign.$box.jsonl" "$2" "$3" >"$1.watch.$box.json"
    done
}

set_aside_if_gate() { # set_aside_if_gate N ATTEMPT: round N's JSON becomes round-N.gate-overlap-aK.json
    [ "$foreign_watch" = 1 ] || return 0
    [ "$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["overlap"])' "$2.watch.worker.json")" = True ] || return 0
    mv "$(round_json "$1")" "$base/round-$1.gate-overlap-${2##*-}.json"
    echo "== round $1 (${2##*/}) set aside: a land gate ran on $worker during it ($(cat "$2.watch.worker.json")); running it again" >&2
}

# loaded_invalid_streak N: succeeds when rounds N-2 to N are all invalid (a build
# failed, or the simulator missed the one-box arm by more than 10%) and home's
# 1-minute load averaged above its thread count in each. The rule set on
# 2026-11-15: stop there and report; do not take a hold on home.
loaded_invalid_streak() {
    [ "$foreign_watch" = 1 ] && [ "$1" -ge 3 ] || return 1
    python3 -I - "$repo/bench" "$base" "$1" <<'PY' >&2
import json, os, sys
sys.path.insert(0, sys.argv[1])
import m7_decide_report as rep
base, n = sys.argv[2], int(sys.argv[3])
rows = []
for k in (n - 2, n - 1, n):
    path = os.path.join(base, f"round-{k}.json")
    if not os.path.exists(path):
        sys.exit(1)
    r = json.load(open(path))
    load = ((r.get("foreign_watch") or {}).get("home") or {}).get("mean_load1")
    nproc = r["capacity_before_round"]["home"]["nproc"]
    invalid = not (rep.round_ok(r) and rep.sim_valid(r))
    rows.append((k, invalid, load, nproc))
    if not (invalid and load is not None and load > nproc):
        sys.exit(1)
print("m7_decide: three rounds in a row invalid with home loaded: " +
      "; ".join(f"round {k} home load {l:.1f} on {p} threads" for k, _, l, p in rows) + ". Stopping.")
PY
}

arms_complete() { # arms_complete ATTEMPT: all three arms reported
    [ -f "$1/arms.jsonl" ] && [ "$(grep -c '"arm"' "$1/arms.jsonl")" -eq 3 ]
}

run_round() { # run_round N FIRST
    local n=$1 first=$2 order attempt split code clean started
    order=$(order_of "$n")
    [ -f "$base/started_at" ] || date +%s >"$base/started_at"
    started=$(elapsed_s)
    require_master
    disk_ok || die "round $n not started: under $min_free_gb GB free. Free space on that box (old trees under $m7), then rerun; finished rounds are skipped."
    { [ ! -e "$arm_root" ] && on_worker "test ! -e '$arm_root'"; } ||
        die "round $n not started: $arm_root exists on one box and this script did not leave it. Move it away, then rerun."
    attempt=$(new_attempt "$n")
    echo "$attempt" >>"$base/created.txt"
    echo "== round $n of $rounds: $attempt, order $order, load home $(cut -d' ' -f1 /proc/loadavg), worker $(on_worker "cut -d' ' -f1 /proc/loadavg")" >&2
    measure_capacity "$attempt"
    predict "$attempt" || die "round $n: the simulator failed, see $attempt.prediction.err"
    show_prediction "$attempt.prediction.json" >&2
    split=$(split_for "$attempt.prediction.json")
    echo "split arm: $split on the worker" >&2
    t_from=$(date +%s)
    "$repo/bench/m7_arms.sh" "$worker" "$attempt" "$order" "$split" >"$attempt.arms.out" 2>"$attempt.arms.err"
    code=$?
    judge_foreign "$attempt" "$t_from" "$(date +%s)"
    arms_complete "$attempt" || { require_master; die "round $n: bench/m7_arms.sh exited $code before all three arms ran; see $attempt.arms.err. Rerun to retry the round."; }
    check_round "$attempt"
    clean=$(clean_attempt "$attempt")
    prune_attempt "$attempt"
    record_round "$n" "$attempt" "$order" "$split" "$code" "$clean" "$first" "$started"
    echo "$attempt" >>"$base/recovered.txt"
    show_round "$(round_json "$n")" >&2
}

plan() {
    echo "m7_decide: dry run; nothing is built or cleaned"
    if master_ok; then
        echo "ssh master $ctl: open, and a BatchMode command goes through it"
    else
        echo "ssh master $ctl: MISSING. A real run stops here with exit 3, and never falls back to one box."
        master_recipe
        exit 3
    fi
    echo "home $(hostname), worker $worker ($(on_worker hostname 2>/dev/null || echo unreachable)), $rounds rounds, projects ${projects[*]}"
    echo "sources $src; rounds kept in $base; finished: $(finished_rounds)"
    echo "xcom $xcom: $([ -x "$xcom" ] && echo present || echo MISSING)"
    echo "budget: no round starts after 8 h from the first ($([ -f "$base/started_at" ] && echo "started $(elapsed_s) s ago" || echo "not started")); a Go needs 5 finished rounds, No-go and No spare capacity need 6 valid ones (one-box error within 10%)"
    echo "env: RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN RUSTUP_AUTO_INSTALL=$RUSTUP_AUTO_INSTALL SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH"
    if disk_ok 2>&1; then echo "disk: enough for the next round"; else echo "disk: the next round would be refused"; fi
    local n
    for n in $(seq "$rounds"); do
        [ -f "$(round_json "$n")" ] && { echo "round $n: done"; continue; }
        echo "round $n: order $(order_of "$n")"
    done
    local probe
    probe=$base/dry-run-$(date +%Y%m%dT%H%M%S)
    mkdir -p "$base"
    measure_capacity "$probe"
    predict "$probe" || die "the simulator failed, see $probe.prediction.err"
    show_prediction "$probe.prediction.json"
    echo "split arm: $(split_for "$probe.prediction.json") on the worker"
    echo "capacities and prediction kept in $probe.*"
}

[ -d "$src" ] || die "no source parent $src"
for p in "${projects[@]}"; do [ -d "$src/$p" ] || die "no source tree $src/$p"; done

if [ "$dry" -eq 1 ]; then
    plan
    exit 0
fi
require_master

mkdir -p "$base"
exec 9>"$base/.lock"
flock -n 9 || die "another m7_decide holds $base/.lock"
recover_cut_rounds
first=1 stopped=0
start_foreign_watch
for n in $(seq "$rounds"); do
    [ -f "$(round_json "$n")" ] && { echo "== round $n: done, skipped" >&2; continue; }
    tries=0
    while [ ! -f "$(round_json "$n")" ]; do
        wait_for_quiet_batch
        within_budget || { echo "== round $n not started: $(elapsed_s) s since the first round, over the 8 h budget or the deadline ($(date -d "@${M7_DEADLINE:-0}" +%T)); reporting the finished rounds" >&2; break 2; }
        [ "$tries" -lt 6 ] || { echo "== round $n given up: set aside $tries times for land gates; going on to the next round" >&2; break; }
        run_round "$n" "$first"
        first=0; tries=$((tries + 1))
        set_aside_if_gate "$n" "$(tail -1 "$base/created.txt")"
    done
    if loaded_invalid_streak "$n"; then stopped=1; break; fi
done
stop_foreign_watch
[ "$stopped" -eq 0 ] && { ssh -S "$ctl" -O exit "$worker" >&2 || echo "m7_decide: ssh -O exit found no master to end" >&2; }
python3 -I "$reporter" "$base" "$rounds" >"$report.tmp" && mv "$report.tmp" "$report"
echo "== report $report" >&2
sed -n '/^## Verdict/,/^## Ratios/p' "$report" | sed '$d'
[ "$stopped" -eq 0 ] || exit 5
