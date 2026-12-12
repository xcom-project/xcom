#!/usr/bin/env bash
# One M7 round, on the home box (workstation-a) from the repository root:
#   bench/m7_arms.sh WORKER_IP ROUND_DIR ORDER SPLIT
# ORDER  the arms in run order, comma-separated: a rotation of one,split,pool.
# SPLIT  the projects the split arm builds on the worker, comma-separated; the
#        rest build at home. Take it from the simulator before the run.
#        With M7_SPLIT_MODEL set (M7b), SPLIT only has to be valid: the arm
#        picks its own division just before it starts, see below.
# Every ssh to the worker, and xcom's own, goes over the one ssh master at
# $XCOM_SSH_CONTROL_PATH (default ~/.xcom-ssh/workstation-b), opened once by hand from
# a session that holds a key to the worker; workstation-a has none. bench/m7_decide.sh
# checks that master before each round. Run this script under nohup or in the
# foreground; no session has to stay open for it.
# ROUND_DIR is an absolute path under $HOME that does not exist yet on either
# box. Every arm builds cold at the same absolute path, ~/xcom-bench/m7/arm,
# so the pool's output compares byte for byte with the one-box output; after
# an arm the tree moves to ROUND_DIR/ARM on the box that built it.
#
# Arms, all three builds started together, every cargo at nice 10:
#   one    bench/m7_together.sh at home
#   split  m7_together.sh at home for the rest, on the worker for SPLIT, by ssh
#   pool   one `xcom run --workers WORKER_IP --speed WORKER_IP=SPEED --slope S`
#          at home wrapping m7_together.sh. SPEED is $M7_WORKER_SPEED, default
#          0.78, workstation-b's measured compile speed per thread against home's
#          (bench/m7_thread_speed.py; workstation-c has its own), S the
#          fitted slope in bench/data/m7/tax-fit.json, so xcom and the
#          simulator use one number each. xcom runs with
#          XCOM_SSH_CONTROL_PATH set, over the master, and RUSTUP_TOOLCHAIN set
#          to $M7_TOOLCHAIN (default stable), which xcom passes on to the
#          worker's agent and doctor (src/ssh.rs, WorkerUser::prefix). xcom itself is not niced:
#          its services run at nice 0 and a placed process takes its stub's nice
#          (design rule 5), and the stubs are cargo's children at nice 10.
#          bench/m7_agent_cpu.py on the worker counts the agents' CPU and the
#          nice of each placed process.
#
# Split division per arm (M7_SPLIT_MODEL, a program with m7b_model.py's
# arguments): just before the split arm it probes both boxes' capacity
# (bench/m7_capacity.py), runs the model on those two answers and builds the
# division with the lowest bound. The probes, the model's answer with the
# bound of every division, and the choice are kept in ROUND_DIR as
# split.capacity.home.json, split.capacity.worker.json and split.choice.json,
# and the split arm's line in arms.jsonl carries "split_on_worker",
# "division_bounds" and "capacity_before_arm". Without it the split is SPLIT,
# as in M7.
#
# Sampler, in all three arms: from the start of the arm, on both boxes, every
# 30 s, bench/m7_capacity.py --series runs the 200 ms probe, one nice-10
# spinner per slot (home nproc - 1, worker nproc). A sample's O is the CPU the
# spinners received plus the CPU our own builds received in that window, read
# from schedstat of the arm's process tree (home: m7_together.sh, or xcom run
# for the pool; worker: the split's bash, or the pool's xcom agents; none for
# the one-box arm). Series: ROUND_DIR/ARM.O.home.jsonl and ARM.O.worker.jsonl,
# one line per sample, {t, O, nproc, slots, spin, own, run_share}, t in
# seconds from the arm's start. bench/m7_sim.py --check-round reads them.
# Overhead: about 200 ms of spinning per slot every 30 s, 0.67 % of the slots.
#
# Prints one JSON line per arm in run order, also kept in ROUND_DIR/arms.jsonl:
#   {"arm", "position", "makespan_s", "builds", "xcom_offer": {home, worker},
#    "offered_threads": {home, worker}, "o_samples": {home, worker},
#    "own_cpu_s": {home, worker},
#    "foreign_cpu_s": {home, worker}, "ok", "cmp"}
# Both offers are read on both boxes just before the arm. xcom_offer is the
# median of 3 readings by src/offer.rs's formula (bench/m7_m5_offer.py), what
# placement counts; offered_threads is what nice-10 work gets
# (bench/m7_offer.py), what the builds can use.
# foreign_cpu_s is a box's busy CPU over the arm less the arm's own CPU there.
# cmp (pool only) is bench/m7_identity.py check of each project against the
# one-box tree of this round, outside bench/data/m7/PROJECT-exempt.txt.
# Exits 0 when every build exits 0 and every cmp passes.
#
# Disk: one arm leaves about 3.7 GB, so a round leaves about 11 GB at home.
# This script deletes nothing; M7 must clear old rounds between rounds.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

[ $# -eq 4 ] || { sed -n 2,6p "$0" >&2; exit 2; }
worker=$1 round=$2 order=$3 split=$4
repo=$(cd "$(dirname "$0")/.." && pwd)
# M7_PROJECTS, M7_SRC and M7_EXEMPT_DIR replace the workload for a smoke test
# of this script on small trees; M7 itself sets none of them.
read -r -a projects <<<"${M7_PROJECTS:-nushell rust-analyzer tracker}"
exempt_dir=${M7_EXEMPT_DIR:-$repo/bench/data/m7}
toolchain=${M7_TOOLCHAIN:-stable}
remote_env="${M7_SRC:+M7_SRC=$M7_SRC }${M7_ROOT:+M7_ROOT=$M7_ROOT }M7_TOOLCHAIN=$toolchain"
m7=${M7_ROOT:-$HOME/xcom-bench/m7}
arm_root=$m7/arm
xcom=${XCOM:-$m7/xcom-target/x86_64-unknown-linux-musl/release/xcom}
tck=$(getconf CLK_TCK)
ctl=${XCOM_SSH_CONTROL_PATH:-$HOME/.xcom-ssh/workstation-b}
worker_speed=${M7_WORKER_SPEED:-0.78}
sample_every=30
fit=$repo/bench/data/m7/tax-fit.json
slope=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["slope"])' "$fit") \
    || { echo "m7_arms: cannot read the fitted slope from $fit" >&2; exit 2; }

on_worker() { ssh -o BatchMode=yes -o ControlPath="$ctl" "$worker" "$@"; }
die() { echo "m7_arms: $*" >&2; exit 2; }

case "$round" in "$HOME"/*) ;; *) die "ROUND_DIR must be an absolute path under $HOME, the same on both boxes" ;; esac
[ -e "$round" ] && die "$round exists; each round needs a new directory"
on_worker "test ! -e '$round'" || die "$round exists on the worker"
[ -e "$arm_root" ] && die "$arm_root exists at home; move it into its round first"
on_worker "test ! -e '$arm_root'" || die "$arm_root exists on the worker; move it into its round first"
IFS=, read -r -a arms <<<"$order"
[ "$(printf '%s\n' "${arms[@]}" | sort | tr '\n' ,)" = "one,pool,split," ] || die "ORDER must name one, split and pool once each"
set_split() { # set_split COMMA_LIST: the projects the split arm builds on the worker
    split=$1
    IFS=, read -r -a on_split_worker <<<"$split"
    at_home=()
    local p
    for p in "${projects[@]}"; do [[ ",$split," == *",$p,"* ]] || at_home+=("$p"); done
    [ ${#on_split_worker[@]} -ge 1 ] && [ ${#at_home[@]} -ge 1 ] || die "SPLIT must leave at least one project on each box"
}
set_split "$split"
[ -x "$xcom" ] || die "no xcom at $xcom; bench/m7a_prep.sh builds it (or set XCOM)"
mkdir -p "$round" && on_worker "mkdir -p '$round'"

busy_ticks='awk "/^cpu /{print \$2+\$3+\$4+\$7+\$8+\$9}" /proc/stat'
home_busy() { bash -c "$busy_ticks"; }
worker_busy() { on_worker "$busy_ticks"; }

offers() { # offers ARM: both boxes' offer as xcom reads it, then what nice-10 work gets
    python3 -I "$repo/bench/m7_m5_offer.py" 3 >"$round/$1.xcom-offer.home.json" &
    on_worker 'python3 -I - 3' <"$repo/bench/m7_m5_offer.py" >"$round/$1.xcom-offer.worker.json" &
    wait
    python3 -I "$repo/bench/m7_offer.py" 2 >"$round/$1.offer.home.json" &
    on_worker 'python3 -I - 2' <"$repo/bench/m7_offer.py" >"$round/$1.offer.worker.json" &
    wait
}

run_one() {
    "$repo/bench/m7_together.sh" "$arm_root" "${projects[@]}" >"$round/one.home.json" 2>"$round/one.err" &
    echo $! >"$round/one.home.pid"
    wait $!
}

# choose_split: probe both boxes now and take the model's division for them.
choose_split() {
    python3 -I "$repo/bench/m7_capacity.py" --slots "$(($(nproc) - 1))" >"$round/split.capacity.home.json" &
    on_worker 'python3 -I - --slots "$(nproc)"' <"$repo/bench/m7_capacity.py" >"$round/split.capacity.worker.json" &
    wait
    python3 -I "$M7_SPLIT_MODEL" --round "$round/split.capacity.home.json" "$round/split.capacity.worker.json" --json \
        >"$round/split.choice.json" 2>"$round/split.choice.err" || die "the split model failed, see $round/split.choice.err"
    set_split "$(python3 -I -c 'import json, sys; print(",".join(json.load(open(sys.argv[1]))["split_on_worker"]))' "$round/split.choice.json")"
    echo "split arm: $split on the worker, chosen from the capacity probed just now" >&2
}

run_split() {
    "$repo/bench/m7_together.sh" "$arm_root" "${at_home[@]}" >"$round/split.home.json" 2>"$round/split.err" &
    local home=$!
    echo "$home" >"$round/split.home.pid"
    # The remote shell execs bash, so the pid it writes is the build driver's.
    on_worker "echo \$\$ >'$round/split.worker.pid'; $remote_env exec bash -s -- '$arm_root' ${on_split_worker[*]}" \
        <"$repo/bench/m7_together.sh" >"$round/split.worker.json" 2>"$round/split.worker.err" &
    local away=$!
    wait "$home"; wait "$away"
}

run_pool() {
    local stop="$round/pool.agent-stop"
    on_worker "nice -n 10 python3 -I - '$stop'" <"$repo/bench/m7_agent_cpu.py" >"$round/pool.agent.json" &
    local sampler=$!
    sleep 1
    # xcom exports the git top level of its working directory, or the
    # directory itself, plus its CARGO_TARGET_DIR. The source parent is not in
    # git, so starting there exports every project's tree and the arm root.
    (cd "${M7_SRC:-$m7/src}" && XCOM_SSH_CONTROL_PATH=$ctl RUSTUP_TOOLCHAIN=$toolchain CARGO_TARGET_DIR=$arm_root \
        CARGO_BUILD_BUILD_DIR=$arm_root exec "$xcom" run --workers "$worker" --speed "$worker=$worker_speed" \
        --slope "$slope" --log "$round/pool.jsonl" -- \
        "$repo/bench/m7_together.sh" "$arm_root" "${projects[@]}" >"$round/pool.home.json" 2>"$round/pool.err") &
    local xcom_pid=$!
    echo "$xcom_pid" >"$round/pool.home.pid"
    wait "$xcom_pid"
    echo $? >"$round/pool.xcom-exit"
    on_worker "touch '$stop'"
    wait "$sampler"
}

# start_samplers ARM: both boxes' O series for the arm; stop_samplers ends them.
# The roots are the arm's process trees: pid files the run_ functions write.
start_samplers() {
    local arm=$1 home_roots=() worker_roots=()
    rm -f "$round/$arm.sampler-stop"
    case "$arm" in
        one) home_roots=(--root-file "$round/one.home.pid") ;;
        split) home_roots=(--root-file "$round/split.home.pid"); worker_roots=(--root-file "$round/split.worker.pid") ;;
        pool) home_roots=(--root-file "$round/pool.home.pid"); worker_roots=(--agents) ;;
    esac
    python3 -I "$repo/bench/m7_capacity.py" --series "$round/$arm.sampler-stop" --every "$sample_every" \
        --slots "$(($(nproc) - 1))" "${home_roots[@]}" >"$round/$arm.O.home.jsonl" 2>"$round/$arm.O.home.err" &
    home_sampler=$!
    on_worker "python3 -I - --series '$round/$arm.sampler-stop' --every $sample_every --slots \"\$(nproc)\" ${worker_roots[*]}" \
        <"$repo/bench/m7_capacity.py" >"$round/$arm.O.worker.jsonl" 2>"$round/$arm.O.worker.err" &
    worker_sampler=$!
}

stop_samplers() {
    touch "$round/$1.sampler-stop"
    on_worker "touch '$round/$1.sampler-stop'"
    wait "$home_sampler" "$worker_sampler"
}

move_trees() { # move_trees ARM
    [ -e "$arm_root" ] && mv "$arm_root" "$round/$1"
    [ "$1" = split ] && on_worker "test -e '$arm_root' && mv '$arm_root' '$round/split'"
    return 0
}

run_arm() { # run_arm ARM POSITION
    local arm=$1 h0 w0 t0 h1 w1 t1
    if [ "$arm" = split ] && [ -n "${M7_SPLIT_MODEL:-}" ]; then choose_split; fi
    offers "$arm"
    h0=$(home_busy); w0=$(worker_busy); start_samplers "$arm"; t0=$(date +%s.%N)
    "run_$arm"
    t1=$(date +%s.%N); h1=$(home_busy); w1=$(worker_busy)
    stop_samplers "$arm"
    move_trees "$arm"
    printf '{"arm": "%s", "position": %d, "t0": %s, "t1": %s, "home_ticks": %d, "worker_ticks": %d, "tck": %d}\n' \
        "$arm" "$2" "$t0" "$t1" $((h1 - h0)) $((w1 - w0)) "$tck" >"$round/$arm.window.json"
}

cmp_pool() { # writes ROUND_DIR/pool.cmp.json, one line per project
    local p
    : >"$round/pool.cmp.json"
    for p in "${projects[@]}"; do
        python3 -I "$repo/bench/m7_identity.py" check "$round/one/$p" "$round/pool/$p" \
            "$exempt_dir/$p-exempt.txt" | sed "s/^{/{\"project\": \"$p\", /" >>"$round/pool.cmp.json"
    done
}

echo "== round $round, order $order, split on the worker: $split, load home $(cut -d' ' -f1 /proc/loadavg), worker $(on_worker "cut -d' ' -f1 /proc/loadavg")" >&2
position=0
for arm in "${arms[@]}"; do
    position=$((position + 1))
    echo "== arm $position: $arm" >&2
    run_arm "$arm" "$position"
done
cmp_pool

python3 -I - "$round" "${#projects[@]}" "${arms[@]}" <<'PY' | tee "$round/arms.jsonl"
import json, os, sys
round_dir, arms = sys.argv[1], sys.argv[3:]
projects = range(int(sys.argv[2]))

def load(name):
    path = os.path.join(round_dir, name)
    if not os.path.exists(path) or os.path.getsize(path) == 0:
        return None
    lines = [json.loads(l) for l in open(path) if l.strip()]
    return lines if name.endswith("cmp.json") else lines[-1]

def rows(name):
    path = os.path.join(round_dir, name)
    return [l for l in open(path) if l.strip()] if os.path.exists(path) else []

ok_all = True
for arm in arms:
    w = load(f"{arm}.window.json")
    home, away = load(f"{arm}.home.json"), load(f"{arm}.worker.json")
    agent = load(f"{arm}.agent.json")
    own_home = home["own_cpu_s"] if home else None
    own_worker = away["own_cpu_s"] if away else agent["own_cpu_s"] if agent else 0.0
    builds = {**(home or {}).get("builds", {}), **(away or {}).get("builds", {})}
    box = lambda ticks: ticks / w["tck"]
    line = {
        "arm": arm, "position": w["position"], "round": round_dir,
        "makespan_s": round(w["t1"] - w["t0"], 1),
        "builds": builds,
        "xcom_offer": {"home": (load(f"{arm}.xcom-offer.home.json") or {}).get("median"),
                       "worker": (load(f"{arm}.xcom-offer.worker.json") or {}).get("median")},
        "o_samples": {box: len(rows(f"{arm}.O.{box}.jsonl")) for box in ("home", "worker")},
        "offered_threads": {"home": (load(f"{arm}.offer.home.json") or {}).get("offered_threads"),
                            "worker": (load(f"{arm}.offer.worker.json") or {}).get("offered_threads")},
        "own_cpu_s": {"home": own_home, "worker": own_worker},
        "foreign_cpu_s": {"home": None if own_home is None else round(box(w["home_ticks"]) - own_home, 1),
                          "worker": None if own_worker is None else round(box(w["worker_ticks"]) - own_worker, 1)},
    }
    ok = len(builds) == len(projects) and all(b["exit"] == 0 for b in builds.values())
    if arm == "pool":
        line["agent"] = agent
        line["xcom_exit"] = int(open(os.path.join(round_dir, "pool.xcom-exit")).read())
        line["cmp"] = load("pool.cmp.json")
        ok = ok and line["cmp"] is not None and all(c["same"] for c in line["cmp"])
    if arm == "split" and load("split.choice.json"):
        choice = load("split.choice.json")
        line["split_on_worker"] = choice["split_on_worker"]
        line["division_bounds"] = choice["divisions"]
        line["capacity_before_arm"] = {box: load(f"split.capacity.{box}.json") for box in ("home", "worker")}
    line["ok"] = ok
    ok_all = ok_all and ok
    print(json.dumps(line))
sys.exit(0 if ok_all else 1)
PY
exit "${PIPESTATUS[0]}"
