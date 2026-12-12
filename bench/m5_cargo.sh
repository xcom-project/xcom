#!/usr/bin/env bash
# M5 done-check, on the home box from the repository root, with a forwarded
# ssh agent (from mac-laptop: ssh -A workstation-a) and the worker's key pinned in
# xcom's known_hosts (xcom doctor says how):
#   bench/m5_cargo.sh WORKER_IP [PART...]
# PART is any of regress identity lazy tax nice; the default runs the first
# four. `nice` is the rule 5 A/B, opt-in:
#   regress   bench/m1_loopback.sh, bench/m3_session.sh and bench/m6_kill.sh pass
#   identity  Workspace X cold `cargo build --release` through `xcom run --workers
#             WORKER_IP` against two plain cold builds at the same paths, by
#             bench/identity.py over the whole target dir: the file sets
#             match both ways, and each file matches in the strongest form
#             the two controls agree on. One planted byte fails it
#   lazy      rule 1, lazy put: a sibling spawn reads a pending file and home
#             has it; a silent writer's file is home within 2.5 s of its
#             create; a memchr compile sends at most 1.6 MB home; a worker
#             killed with puts pending gives a byte-identical rerun
#   tax       30 recorded Workspace X lib and proc-macro compiles (evenly spaced in
#             record order), placed and worker-local, interleaved:
#             the tax table by class, the fit (c, slope), the work-weighted
#             tax with the short-process rule on, the phase split, home
#             service time, cold-miss share and the design triggers.
#             Reported, not gated
#   nice      the tax replay in two arms, alternated over two rounds: `workstation-b`
#             (xcom's services at nice 0, the processes at 10, rule 5) and
#             `ten` (M5's setup: `nice -n 10 xcom run --fault
#             niced-services`, everything at 10). The tax report per run,
#             then the arms side by side
# Every cargo and placed process runs at nice 10 inside `xcom run`; xcom's
# broker, agent and file daemon stay at nice 0 (design rule 5).
# Prints one PASS or FAIL line per check, then the tax report. Exits 0 when
# every regress, identity and lazy check passes. Each run's files go to a new
# directory under ~/xcom-bench/m5; the Workspace X builds use
# ~/xcom-bench/target-m5-HOST, cleaned with `cargo clean` before each build.
# Kills only processes this run started.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

[ $# -ge 1 ] || { echo "usage: $0 WORKER_IP [regress|identity|lazy|tax]..." >&2; exit 2; }
worker=$1
shift
parts=("$@")
[ ${#parts[@]} -gt 0 ] || parts=(regress identity lazy tax)
repo=$(cd "$(dirname "$0")/.." && pwd)
tools="$repo/bench/m5_tools.py"
identity_tool="$repo/bench/identity.py"
target_triple=x86_64-unknown-linux-musl
# XCOM_BENCH_WORKSPACEX names another checkout of Workspace X, such as one that is in git.
workspacex=${XCOM_BENCH_WORKSPACEX:-$HOME/xcom-bench/workspacex}
home_host=$(hostname)
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

known_hosts=${XDG_STATE_HOME:-$HOME/.local/state}/xcom/known_hosts
on_worker() {
    ssh -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$known_hosts" \
        "$worker" -- "$(printf '%q ' "$@")"
}
as_agents() { on_worker sudo -n -u agents "$@"; }
loads() { echo "load home $(cut -d' ' -f1 /proc/loadavg), worker $(on_worker cat /proc/loadavg 2>/dev/null | cut -d' ' -f1)"; }
# Busy CPU seconds of the worker so far, every user's.
worker_busy() { on_worker sh -c 'head -1 /proc/stat' | awk '{print ($2+$3+$4+$7+$8+$9) / 100}'; }

# The agent this run's broker started: its session directory names the broker's pid.
agent_of() { # agent_of BROKER_PID
    as_agents pgrep -u agents -f "sessions/$1-[0-9]+/view .*--home-hostname $home_host" | head -1
}

# measured LABEL CMD...: runs CMD, records wall, own and foreign CPU at
# home and the worker's busy CPU over the run in $work/runs.tsv. CMD nices
# its own work; xcom's services must not be niced (rule 5).
measured() {
    local label=$1 w0 w1 code
    shift
    w0=$(worker_busy)
    python3 -I "$tools" measure "$label" "$work/runs.tsv" -- "$@"
    code=$?
    w1=$(worker_busy)
    echo "$label: worker busy CPU $(awk -v a="$w0" -v b="$w1" 'BEGIN{printf "%.0f", b-a}') s (all users), $(loads)"
    return $code
}

# Removes a target dir this script made, the way cargo does.
clean_target() { # clean_target DIR
    [ -e "$1" ] || return 0
    (cd "$workspacex" && CARGO_TARGET_DIR=$1 CARGO_BUILD_BUILD_DIR=$1 cargo clean -q)
}

build_xcom() {
    echo "== building xcom ($target_triple)"
    rustup target add "$target_triple" >/dev/null 2>&1 || true
    (cd "$repo" && nice -n 10 cargo build -q --release --target "$target_triple") || { echo "FAIL build xcom"; exit 1; }
    xcom="$repo/target/$target_triple/release/xcom"
}

# ---------- regress ----------
regress() {
    local bench out
    for bench in m1_loopback m3_session m6_kill; do
        out="$work/$bench.log"
        echo "== regress: bench/$bench.sh (log $out)"
        if [ "$bench" = m1_loopback ]; then "$repo/bench/$bench.sh" >"$out" 2>&1; else "$repo/bench/$bench.sh" "$worker" >"$out" 2>&1; fi
        report $? "(1) bench/$bench.sh" "$(grep -c '^PASS' "$out") PASS, $(grep -c '^FAIL' "$out") FAIL"
    done
}

# ---------- identity ----------
identity() {
    local target=$HOME/xcom-bench/target-m5-$home_host plain_code=0 xcom_code placed total planted n
    echo "== (2) identity: Workspace X cold, two plain controls then xcom run --workers $worker, CARGO_TARGET_DIR=$target"
    for n in 1 2; do
        clean_target "$target"
        (cd "$workspacex" && CARGO_TARGET_DIR=$target CARGO_BUILD_BUILD_DIR=$target \
            measured "plain$n" nice -n 10 env -u RUSTC_WRAPPER cargo build --release -q 2>"$work/plain$n.err") \
            || plain_code=1
        python3 -I "$identity_tool" manifest "$target" "$work/control$n.json" >/dev/null
    done
    clean_target "$target"
    (cd "$workspacex" && CARGO_TARGET_DIR=$target CARGO_BUILD_BUILD_DIR=$target \
        measured xcom "$xcom" run --workers "$worker" --log "$work/identity.jsonl" -- \
        nice -n 10 cargo build --release -q 2>"$work/xcom.err")
    xcom_code=$?
    [ "$xcom_code" -ne 0 ] && tail -20 "$work/xcom.err"
    placed=$(grep -c '"placement":"remote"' "$work/identity.jsonl")
    total=$(wc -l <"$work/identity.jsonl" | tr -d ' ')
    python3 -I "$identity_tool" manifest "$target" "$work/xcom.json" >/dev/null
    local result
    result=$(python3 -I "$identity_tool" compare "$work/control1.json" "$work/control2.json" "$work/xcom.json" 2>"$work/identity.diff")
    local same=$?
    [ "$same" -ne 0 ] && head -20 "$work/identity.diff"
    [ "$plain_code" -eq 0 ] && [ "$xcom_code" -eq 0 ] && [ "$same" -eq 0 ] && [ "$placed" -ge 1 ]
    report $? "(2) Workspace X placed build identical" "exit $xcom_code, $placed of $total processes placed, $result"
    planted=$(python3 -I "$identity_tool" plant "$work/xcom.json" "$target" "$work/planted.json")
    ! python3 -I "$identity_tool" compare "$work/control1.json" "$work/control2.json" "$work/planted.json" >/dev/null 2>&1
    report $? "(2) planted byte is caught" "$planted"
}

# ---------- lazy ----------
# A fake rustc whose behaviour FAKE picks; it runs on the worker when placed.
FAKE_RUSTC='#!/bin/sh
out=; while [ $# -gt 0 ]; do [ "$1" = --out-dir ] && out=$2; shift; done
mkdir -p "$out"
case "$FAKE" in
  sibling-writer) printf sibling-A >"$out/s"; sleep 4 ;;
  sibling-reader) i=0; while [ ! -s "$out/s" ] && [ $i -lt 60 ]; do sleep 0.05; i=$((i+1)); done; cat "$out/s" ;;
  silent) printf silent-B >"$out/f"; sleep 6 ;;
  killme) seq 1 400000 >"$out/k"; mkdir -p "$out/ready"; sleep 3; echo done ;;
esac'

# placed_fake FAKE OUT_SUBDIR LOG: one fake rustc through xcom run --place remote.
placed_fake() {
    (cd "$proj" && FAKE=$1 CARGO_TARGET_DIR=$lt "$xcom" run --workers "$worker" --place remote \
        --log "$3" -- nice -n 10 "$xcom" exec "$proj/rustc" --crate-name "${1//-/_}" --crate-type lib --out-dir "$lt/$2")
}

lazy() {
    local lw=$work/lazy
    proj=$lw/proj
    lt=$lw/target
    mkdir -p "$proj" "$lt"
    printf '%s\n' "$FAKE_RUSTC" >"$proj/rustc"
    chmod 755 "$proj/rustc"
    lazy_sibling
    lazy_silent
    lazy_memchr
    lazy_kill
}

lazy_sibling() {
    echo "== (3a) a sibling spawn reads a pending file; home finds it, $(loads)"
    local driver="$proj/sibling.sh" t0 t1 seen home_has
    cat >"$driver" <<EOF
FAKE=sibling-writer "\$RUSTC_WRAPPER" "$proj/rustc" --crate-name w --crate-type lib --out-dir "$lt/sib" &
FAKE=sibling-reader "\$RUSTC_WRAPPER" "$proj/rustc" --crate-name r --crate-type lib --out-dir "$lt/sib" >"$lw/sib.out"
cat "$lt/sib/s" >"$lw/sib.home" 2>/dev/null
wait
EOF
    t0=$(date +%s.%N)
    (cd "$proj" && CARGO_TARGET_DIR=$lt "$xcom" run --workers "$worker" --place remote \
        --log "$lw/sib.jsonl" -- nice -n 10 sh "$driver")
    t1=$(date +%s.%N)
    seen=$(cat "$lw/sib.out" 2>/dev/null)
    home_has=$(cat "$lw/sib.home" 2>/dev/null)
    [ "$seen" = sibling-A ] && [ "$home_has" = sibling-A ]
    report $? "(3a) sibling read of a pending file, then home has it" \
        "reader printed '$seen', home had '$home_has' when the reader ended; run $(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.1f", b-a}') s"
}

lazy_silent() {
    echo "== (3b) a silent writer's file reaches home within 2.5 s, $(loads)"
    local f="$lt/silent/f" pid created= arrived= _
    placed_fake silent silent "$lw/silent.jsonl" &
    pid=$!
    for _ in $(seq 400); do
        [ -z "$created" ] && [ -e "$f" ] && created=$(date +%s.%N)
        if [ "$(cat "$f" 2>/dev/null)" = silent-B ]; then arrived=$(date +%s.%N); break; fi
        sleep 0.02
    done
    wait "$pid"
    local took
    took=$(awk -v a="${created:-0}" -v b="${arrived:-99999}" 'BEGIN{printf "%.2f", b-a}')
    [ -n "$created" ] && [ -n "$arrived" ] && awk -v t="$took" 'BEGIN{exit !(t <= 2.5)}'
    report $? "(3b) silent writer's file at home within 2.5 s" "content arrived $took s after the create reached home"
}

lazy_memchr() {
    echo "== (3c) memchr compile sends at most 1.6 MB home, $(loads)"
    local src rustc_path out=$lt/memchr put
    src=$(ls -d "$HOME"/.cargo/registry/src/*/memchr-2.8.3 | head -1)
    mkdir -p "$proj/memchr" "$out"
    cp -R "$src/src" "$proj/memchr/"
    rustc_path=$(rustup which rustc)
    local cmd=("$rustc_path" --crate-name memchr --crate-type lib --edition 2021 --cap-lints allow
        -C opt-level=3 "$proj/memchr/src/lib.rs" --out-dir "$out")
    (cd "$proj" && nice -n 10 "${cmd[@]}") && mv "$out/libmemchr.rlib" "$lw/memchr.home.rlib"
    (cd "$proj" && CARGO_TARGET_DIR=$lt "$xcom" run --workers "$worker" --place remote \
        --log "$lw/memchr.jsonl" -- nice -n 10 "$xcom" exec "${cmd[@]}")
    put=$(python3 -I -c 'import json,sys; print(sum(json.loads(l).get("put_bytes", 0) for l in open(sys.argv[1]) if json.loads(l)["placement"] == "remote"))' "$lw/memchr.jsonl")
    cmp -s "$lw/memchr.home.rlib" "$out/libmemchr.rlib" && [ "$put" -gt 0 ] && [ "$put" -le 1600000 ] \
        && [ "$(ls -A "$out")" = libmemchr.rlib ]
    report $? "(3c) memchr crosses <= 1.6 MB worker to home" \
        "$put bytes put, rlib $(stat -c %s "$out/libmemchr.rlib" 2>/dev/null) bytes identical to home's, out dir holds $(ls -A "$out" | tr '\n' ' ')"
}

lazy_kill() {
    echo "== (3d) a worker killed with puts pending: the rerun is byte-identical, $(loads)"
    local k=$lt/kill bpid agent= at_kill=missing pgid code reruns _
    seq 1 400000 >"$lw/k.expected"
    placed_fake killme kill "$lw/kill.jsonl" >"$lw/kill.out" 2>"$lw/kill.err" &
    bpid=$!
    for _ in $(seq 600); do
        [ -d "$k/ready" ] && break
        sleep 0.05
    done
    at_kill=$(stat -c %s "$k/k" 2>/dev/null || echo missing)
    # This run's broker, by its log path; its pid names the worker session.
    local broker
    broker=$(pgrep -f -- "--place remote --log $lw/kill.jsonl" | head -1)
    agent=$(agent_of "${broker:-0}")
    if [ -n "$agent" ]; then
        pgid=$(as_agents ps -o pgid= -p "$agent" | tr -d ' ')
        as_agents kill -KILL -- "-$pgid"
    fi
    wait "$bpid"
    code=$?
    reruns=$(grep -c '"rerun":true' "$lw/kill.jsonl")
    cmp -s "$lw/k.expected" "$k/k" && [ "$code" -eq 0 ] && [ "$reruns" -ge 1 ] && [ -n "$agent" ] \
        && [ "$at_kill" != "$(stat -c %s "$lw/k.expected")" ] && grep -qx done "$lw/kill.out"
    report $? "(3d) kill with pending puts: rerun byte-identical" \
        "home held $at_kill of $(stat -c %s "$lw/k.expected") bytes at the kill, exit $code, $reruns rerun(s), agent ${agent:-not found}"
}

# ---------- tax ----------
tax() {
    local t0=$HOME/xcom-bench/target-m0 rows=$work/tax.jsonl
    echo "== (4) tax: 30 recorded compiles placed and local on $worker, interleaved, $(loads)"
    [ -d "$t0/release/deps" ] || { echo "SKIP tax: $t0 has no deps (needs the M0 build on both boxes)"; return; }
    (cd "$workspacex" && CARGO_TARGET_DIR=$t0 CARGO_BUILD_BUILD_DIR=$t0 measured tax "$xcom" run --workers "$worker" --place remote \
        --log "$work/tax-process.jsonl" --file-log "$work/tax-files.tsv" -- \
        nice -n 10 python3 -I "$tools" replay "$repo/bench/data/workspacex-rustc-invocations.jsonl" "$t0" 30 "$worker" "$known_hosts" "$rows")
    python3 -I "$tools" tax "$rows" "$work/tax-process.jsonl" "$work/tax-files.tsv.$worker"
}

# ---------- nice (opt-in) ----------
# replay_arm ARM ROUND: one tax replay under arm ARM; rows in $work/nice-ARM-ROUND.jsonl.
replay_arm() {
    local arm=$1 round=$2 t0=$HOME/xcom-bench/target-m0 run=("$xcom" run) inner=(nice -n 10)
    local label=nice-$arm-$round
    if [ "$arm" = ten ]; then
        run=(nice -n 10 "$xcom" run --fault niced-services)
        inner=()
    fi
    echo "== (5) nice A/B, round $round, arm $arm, $(loads)"
    (cd "$workspacex" && CARGO_TARGET_DIR=$t0 CARGO_BUILD_BUILD_DIR=$t0 measured "$label" "${run[@]}" --workers "$worker" \
        --place remote --log "$work/$label-process.jsonl" --file-log "$work/$label-files.tsv" -- \
        "${inner[@]}" python3 -I "$tools" replay "$repo/bench/data/workspacex-rustc-invocations.jsonl" "$t0" 30 \
        "$worker" "$known_hosts" "$work/$label.jsonl" >/dev/null)
    python3 -I "$tools" tax "$work/$label.jsonl" "$work/$label-process.jsonl" "$work/$label-files.tsv.$worker"
}

nice_ab() {
    [ -d "$HOME/xcom-bench/target-m0/release/deps" ] || { echo "SKIP nice: no M0 target"; return; }
    replay_arm workstation-b 1
    replay_arm ten 1
    replay_arm ten 2
    replay_arm workstation-b 2
    python3 -I "$tools" arms "workstation-b=$work/nice-workstation-b-1.jsonl,$work/nice-workstation-b-2.jsonl" \
        "ten=$work/nice-ten-1.jsonl,$work/nice-ten-2.jsonl"
}

mkdir -p "$HOME/xcom-bench/m5"
work=$(mktemp -d "$HOME/xcom-bench/m5/run-XXXXXX")
echo "== work directory $work, $(loads)"
build_xcom
for part in "${parts[@]}"; do
    case "$part" in
        regress|identity|lazy|tax) "$part" ;;
        nice) nice_ab ;;
        *) echo "unknown part '$part'" >&2; exit 2 ;;
    esac
done
exit $failed
