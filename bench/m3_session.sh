#!/usr/bin/env bash
# M3 done-check, on the home box from the repository root:
#   bench/m3_session.sh WORKER_IP
# Needs an ssh agent that logs in to the worker (from another box: ssh -A),
# and the worker's key pinned in xcom's known_hosts (xcom doctor says how).
# Builds xcom, then checks that
#   (1) a placed build of tests/fixtures/ws is byte-identical to a plain
#       build at the same paths, and one planted byte fails the comparison,
#   (2) xcom doctor fails with the pin instruction when known_hosts lacks
#       the key, and passes when it is pinned,
#   (3) the start cost per placed process has a median of 50 ms or less,
#   (4) cargo nextest run is green.
# Prints one PASS or FAIL line per check; exits 1 if any check fails.
# Each run leaves its files in a new directory under ~/xcom-bench/m3.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

[ $# -eq 1 ] || { echo "usage: $0 WORKER_IP" >&2; exit 2; }
worker=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
# xcom itself and its tests build in the caller's CARGO_TARGET_DIR and
# CARGO_BUILD_BUILD_DIR when set; the fixture builds below set their own.
xcom_target=${CARGO_TARGET_DIR:-$repo/target}
xcom_build=${CARGO_BUILD_BUILD_DIR:-$repo/build}
target_triple=x86_64-unknown-linux-musl
start_runs=30
start_limit_ms=50
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

list_files() { (cd "$1" && find . -type f | sort); }

# Cargo keys its rustc query cache by a hash that includes the wrapper path,
# so .rustc_info.json differs under any RUSTC_WRAPPER (seen in M1). It is
# compared by its cached outputs instead.
RUSTC_INFO=./.rustc_info.json

same_tree() { # same_tree A B
    local a=$1 b=$2 diffs=0 f
    if ! diff <(list_files "$a") <(list_files "$b") >&2; then
        echo "file sets differ: $a $b" >&2
        return 1
    fi
    while IFS= read -r f; do
        if [ "$f" = "$RUSTC_INFO" ]; then
            same_rustc_outputs "$a/$f" "$b/$f" || { echo "differs: $f outputs" >&2; diffs=$((diffs + 1)); }
        elif ! cmp -s "$a/$f" "$b/$f"; then
            echo "differs: $f" >&2
            diffs=$((diffs + 1))
        fi
    done < <(list_files "$a")
    [ "$diffs" -eq 0 ]
}

same_rustc_outputs() { # same_rustc_outputs A B
    python3 -I - "$1" "$2" <<'PY'
import json, sys
def outputs(path):
    return sorted(json.dumps(v, sort_keys=True) for v in json.load(open(path))["outputs"].values())
sys.exit(0 if outputs(sys.argv[1]) == outputs(sys.argv[2]) else 1)
PY
}

file_count() { find "$1" -type f | wc -l | tr -d ' '; }

# Median and p90 of start_us over the remote lines of the logs, in ms.
start_stats() { # start_stats LOG...
    python3 -I - "$@" <<'PY'
import json, sys
xs = sorted(json.loads(l)["start_us"] / 1000 for p in sys.argv[1:] for l in open(p)
            if json.loads(l)["placement"] == "remote" and json.loads(l)["start_us"] is not None)
if not xs:
    print("0 nan nan"); sys.exit()
pick = lambda q: xs[min(len(xs) - 1, int(q * len(xs)))]
print(len(xs), "%.1f" % xs[len(xs) // 2], "%.1f" % pick(0.9))
PY
}

known_hosts=${XDG_STATE_HOME:-$HOME/.local/state}/xcom/known_hosts
# A shared ssh master (XCOM_SSH_CONTROL_PATH), as xcom itself uses, carries this probe too.
ctl_opts=(); [ -n "${XCOM_SSH_CONTROL_PATH:-}" ] && ctl_opts=(-o ControlPath="$XCOM_SSH_CONTROL_PATH")
loads() { echo "load home $(cut -d' ' -f1 /proc/loadavg), worker $(ssh "${ctl_opts[@]}" -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile="$known_hosts" "$worker" cat /proc/loadavg 2>/dev/null | cut -d' ' -f1)"; }

echo "== building xcom ($target_triple)"
rustup target add "$target_triple" >/dev/null 2>&1 || true
if ! (cd "$repo" && CARGO_TARGET_DIR=$xcom_target nice -n 10 cargo build --release --target "$target_triple"); then
    echo "FAIL build xcom"
    exit 1
fi
xcom="$xcom_target/$target_triple/release/xcom"
if ldd "$xcom" 2>&1 | grep -qE 'not a dynamic executable|statically linked'; then
    report 0 "static binary" "$xcom"
else
    report 1 "static binary" "$(ldd "$xcom" 2>&1 | head -1)"
fi

mkdir -p "$HOME/xcom-bench/m3"
work=$(mktemp -d "$HOME/xcom-bench/m3/run-XXXXXX")
echo "== work directory $work"
export CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=build
unset CARGO_INCREMENTAL

echo "== (1) identity: fixture workspace, plain then xcom --place remote on $worker"
cp -R "$repo/tests/fixtures/ws" "$work/ws"
ws="$work/ws"
if ! (cd "$ws" && env -u RUSTC_WRAPPER cargo build --release --offline 2>"$work/plain.err"); then
    cat "$work/plain.err"; report 1 "(1) plain build"; exit 1
fi
mv "$ws/target" "$ws/target.plain"
mv "$ws/build" "$ws/build.plain"
(cd "$ws" && "$xcom" run --workers "$worker" --place remote --log "$work/build.jsonl" -- \
    cargo build --release --offline 2>"$work/xcom.err")
xcom_code=$?
[ "$xcom_code" -ne 0 ] && cat "$work/xcom.err"
remote=$(grep -c '"placement":"remote"' "$work/build.jsonl")
same_tree "$ws/target.plain" "$ws/target" && same_tree "$ws/build.plain" "$ws/build" \
    && [ "$xcom_code" -eq 0 ] && [ "$remote" -ge 1 ]
report $? "(1) placed build identical" \
    "exit $xcom_code, $remote processes placed, $(( $(file_count "$ws/target") + $(file_count "$ws/build") )) files compared"

cp -R "$ws/target" "$work/planted"
victim=$(cd "$work/planted" && find . -type f -name '*.rlib' | sort | head -1)
printf '\x5a' | dd of="$work/planted/$victim" bs=1 seek=64 count=1 conv=notrunc 2>/dev/null
if [ -z "$victim" ] || cmp -s "$ws/target/$victim" "$work/planted/$victim"; then
    report 1 "(1) planted byte is caught" "could not plant a byte"
else
    ! same_tree "$ws/target.plain" "$work/planted" 2>/dev/null
    report $? "(1) planted byte is caught" "$victim"
fi

echo "== (2) doctor, without and with the pinned key"
empty_state=$(mktemp -d "$work/state-XXXXXX")
XDG_STATE_HOME=$empty_state "$xcom" doctor "$worker" >"$work/doctor-unpinned.txt"
unpinned=$?
cat "$work/doctor-unpinned.txt"
[ "$unpinned" -ne 0 ] && grep -q "FAIL  host_key_pinned" "$work/doctor-unpinned.txt" \
    && grep -q "echo '$worker ssh-ed25519 " "$work/doctor-unpinned.txt"
report $? "(2) doctor fails with the pin instruction when unpinned" "exit $unpinned"
"$xcom" doctor "$worker" >"$work/doctor-pinned.txt"
pinned=$?
cat "$work/doctor-pinned.txt"
report "$pinned" "(2) doctor passes when pinned" "exit $pinned"

echo "== (3) start cost: $start_runs placed processes in sequence, $(loads)"
probe="$work/probe"
# A placed process cannot create an export root; cargo would make it at home.
mkdir -p "$probe/target"
echo 'pub fn f() -> u32 { 7 }' >"$probe/lib.rs"
rustc_path=$(rustup which rustc)
(cd "$probe" && "$xcom" run --workers "$worker" --place remote --log "$work/start.jsonl" -- \
    sh -c 'for i in $(seq "$1"); do "$RUSTC_WRAPPER" "$2" --crate-name "s$i" --crate-type lib \
        --emit=metadata --out-dir target lib.rs || exit 1; done' sh "$start_runs" "$rustc_path")
probe_code=$?
read -r n median p90 < <(start_stats "$work/start.jsonl")
read -r bn bmedian bp90 < <(start_stats "$work/build.jsonl")
echo "start cost, sequence: n=$n median=${median} ms p90=${p90} ms"
echo "start cost, build:    n=$bn median=${bmedian} ms p90=${bp90} ms"
[ "$probe_code" -eq 0 ] && [ "$n" -ge "$start_runs" ] \
    && python3 -I -c "import sys; sys.exit(0 if float('$median') <= $start_limit_ms else 1)"
report $? "(3) start cost median <= $start_limit_ms ms" "median $median ms, p90 $p90 ms over $n, $(loads)"

echo "== (4) cargo nextest run"
if command -v cargo-nextest >/dev/null; then nextest=(cargo nextest); else nextest=(nix shell nixpkgs#cargo-nextest -c cargo nextest); fi
(cd "$repo" && CARGO_TARGET_DIR=$xcom_target CARGO_BUILD_BUILD_DIR=$xcom_build nice -n 10 "${nextest[@]}" run 2>&1 | tail -3)
report "${PIPESTATUS[0]}" "(4) cargo nextest run"

exit $failed
