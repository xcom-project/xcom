#!/usr/bin/env bash
# The sweep's spread arm emulated over hand-paired direct TLS, from mac-laptop, workstation-a and workstation-b already held:
#   bench/spread_overhead_emulate.sh OUT_DIR ROUNDS HOLD_PREFIX
# Each round runs these arms of bench/m10_payload.sh's sweep (N=144, P=28, home workstation-a, worker workstation-b) in a
# rotating order:
#   d16        the trial's direct arm: the worker has all 16 of workstation-b's threads
#   d14        the worker under `taskset -c 2-15`, the cpuset Nomad gives a spread worker on workstation-b
#              (nomad/workstation-b/nomad.hcl reserves cores 0-1; nomad.slice cpuset.cpus is 2-15)
#   o14w12     d14, and the worker's whole process tree stopped (SIGSTOP) for 1.2 s from its first unit:
#              a grant that overlaps the run, the worker joining 1.2 s after home starts
#   o14w08     the same with 0.8 s, a grant wait cut by 0.4 s
#   o16w12     o14w12 with all 16 threads, the overlap alone
#   p14w12     xcom's own late join: a pending source lists the worker 1.2 s after xcom first reads it, the worker
#              under `taskset -c 2-15`; no freezer. This is the spread engine's overlap without the scheduler daemon.
#   p14w08     the same with 0.8 s
#              A p arm empties the home's admission cache first: the spread engine gives every run a fresh
#              XCOM_STATE_DIR, so a granted worker is never in the cache. A c arm (c14w12) keeps the cache.
# The stop is made on workstation-b by a watcher that polls the worker's descendants each millisecond and stops the
# tree when the first process running m10_unit.sh appears: after the worker's probe, and after home has
# started its own units. Only port 7620 is open on workstation-b's tailnet (nixos/shared/workstation.nix), so the
# trigger cannot come from workstation-a.
# Leaves rK.ARM.json (m10_payload.sh's line), rK.ARM.xcom.jsonl (xcom's per-unit log) and, for a stopped
# arm, rK.ARM.freezer.log in OUT_DIR.
set -uo pipefail
[ $# -eq 3 ] || { sed -n 2,3p "$0" >&2; exit 2; }
out=$1 rounds=$2 prefix=$3
mkdir -p "$out"
S=/work/xcom-spread M=/work/xcom-m10 XCOM=${OVH_XCOM:-/work/xcom-spread/bin/xcom}
D=$S/ovh-$(date +%m%d%H%M)
ZERO_IP=$(host-registry get workstation-b tailnet-ip)
PORT=7620
# A ControlPath under OUT_DIR is longer than the 104 bytes a socket path may have on macOS.
cm=$(mktemp -d /tmp/ovh-cm.XXXXXX)
ssh_opts=(-o LogLevel=ERROR -o BatchMode=yes -o ControlMaster=auto -o "ControlPath=$cm/%h" -o ControlPersist=300)
box() { local b=$1; shift; ssh "${ssh_opts[@]}" "$(host-registry get "$b" ssh)" bash -s <<<"export PATH=\$HOME/.local/bin:\$PATH; $*"; }
put() { ssh "${ssh_opts[@]}" "$(host-registry get "$1" ssh)" "cat >$2"; } # put BOX PATH: stdin to PATH on BOX
log() { echo "$(date -u +%FT%TZ) $*" | tee -a "$out/emulate.log" >&2; }

setup() {
    box workstation-a "set -e; mkdir -p -m 700 $D $D/home" || return 1
    box workstation-b "set -e; mkdir -p -m 700 $D $D/worker" || return 1
    put workstation-b "$D/freezer.py" <<'PY'
import os, signal, sys, time
pid_file, hold_s, log = sys.argv[1], float(sys.argv[2]), sys.argv[3]
# A child is listed under the thread that forked it, and the agent spawns from threads other than its first.
def children(pid):
    out = []
    try:
        for tid in os.listdir(f"/proc/{pid}/task"):
            out += [int(c) for c in open(f"/proc/{pid}/task/{tid}/children").read().split()]
    except OSError:
        pass
    return out
def tree(root):
    seen, todo = [], [root]
    while todo:
        p = todo.pop(); seen.append(p); todo.extend(children(p))
    return seen
def runs_unit(pid):
    try:
        return b"m10_unit" in open(f"/proc/{pid}/cmdline", "rb").read()
    except OSError:
        return False
def signal_all(pids, sig):
    for p in pids:
        try: os.kill(p, sig)
        except ProcessLookupError: pass
root = int(open(pid_file).read())
open(log, "w").write("watching\n")
until = time.time() + 300
while time.time() < until:
    pids = tree(root)
    if any(runs_unit(p) for p in pids[1:]):
        break
    time.sleep(0.001)
else:
    open(log, "a").write("no unit came\n"); sys.exit(1)
t_stop = time.time()
signal_all(pids, signal.SIGSTOP); pids = tree(root); signal_all(pids, signal.SIGSTOP)
time.sleep(hold_s)
signal_all(tree(root), signal.SIGCONT)
open(log, "a").write(f"stopped {len(pids)} processes at {t_stop:.3f} for {time.time() - t_stop:.3f} s\n")
PY
    local home_id worker_id
    home_id=$(box workstation-a "XCOM_STATE_DIR=$D/home $XCOM id --json" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["device_id"])') || return 1
    worker_id=$(box workstation-b "XCOM_STATE_DIR=$D/worker $XCOM id --json" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["device_id"])') || return 1
    box workstation-a "XCOM_STATE_DIR=$D/home $XCOM trust add $worker_id --name workstation-b --role worker >/dev/null" || return 1
    box workstation-b "XCOM_STATE_DIR=$D/worker $XCOM trust add $home_id --name home --role home >/dev/null" || return 1
    box workstation-a "printf '{\"workers\":[{\"name\":\"workstation-b\",\"addresses\":[\"$ZERO_IP\"],\"tls_port\":$PORT,\"device_id\":\"$worker_id\",\"arch\":\"x86_64\"}],\"pending\":false}' >$D/workers.json" || return 1
    box workstation-a "printf '{\"workers\":[],\"pending\":true}' >$D/pending.json" || return 1
    put workstation-a "$D/pending-source.sh" <<'SH' || return 1
marker=$1
delay=$2
dir=${marker%/*}
first=$marker.first-pending
if [ ! -e "$first" ]; then
    if [ -e "$marker" ]; then
        echo false >"$first"
    else
        echo true >"$first"
        (sleep "$delay"; touch "$marker") </dev/null >/dev/null 2>&1 &
        exec cat "$dir/pending.json"
    fi
fi
[ -e "$marker" ] && exec cat "$dir/workers.json"
exec cat "$dir/pending.json"
SH
    log "paired by hand under $D on workstation-a and workstation-b"
}

worker_up() { # worker_up CPUS: CPUS is all or a taskset list
    local pin=""; [ "$1" = all ] || pin="taskset -c $1"
    box workstation-b "set -e; ss -ltn | grep -q ':$PORT ' && { echo 'port $PORT in use' >&2; exit 1; }
cd $D; XCOM_STATE_DIR=$D/worker setsid nohup $pin $XCOM serve --listen $ZERO_IP:$PORT >serve.log 2>&1 </dev/null & echo \$! >serve.pid
for i in \$(seq 50); do ss -ltn | grep -q ':$PORT ' && exit 0; sleep 0.2; done; echo 'worker did not listen' >&2; exit 1"
}

worker_down() {
    box workstation-b "[ -f $D/freezer.pid ] && kill \$(cat $D/freezer.pid) 2>/dev/null; rm -f $D/freezer.pid
[ -f $D/serve.pid ] && kill -CONT \$(cat $D/serve.pid) 2>/dev/null; [ -f $D/serve.pid ] && kill \$(cat $D/serve.pid) 2>/dev/null; rm -f $D/serve.pid
for i in \$(seq 25); do ss -ltn | grep -q ':$PORT ' || exit 0; sleep 0.2; done; echo 'port $PORT still in use' >&2; exit 1"
}

freezer_up() { # freezer_up SECONDS
    box workstation-b "cd $D; rm -f $D/freezer.log; nohup python3 -I $D/freezer.py $D/serve.pid $1 $D/freezer.log >/dev/null 2>&1 </dev/null & echo \$! >$D/freezer.pid
for i in \$(seq 50); do grep -q watching $D/freezer.log 2>/dev/null && exit 0; sleep 0.1; done; exit 1"
}

quiet() { # both boxes under 1 busy core over 3 s, for up to 90 s
    local busy a z
    for _ in $(seq 15); do
        busy=0
        for z in workstation-a workstation-b; do
            a=$(box $z "a=\$(awk '/^cpu /{print \$2+\$3+\$4+\$7+\$8+\$9}' /proc/stat); sleep 3; b=\$(awk '/^cpu /{print \$2+\$3+\$4+\$7+\$8+\$9}' /proc/stat); awk -v a=\$a -v b=\$b 'BEGIN{print ((b-a)/300 < 1.0) ? 0 : 1}'")
            busy=$((busy + a))
        done
        [ "$busy" -eq 0 ] && return 0
    done
    return 1
}

arm() { # arm K NAME CPUS FREEZE_S
    local k=$1 name=$2 cpus=$3 freeze=$4 lab
    lab=t-ovh-r$k-$name
    worker_up "$cpus" || { log "r$k $name: worker did not start"; return 1; }
    local source="cat $D/workers.json" marker="$D/joined.$lab"
    local sample="$out/r$k.$name.json"
    case $freeze in
        p*|c*)
            box workstation-a "rm -f '$marker' '$marker.first-pending'" || return 1
            if [[ $freeze == p* ]]; then box workstation-a ": >$D/home/workers.json" || return 1; fi
            source="sh $D/pending-source.sh $marker ${freeze:1}" ;;
        0) ;;
        *) freezer_up "$freeze" || { log "r$k $name: freezer did not start"; worker_down; return 1; } ;;
    esac
    box workstation-a "export M10_ROOT=$M M10_XCOM=$XCOM M10_POOL_SOURCE='$source' XCOM_STATE_DIR=$D/home; cpu-scope ${prefix}workstation-a -- $M/bin/m10_payload.sh sweep 144 28 $lab" >"$sample"
    case $freeze in
        p*|c*)
            local first_pending
            first_pending=$(box workstation-a "cat '$marker.first-pending' 2>/dev/null")
            python3 -I - "$sample" "$first_pending" <<'PY'
import json, sys
from pathlib import Path

path = Path(sys.argv[1])
sample = json.loads(path.read_text())
first_pending = {"true": True, "false": False}.get(sys.argv[2])
sample["first_source_pending"] = first_pending
sample["valid"] = first_pending is True
path.write_text(json.dumps(sample) + "\n")
PY
            ;;
    esac
    box workstation-a "cat $M/out/$lab/xcom.jsonl" >"$out/r$k.$name.xcom.jsonl"
    box workstation-a "cat $M/out/$lab/stderr.txt" >"$out/r$k.$name.stderr.txt"
    case $freeze in 0|p*|c*) ;; *) box workstation-b "cat $D/freezer.log" >"$out/r$k.$name.freezer.log" ;; esac
    # scratch-clean starts a sweep that took about a core on workstation-a, so the out directories
    # go at the end, not between arms.
    done_dirs="$done_dirs $M/out/$lab"
    worker_down || log "r$k $name: worker still listening"
    log "r$k $name $(cut -c1-160 "$out/r$k.$name.json" | tr -d '\n')"
}

done_dirs=""
ARMS=(${OVH_ARMS:-d16:all:0 d14:2-15:0 o14w12:2-15:1.2 o14w08:2-15:0.8 o16w12:all:1.2 p14w12:2-15:p1.2 p14w08:2-15:p0.8})
setup || { log "setup failed"; exit 1; }
for k in $(seq 1 "$rounds"); do
    quiet || log "r$k: boxes not quiet after 90 s; running anyway"
    n=${#ARMS[@]}
    for i in $(seq 0 $((n - 1))); do
        IFS=: read -r name cpus freeze <<<"${ARMS[$(( (i + k) % n ))]}"
        arm "$k" "$name" "$cpus" "$freeze"
    done
done
worker_down >/dev/null 2>&1
box workstation-a "scratch-clean $done_dirs $D" >/dev/null 2>&1
box workstation-b "scratch-clean $D" >/dev/null 2>&1
log "done; state dirs under $D handed to scratch-clean on both boxes"
