#!/usr/bin/env bash
# M7a done-check, on the home box (workstation-a) from the repository root:
#   bench/m7a_prep.sh WORKER_IP
# The worker is reached over the ssh master at $XCOM_SSH_CONTROL_PATH (default
# ~/.xcom-ssh/workstation-b), as bench/m7_decide.sh does. M7_TOOLCHAIN (default stable)
# names the toolchain every check uses, on both boxes and for the worker's agents.
# Needs an ssh agent that logs in to the worker (ssh -A from the Mac) and the
# worker's host key pinned in xcom's known_hosts. Checks, one PASS or FAIL
# line each:
#   (1) the three source trees on both boxes at the pinned commits, clean
#   (2) cargo fetch --locked --offline succeeds for each on both boxes
#   (3) stable rustc has one commit at home, on the worker, and for the
#       worker's agents user, which runs placed processes
#   (4) the simulator's self-test
#   (5) retired: the wall-time calibration went with the old simulator; its gate is
#       bench/m7_sim.py --gate on round 1
#   (6) the equivalence sets bench/data/m7/PROJECT-exempt.txt exist
#   (7) bench/m3_session.sh WORKER_IP, home workstation-a and worker workstation-b;
#       bench/m7_agent_cpu.py records the agents' CPU and placed processes' nice
#   (8) token control: one plain cargo build at -j HOME_THREADS never runs
#       more rustc processes than that, so the watcher does not overcount
#   (9) token check: two cargo builds under one `xcom run` never hold more
#       jobserver tokens at home than home has threads
# Exits 0 only if every check passes. Files go to a new ~/xcom-bench/m7/prep-*.
set -uo pipefail

[ $# -eq 1 ] || { echo "usage: $0 WORKER_IP" >&2; exit 2; }
worker=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
projects=(nushell rust-analyzer tracker)
# The workload trees, at the same path on both boxes (see bench/m7_together.sh).
src=$HOME/xcom-bench/m7/src
declare -A pinned=(
    [nushell]=a4819256a2d875ca42c8600242388da291f3beaa
    [rust-analyzer]=e5e7830640558e323e89c831488a3172b58dc66d
    [tracker]=3ea4fd387ca81e09858e3af3543e1ae660577bfd
)
home_threads=$(nproc)
triple=x86_64-unknown-linux-musl
failed=0

# Every build here has its target dir under ~/xcom-bench, and every rustc
# is stable: nushell pins 1.97.1, which the worker does not have.
export CARGO_TARGET_DIR=$HOME/xcom-bench/m7/xcom-target CARGO_BUILD_BUILD_DIR=$HOME/xcom-bench/m7/xcom-target
export RUSTUP_TOOLCHAIN=${M7_TOOLCHAIN:-stable} RUSTUP_AUTO_INSTALL=0
ctl=${XCOM_SSH_CONTROL_PATH:-$HOME/.xcom-ssh/workstation-b}
xcom=$CARGO_TARGET_DIR/$triple/release/xcom

mkdir -p "$HOME/xcom-bench/m7"
work=$(mktemp -d "$HOME/xcom-bench/m7/prep-XXXXXX")
echo "== work directory $work"

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}
on_worker() { ssh -o BatchMode=yes -o ControlPath="$ctl" "$worker" "$@"; }

tree_state() { # tree_state PROJECT: "COMMIT CHANGED_FILES" of the source tree on this box
    echo "$(git -C "$src/$1" rev-parse HEAD 2>/dev/null) $(git -C "$src/$1" status --porcelain 2>/dev/null | wc -l)"
}

check_clones() {
    local p bad=()
    for p in "${projects[@]}"; do
        [ "$(tree_state "$p")" = "${pinned[$p]} 0" ] || bad+=("home:$p")
        [ "$(on_worker "git -C $src/$p rev-parse HEAD; git -C $src/$p status --porcelain | wc -l" 2>/dev/null | tr '\n' ' ')" = "${pinned[$p]} 0 " ] || bad+=("worker:$p")
    done
    [ ${#bad[@]} -eq 0 ]
    report $? "(1) clones at pinned commits, clean" "${bad[*]:-${#projects[@]} projects on both boxes}"
}

check_fetches() {
    local p bad=()
    for p in "${projects[@]}"; do
        (cd "$src/$p" && cargo fetch --locked --offline >/dev/null 2>&1) || bad+=("home:$p")
        on_worker "cd $src/$p && RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN RUSTUP_AUTO_INSTALL=0 cargo fetch --locked --offline >/dev/null 2>&1" || bad+=("worker:$p")
    done
    [ ${#bad[@]} -eq 0 ]
    report $? "(2) cargo fetch --locked --offline" "${bad[*]:-all present}"
}

commit_of() { grep commit-hash | cut -d' ' -f2; }

check_toolchain() {
    local home worker_own worker_agents
    home=$(rustc -vV | commit_of)
    worker_own=$(on_worker "RUSTUP_TOOLCHAIN=$RUSTUP_TOOLCHAIN rustc -vV" | commit_of)
    worker_agents=$(on_worker "sudo -n -u agents bash -lc 'rustup run $RUSTUP_TOOLCHAIN rustc -vV'" 2>/dev/null | commit_of)
    [ -n "$home" ] && [ "$home" = "$worker_own" ] && [ "$home" = "$worker_agents" ]
    report $? "(3) $RUSTUP_TOOLCHAIN rustc matches" "home ${home:0:9}, worker ${worker_own:0:9}, worker agents ${worker_agents:0:9}"
}

check_simulator() {
    python3 -I "$repo/bench/m7_sim.py" --self-test >"$work/sim-self-test.txt"
    report $? "(4) simulator self-test" "$(tail -1 "$work/sim-self-test.txt")"
}

check_exempt_sets() {
    local p missing=()
    for p in "${projects[@]}"; do
        [ -f "$repo/bench/data/m7/$p-exempt.txt" ] || missing+=("$p")
    done
    [ ${#missing[@]} -eq 0 ]
    report $? "(6) equivalence sets exist" "${missing[*]:-$(for p in "${projects[@]}"; do printf '%s %s; ' "$p" "$(wc -l <"$repo/bench/data/m7/$p-exempt.txt")"; done)}"
}

check_session() {
    local stop="$work/agent-stop" code
    on_worker "mkdir -p '$work'"
    on_worker "nice -n 10 python3 -I - '$stop'" <"$repo/bench/m7_agent_cpu.py" >"$work/m3-agents.json" &
    local sampler=$!
    "$repo/bench/m3_session.sh" "$worker" >"$work/m3.txt" 2>&1
    code=$?
    on_worker "touch '$stop'"
    wait "$sampler"
    grep -E '^(PASS|FAIL)' "$work/m3.txt" | sed 's/^/    /'
    report "$code" "(7) bench/m3_session.sh $worker" "exit $code; agents $(cat "$work/m3-agents.json")"
}

spin_crate() { # spin_crate DIR SEED: a lib whose const evaluation takes seconds
    mkdir -p "$1/src"
    printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$(basename "$1")" >"$1/Cargo.toml"
    cat >"$1/src/lib.rs" <<EOF
#![allow(long_running_const_eval)]
pub static SPIN: u64 = {
    let mut i = 0u64;
    let mut acc = $2u64;
    while i < 600_000 {
        acc = acc.rotate_left(5) ^ i.wrapping_mul(0x2545_f491_4f6c_dd1d);
        i += 1;
    }
    acc
};
EOF
}

token_workspace() { # token_workspace DIR: as many independent crates as home has threads, twice
    local n=$((home_threads * 2)) i members=""
    for i in $(seq "$n"); do
        spin_crate "$1/s$i" "$i"
        members+="\"s$i\", "
    done
    printf '[workspace]\nresolver = "2"\nmembers = [%s]\n' "$members" >"$1/Cargo.toml"
}

check_tokens() {
    token_workspace "$work/ws-a"
    token_workspace "$work/ws-b"
    python3 -I "$repo/bench/m7_token_watch.py" "$home_threads" -- \
        sh -c 'cd "$1" && CARGO_TARGET_DIR="$2" CARGO_BUILD_BUILD_DIR="$2" exec nice -n 10 cargo build --release --offline -j "$3"' \
        sh "$work/ws-a" "$work/t-control" "$home_threads" >"$work/tokens-control.json" 2>"$work/tokens-control.err"
    report $? "(8) token control, one plain cargo -j $home_threads" "$(cat "$work/tokens-control.json")"
    if [ ! -x "$xcom" ]; then
        report 1 "(9) token check" "no xcom binary at $xcom; check (7) builds it"
        return
    fi
    cat >"$work/two-builds.sh" <<'EOF'
#!/bin/sh
# two-builds.sh WORK: both token workspaces at once, each with its own target
# dir. cargo runs at nice 10; xcom outside stays at 0 (design rule 5).
(cd "$1/ws-a" && CARGO_TARGET_DIR="$1/t-a" CARGO_BUILD_BUILD_DIR="$1/t-a" nice -n 10 cargo build --release --offline) & a=$!
(cd "$1/ws-b" && CARGO_TARGET_DIR="$1/t-b" CARGO_BUILD_BUILD_DIR="$1/t-b" nice -n 10 cargo build --release --offline) & b=$!
wait $a; ra=$?; wait $b; rb=$?
exit $((ra | rb))
EOF
    # xcom exports the git top level of its working directory, or the
    # directory itself; WORK is not in git, so both workspaces are eligible.
    python3 -I "$repo/bench/m7_token_watch.py" "$home_threads" -- sh -c \
        'cd "$1" && CARGO_TARGET_DIR="$1" CARGO_BUILD_BUILD_DIR="$1" exec "$2" run --workers loopback --log "$1/tokens.jsonl" -- sh "$1/two-builds.sh" "$1"' \
        sh "$work" "$xcom" >"$work/tokens.json" 2>"$work/tokens.err"
    local code=$?
    report "$code" "(9) token check, two cargo builds under one xcom run, limit $home_threads" \
        "$(cat "$work/tokens.json"); placements $(placements "$work/tokens.jsonl")"
}

placements() { # placements LOG: count per placement and reason
    python3 -I -c '
import collections, json, sys
c = collections.Counter((l["placement"], l["reason"]) for l in map(json.loads, open(sys.argv[1])))
print(", ".join(f"{p}/{r} {n}" for (p, r), n in sorted(c.items())))' "$1" 2>/dev/null
}

echo "== load home $(cut -d' ' -f1-3 /proc/loadavg), worker $(on_worker cat /proc/loadavg 2>/dev/null | cut -d' ' -f1-3)"
check_clones
check_fetches
check_toolchain
check_simulator
check_exempt_sets
check_session
check_tokens
exit $failed
