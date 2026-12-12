#!/usr/bin/env bash
# M6 done-check, on the home box from the repository root:
#   bench/m6_kill.sh WORKER_IP [CASE]
# CASE is one of a b c d e (d and e with their controls); the default runs all. With
# XCOM_SSH_CONTROL_PATH set, every ssh runs over that master, and case (c)
# kills xcom's own ssh client on home instead of a master, then checks that
# the agent and its mount are gone from the worker.
# Needs an ssh agent that logs in to the worker (from mac-laptop: ssh -A workstation-b),
# and the worker's key pinned in xcom's known_hosts (xcom doctor says how).
# Builds tests/fixtures/slow with every rustc placed on the worker, and while
# one is in flight breaks the worker one of three ways:
#   (a) kill -9 the agent's process group on the worker     -> agent_exit
#   (b) kill -STOP the agent, so its heartbeats stop          -> heartbeat_timeout
#   (c) kill -9 the ssh master on home                        -> ssh_dead
#   (d) kill -9 the agent in a proc-macro's link step, its .so fresh at
#       home (tests/fixtures/ws; a `clang` first on PATH holds 4 s after
#       it links a .so)
#   (e) kill -9 the agent in the bin `app`'s link step, the bin placed on the
#       worker (the same workspace and `clang`, which also holds 4 s after it
#       links app); the log line names app's rustc running on the worker.
#       Rule 5 v2 only: rule 5 v1 never places a bin (crate_type_bin), so
#       case e cannot occur there. Kept as the record of what was run.
# Each case must exit 0, log rerun:true with its reason, show each crate's
# early warning once (output dedupe), and pass bench/identity.py against two
# plain controls: no file outside the plain build's set, every file the
# same in the strongest form the controls agree on.
# Cases (d) and (e) must also show entries removed before the rerun, and (e)
# its bin logged remote with a rerun for agent_exit.
# Controls: case (a) with --fault no-rerun must fail the build; cases (d)
# and (e) with --fault no-cleanup must fail identity (rule 6 is what passes
# them).
# Every build runs cargo at nice 10 inside xcom run; xcom's own services
# stay at nice 0 (rule 5).
# Prints one PASS or FAIL line per check; exits 1 if any check fails.
# Kills only processes this run started: the agent whose session directory
# carries this run's broker pid, and the ssh master in this run's directory.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

usage() { echo "usage: $0 WORKER_IP [a|b|c|d|e]" >&2; exit 2; }
[ $# -ge 1 ] && [ $# -le 2 ] || usage
worker=$1
only=${2:-}
case "$only" in "" | a | b | c | d | e) ;; *) usage ;; esac
wanted() { [ -z "$only" ] || [ "$only" = "$1" ]; }
repo=$(cd "$(dirname "$0")/.." && pwd)
target_triple=x86_64-unknown-linux-musl
home_host=$(hostname)
crates=4
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

identity="$repo/bench/identity.py"

# Manifests of a workspace's target and build dirs, as LABEL.
manifests() { # manifests WS LABEL
    local d
    for d in target build; do
        python3 -I "$identity" manifest "$1/$d" "$work/$2.$d.json" >/dev/null
    done
}

# Two plain cold builds of WS, kept as manifests control1 and control2.
plain_controls() { # plain_controls WS
    local n
    for n in 1 2; do
        rm -rf "$1/target" "$1/build"
        if ! (cd "$1" && nice -n 10 env -u RUSTC_WRAPPER cargo build --release --offline 2>"$work/plain$n.err"); then
            cat "$work/plain$n.err"; report 1 "plain build $n of $1"; exit 1
        fi
        manifests "$1" "control$n.${1##*/}"
    done
}

# WS against its two controls; prints the result line, fails on a difference.
identical() { # identical WS NAME
    local d result code=0
    manifests "$1" "$2"
    for d in target build; do
        result=$(python3 -I "$identity" compare "$work/control1.${1##*/}.$d.json" \
            "$work/control2.${1##*/}.$d.json" "$work/$2.$d.json" 2>"$work/$2.$d.identity") || code=1
        echo "$d: $result"
    done
    return $code
}

# Remote processes that were run again at home for REASON, from a log.
reruns_for() { # reruns_for LOG REASON
    python3 -I - "$1" "$2" <<'PY'
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1])]
print(sum(1 for l in lines if l["rerun"] and l["rerun_reason"] == sys.argv[2]))
PY
}

known_hosts=${XDG_STATE_HOME:-$HOME/.local/state}/xcom/known_hosts
# ssh joins its words for the remote shell, so each is quoted first.
# Over the shared master when there is one: this box holds no key for the worker.
shared_master=${XCOM_SSH_CONTROL_PATH:-}
on_worker() {
    if [ -n "$shared_master" ]; then
        ssh -o BatchMode=yes -o ControlPath="$shared_master" -o ControlMaster=no \
            "$worker" -- "$(printf '%q ' "$@")"
    else
        ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$known_hosts" \
            "$worker" -- "$(printf '%q ' "$@")"
    fi
}
as_agents() { on_worker sudo -n -u agents "$@"; }
loads() { echo "load home $(cut -d' ' -f1 /proc/loadavg), worker $(on_worker cat /proc/loadavg 2>/dev/null | cut -d' ' -f1)"; }

# The agent this run started: its session directory names the broker's pid.
agent_of() { # agent_of BROKER_PID
    as_agents pgrep -u agents -f "sessions/$1-[0-9]+/view .*--home-hostname $home_host" | head -1
}

# Waits until the agent has a process that has run for 2 s; prints its pid.
agent_in_flight() { # agent_in_flight BROKER_PID
    local bpid=$1 agent= _
    for _ in $(seq 600); do
        kill -0 "$bpid" 2>/dev/null || return 1
        [ -n "$agent" ] || agent=$(agent_of "$bpid")
        if [ -n "$agent" ] && [ -n "$(as_agents pgrep -P "$agent")" ]; then
            sleep 2
            echo "$agent"
            return 0
        fi
        sleep 0.2
    done
    return 1
}

# The ssh master this run's broker opened, from its control socket.
master_of() { # master_of BROKER_PID
    local ctl
    ctl=$(ls -d "${TMPDIR:-/tmp}"/xcom-run-"$1"-*/"$worker".ctl 2>/dev/null | head -1)
    [ -n "$ctl" ] || return 1
    ssh -S "$ctl" -O check "$worker" 2>&1 | sed -n 's/.*pid=\([0-9]*\).*/\1/p'
}

fault_agent_exit() { # the agent's process group, as the worker user
    local pgid
    pgid=$(as_agents ps -o pgid= -p "$2" | tr -d ' ')
    as_agents kill -KILL -- "-$pgid"
}
fault_heartbeat_timeout() { as_agents kill -STOP "$2"; }
fault_ssh_dead() {
    if [ -n "$shared_master" ]; then
        fault_ssh_client "$1" "$2"
    else # the master on home
        local master
        master=$(master_of "$1") && [ -n "$master" ] && kill -KILL "$master"
    fi
}

# Over a shared master the loss is xcom's own ssh client, the one that
# carries the agent's stream: a child of this run's broker.
fault_ssh_client() { # fault_ssh_client BROKER_PID AGENT_PID
    local client t0 mounted
    fence_ok=0
    client=$(pgrep -P "$1" -f "ControlPath=$shared_master .*sessions/$1-[0-9]+/view" | head -1)
    [ -n "$client" ] || return 1
    # The proof means nothing unless the mount was there to lose.
    mounted=$(on_worker grep -c "sessions/$1-" /proc/mounts 2>/dev/null)
    [ "${mounted:-0}" -gt 0 ] || { echo "== no mount of session $1 on $worker before the kill"; return 1; }
    echo "== before the kill: agent $2 alive, $mounted mount line(s) of session $1 on $worker"
    t0=$(date +%s.%N)
    kill -KILL "$client" || return 1
    await_fenced "$1" "$2" "$t0"
}

# After the client dies the worker must lose the agent and its mount while
# the build still runs (the reruns at home take longer than this wait).
await_fenced() { # await_fenced BROKER_PID AGENT_PID T0
    local _ mounts
    for _ in $(seq 100); do
        mounts=$(on_worker grep -c "sessions/$1-" /proc/mounts 2>/dev/null)
        if [ -z "$(as_agents ps -o pid= -p "$2")" ] && [ "${mounts:-1}" = 0 ]; then
            fence_ok=1
            fence_secs=$(awk -v a="$3" -v b="$(date +%s.%N)" 'BEGIN{printf "%.1f", b-a}')
            echo "== fenced: agent $2 and its mount gone from $worker $fence_secs s after the ssh client was killed"
            return 0
        fi
        sleep 0.2
    done
    echo "== NOT fenced: agent $2 or its mount still on $worker 20 s after the ssh client was killed"
}

# Kills what is left of this run's agent: a stopped one after case (b).
clean_worker() { # clean_worker BROKER_PID
    local agent
    agent=$(agent_of "$1")
    [ -z "$agent" ] || as_agents kill -KILL "$agent" 2>/dev/null
}

# run_case NAME REASON [XCOM_RUN_OPTION...]: build with the fault for
# REASON fired while a process is in flight. Sets case_code and case_log.
run_case() {
    local name=$1 reason=$2 bpid agent
    shift 2
    rm -rf "$ws/target" "$ws/build"
    case_log="$work/$name.jsonl"
    (cd "$ws" && exec "$xcom" run --workers "$worker" --place remote --log "$case_log" "$@" -- \
        nice -n 10 cargo build --release --offline >"$work/$name.out" 2>"$work/$name.err") &
    bpid=$!
    if agent=$(agent_in_flight "$bpid"); then
        echo "== ($name) $reason: fault fired at agent $agent, $(loads)"
        "fault_$reason" "$bpid" "$agent"
    else
        echo "== ($name) no process was in flight on the worker"
    fi
    wait "$bpid"
    case_code=$?
    clean_worker "$bpid"
    [ "$case_code" -ne 0 ] && tail -20 "$work/$name.err" >&2
    return 0
}

check_case() { # check_case NAME REASON
    local name=$1 reason=$2 reruns warnings same
    reruns=$(reruns_for "$case_log" "$reason")
    warnings=$(grep -c 'unnecessary parentheses around block return value' "$work/$name.err")
    same=$(identical "$ws" "$name")
    local identical_code=$?
    # Through a shared master, the ssh_dead case must also have fenced the worker.
    local fenced=0 note=
    if [ -n "$shared_master" ] && [ "$reason" = ssh_dead ]; then
        [ "${fence_ok:-0}" = 1 ] || fenced=1
        note="agent and mount gone ${fence_secs:-never} s after the client kill; "
    fi
    [ "$identical_code" -eq 0 ] && [ "$case_code" -eq 0 ] && [ "$reruns" -ge 1 ] && [ "$warnings" -eq "$crates" ] && [ "$fenced" -eq 0 ]
    report $? "($name) $reason: rerun at home, identical" \
        "exit $case_code, $reruns rerun(s) for $reason, early warning shown $warnings times for $crates crates; $note$(echo $same)"
}

# ---------- (d) and (e): a kill during a placed link ----------
# `clang` for this workspace: the real one, then for a .so or the bin `app` a
# marker next to it and a 4 s hold, so the kill lands inside rustc's link
# step with the output fresh at home. A bin's output has no extension, so
# app-HASH.d and the like pass straight through. rustc still names `clang` as its linker, so the
# fingerprint matches and the proc-macro is placed; `clang --version` passes
# straight through. The worker sees this file in the read-only project.
SLOWLINK='#!/bin/sh
out=; prev=
for a in "$@"; do [ "$prev" = -o ] && out=$a; prev=$a; done
REAL_CLANG "$@" || exit $?
hold() { : >"$out.linked"; sleep 4; rm -f "$out.linked"; }
case "$out" in
*.so) hold ;;
*/deps/app-*.*) ;;
*/deps/app-*) hold ;;
esac
exit 0'

link_workspace() {
    pm="$work/pm"
    cp -R "$repo/tests/fixtures/ws" "$pm"
    mkdir -p "$pm/bin"
    printf '%s\n' "${SLOWLINK/REAL_CLANG/$(command -v clang)}" >"$pm/bin/clang"
    chmod 755 "$pm/bin/clang"
}

# The pids of rustc for crate CRATE under this run's agent on the worker.
rustc_on_worker() { # rustc_on_worker AGENT_PID CRATE
    as_agents pgrep -u agents -P "$1" -f -- "rustc .*--crate-name $2 " | paste -sd' '
}

# run_link_case NAME MARKER_GLOB WHAT [XCOM_RUN_OPTION...]: kill the agent
# once the marker of a placed WHAT link (MARKER_GLOB in deps) reaches home.
# For a bin, the log line also names app's rustc under the agent on the
# worker at that moment. Sets case_code and case_log.
run_link_case() {
    local name=$1 glob=$2 what=$3 bpid agent= marker= remote_rustc= _
    shift 3
    rm -rf "$pm/target" "$pm/build"
    case_log="$work/$name.jsonl"
    (cd "$pm" && exec "$xcom" run --workers "$worker" --place remote --log "$case_log" "$@" -- \
        nice -n 10 cargo build --release --offline >"$work/$name.out" 2>"$work/$name.err") &
    bpid=$!
    for _ in $(seq 1200); do
        marker=$(ls "$pm"/build/release/deps/$glob "$pm"/target/release/deps/$glob 2>/dev/null | head -1)
        [ -n "$marker" ] && break
        kill -0 "$bpid" 2>/dev/null || break
        sleep 0.05
    done
    agent=$(agent_of "$bpid")
    if [ -n "$marker" ] && [ -n "$agent" ]; then
        [ "$what" = bin ] && remote_rustc=$(rustc_on_worker "$agent" app)
        echo "== ($name) $what link in flight ($(basename "$marker" .linked) at home $(stat -c %s "${marker%.linked}" 2>/dev/null || echo missing) bytes${remote_rustc:+; rustc for app on $worker under agent $agent: pid $remote_rustc}): kill -9 agent $agent, $(loads)"
        fault_agent_exit "$bpid" "$agent"
    else
        echo "== ($name) no placed $what link was seen in flight"
    fi
    wait "$bpid"
    case_code=$?
    clean_worker "$bpid"
    [ "$case_code" -ne 0 ] && tail -20 "$work/$name.err" >&2
    return 0
}

removed_before_rerun() { # removed_before_rerun LOG
    python3 -I -c 'import json,sys; print(sum(json.loads(l)["removed_before_rerun"] for l in open(sys.argv[1])))' "$1"
}

# Bins logged as placed on the worker and rerun at home for agent_exit: the
# bin was remote when the agent died.
bins_lost_remote() { # bins_lost_remote LOG
    python3 -I - "$1" <<'PY'
import json, sys
lines = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
print(sum(1 for l in lines if l["placement"] == "remote" and ";bin;" in (l.get("unit") or "")
          and l["rerun"] and l["rerun_reason"] == "agent_exit"))
PY
}

echo "== building xcom ($target_triple)"
rustup target add "$target_triple" >/dev/null 2>&1 || true
if ! (cd "$repo" && nice -n 10 cargo build --release --target "$target_triple"); then
    echo "FAIL build xcom"
    exit 1
fi
xcom="${CARGO_TARGET_DIR:-$repo/target}/$target_triple/release/xcom"

mkdir -p "$HOME/xcom-bench/m6"
work=$(mktemp -d "$HOME/xcom-bench/m6/run-XXXXXX")
echo "== work directory $work, $(loads)"
export CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=build
unset CARGO_INCREMENTAL

cp -R "$repo/tests/fixtures/slow" "$work/ws"
ws="$work/ws"
if wanted a || wanted b || wanted c; then
    plain_controls "$ws"
fi

wanted a && { run_case a agent_exit; check_case a agent_exit; }
wanted b && { run_case b heartbeat_timeout; check_case b heartbeat_timeout; }
wanted c && { run_case c ssh_dead; check_case c ssh_dead; }

if wanted a; then
    run_case control agent_exit --fault no-rerun
    [ "$case_code" -ne 0 ]
    report $? "(control) without rerun, a killed agent fails the build" "exit $case_code"
fi

# The link workspace and its plain controls, made once for (d) and (e).
link_setup() {
    [ -z "${pm:-}" ] || return 0
    link_workspace
    # From here on every build finds the holding clang first.
    export PATH="$pm/bin:$PATH"
    plain_controls "$pm"
}

run_case_d() {
    link_setup
    run_link_case d '*.so.linked' proc-macro
    same=$(identical "$pm" d)
    same_code=$?
    reruns=$(reruns_for "$case_log" agent_exit)
    removed=$(removed_before_rerun "$case_log")
    [ "$same_code" -eq 0 ] && [ "$case_code" -eq 0 ] && [ "$reruns" -ge 1 ] && [ "$removed" -ge 1 ]
    report $? "(d) agent_exit during a proc-macro link: rerun at home, identical" \
        "exit $case_code, $reruns rerun(s), $removed entries removed before rerun; $(echo $same)"

    run_link_case d-control '*.so.linked' proc-macro --fault no-cleanup
    same=$(identical "$pm" d-control)
    same_code=$?
    [ "$same_code" -ne 0 ]
    report $? "(d-control) without cleanup, the same kill leaves the tree not identical" \
        "exit $case_code; $(echo $same); $(head -3 "$work/d-control.target.identity" "$work/d-control.build.identity" 2>/dev/null | grep -v '^==' | tr '\n' ' ')"
}
wanted d && run_case_d

run_case_e() {
    link_setup
    run_link_case e 'app-*.linked' bin
    same=$(identical "$pm" e)
    same_code=$?
    reruns=$(reruns_for "$case_log" agent_exit)
    removed=$(removed_before_rerun "$case_log")
    bins=$(bins_lost_remote "$case_log")
    [ "$same_code" -eq 0 ] && [ "$case_code" -eq 0 ] && [ "$reruns" -ge 1 ] && [ "$removed" -ge 1 ] && [ "$bins" -ge 1 ]
    report $? "(e) agent_exit during a bin link: bin placed remote, rerun at home, identical" \
        "exit $case_code, $reruns rerun(s), $bins bin(s) remote and rerun for agent_exit, $removed entries removed before rerun; $(echo $same)"

    run_link_case e-control 'app-*.linked' bin --fault no-cleanup
    same=$(identical "$pm" e-control)
    same_code=$?
    [ "$same_code" -ne 0 ]
    report $? "(e-control) without cleanup, the same kill leaves the tree not identical" \
        "exit $case_code; $(echo $same); $(cat "$work/e-control.target.identity" "$work/e-control.build.identity" 2>/dev/null | tr '\n' ' ')"
}
wanted e && run_case_e

exit $failed
