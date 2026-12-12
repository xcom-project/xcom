#!/usr/bin/env bash
# M1 done-check, on a Linux box from the repository root:
#   bench/m1_loopback.sh
# Builds xcom, then checks over a loopback worker that
#   (a) artefacts are byte-identical to a plain build at the same paths,
#   (b) a compile error gives the same exit code and stderr as plain,
#   (c) the log shows at least one remote placement,
#   (d) one planted byte makes the identity check fail.
# With M1_TRANSPORT=tls the worker is a real `xcom serve` on 127.0.0.1 with
# its own device key, paired by hand with the home's, and the builds go over
# TLS (--workers tls:127.0.0.1:PORT) instead of the local child. Checks (a)
# to (d) are the same.
# With M1_WORKER=tls:HOST:PORT (and M1_STATE=DIR, the home's state directory)
# the worker is one that already runs on another box and is already paired,
# for example by `xcom pair`; nothing is started here and the checks are the
# same. bench/pair_proof.py makes such a pairing and runs this.
# Prints one PASS or FAIL line per check; exits 1 if any check fails.
# Each run leaves its files in a new directory under ~/xcom-bench/m1.
set -uo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
target_triple=x86_64-unknown-linux-musl
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

list_files() { (cd "$1" && find . -type f | sort); }

# Cargo keys its rustc query cache by a hash that includes the wrapper path,
# so .rustc_info.json differs under any RUSTC_WRAPPER (seen 2026-11-13: same
# outputs, different keys). It is compared by its cached outputs instead.
RUSTC_INFO=./.rustc_info.json

# Files under both trees, the same set and the same bytes. Lists differences on stderr.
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

# A plain cargo build, then moves its output aside so the next build is cold
# at the same absolute paths.
plain_build() { # plain_build DIR STDERR_FILE
    (cd "$1" && env -u RUSTC_WRAPPER cargo build --release --offline 2>"$2")
    local code=$?
    mv "$1/target" "$1/target.plain"
    mv "$1/build" "$1/build.plain"
    return $code
}

xcom_build() { # xcom_build DIR PLACE LOG STDERR_FILE
    (cd "$1" && "$xcom" run --workers "$workers" --place "$2" --log "$3" -- \
        cargo build --release --offline 2>"$4")
}

echo "== building xcom ($target_triple)"
rustup target add "$target_triple" >/dev/null 2>&1 || true
if ! (cd "$repo" && cargo build --release --target "$target_triple"); then
    echo "FAIL build xcom"
    exit 1
fi
xcom="$repo/target/$target_triple/release/xcom"
if ldd "$xcom" 2>&1 | grep -qE 'not a dynamic executable|statically linked'; then
    report 0 "static binary" "$xcom"
else
    report 1 "static binary" "$(ldd "$xcom" 2>&1 | head -1)"
fi

mkdir -p "$HOME/xcom-bench/m1"
work=$(mktemp -d "$HOME/xcom-bench/m1/run-XXXXXX")
echo "== work directory $work"

# A worker with its own device key in its own state directory, listening on
# loopback; the home pairs with it and it pairs with the home.
serve_pid=
start_tls_worker() {
    local home_state=$work/state-home worker_state=$work/state-worker home_id worker_id
    mkdir -p "$home_state" "$worker_state"
    home_id=$(XCOM_STATE_DIR=$home_state "$xcom" id) || return 1
    worker_id=$(XCOM_STATE_DIR=$worker_state "$xcom" id) || return 1
    XCOM_STATE_DIR=$home_state "$xcom" trust add "$worker_id" --name worker --role worker >/dev/null || return 1
    XCOM_STATE_DIR=$worker_state "$xcom" trust add "$home_id" --name home --role home >/dev/null || return 1
    XCOM_STATE_DIR=$worker_state "$xcom" serve --listen 127.0.0.1:0 --json >"$work/serve.out" 2>"$work/serve.err" &
    serve_pid=$!
    local i=0
    until grep -q listening "$work/serve.out" 2>/dev/null; do
        i=$((i + 1))
        [ "$i" -le 100 ] && kill -0 "$serve_pid" 2>/dev/null || { cat "$work/serve.err" >&2; return 1; }
        sleep 0.1
    done
    port=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["listening"].rsplit(":",1)[1])' "$work/serve.out")
    workers=tls:127.0.0.1:$port
    export XCOM_STATE_DIR=$home_state
    trap 'kill "$serve_pid" 2>/dev/null' EXIT
}

workers=loopback
if [ -n "${M1_WORKER:-}" ]; then
    workers=$M1_WORKER
    [ -n "${M1_STATE:-}" ] && export XDG_STATE_HOME=$M1_STATE
    report 0 "remote TLS worker" "$workers, home device $("$xcom" id | cut -c1-7)"
elif [ "${M1_TRANSPORT:-loopback}" = tls ]; then
    start_tls_worker || { report 1 "start a TLS worker"; exit 1; }
    report 0 "TLS worker" "$workers, device $(XCOM_STATE_DIR=$work/state-worker "$xcom" id | cut -c1-7)"
fi
# Pin both directories: a configured build.build-dir would keep the second build warm.
export CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=build
unset CARGO_INCREMENTAL

echo "== (a) identity: fixture workspace, plain then xcom --place remote"
cp -R "$repo/tests/fixtures/ws" "$work/ws"
ws="$work/ws"
plain_build "$ws" "$work/ws.plain.err" || { cat "$work/ws.plain.err"; report 1 "plain build"; exit 1; }
xcom_build "$ws" remote "$work/ws.jsonl" "$work/ws.xcom.err"
xcom_code=$?
if [ "$xcom_code" -ne 0 ]; then cat "$work/ws.xcom.err"; fi
report "$xcom_code" "xcom build exits 0"
same_tree "$ws/target.plain" "$ws/target" && same_tree "$ws/build.plain" "$ws/build"
report $? "(a) artefacts identical" "$(( $(file_count "$ws/target") + $(file_count "$ws/build") )) files"

echo "== (b) exit code and stderr of a failing build, xcom --place remote"
cp -R "$repo/tests/fixtures/broken" "$work/broken"
br="$work/broken"
plain_build "$br" "$work/broken.plain.err"
plain_code=$?
xcom_build "$br" remote "$work/broken.jsonl" "$work/broken.xcom.err"
xcom_code=$?
remote_broken=$(grep -cE '"crate":"broken",("unit":"[^"]*",)?"placement":"remote"' "$work/broken.jsonl")
[ "$plain_code" -ne 0 ] && [ "$plain_code" -eq "$xcom_code" ] \
    && cmp -s "$work/broken.plain.err" "$work/broken.xcom.err" && [ "$remote_broken" -ge 1 ]
status=$?
[ $status -ne 0 ] && diff "$work/broken.plain.err" "$work/broken.xcom.err" >&2
report $status "(b) failing build passes through" \
    "plain exit $plain_code, xcom exit $xcom_code, stderr $(wc -c <"$work/broken.xcom.err") bytes, remote $remote_broken"

echo "== (c) remote placements in the log"
remote=$(grep -c '"placement":"remote"' "$work/ws.jsonl")
total=$(wc -l <"$work/ws.jsonl" | tr -d ' ')
[ "$remote" -ge 1 ]
report $? "(c) log shows a remote placement" "$remote of $total processes"

echo "== (d) a planted byte fails the identity check"
cp -R "$ws/target" "$work/planted"
victim=$(cd "$work/planted" && find . -type f -name '*.rlib' | sort | head -1)
printf '\x5a' | dd of="$work/planted/$victim" bs=1 seek=64 count=1 conv=notrunc 2>/dev/null
if [ -z "$victim" ] || cmp -s "$ws/target/$victim" "$work/planted/$victim"; then
    report 1 "(d) planted byte is caught" "could not plant a byte"
else
    ! same_tree "$ws/target.plain" "$work/planted" 2>/dev/null
    report $? "(d) planted byte is caught" "$victim"
fi

exit $failed
