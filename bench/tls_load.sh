#!/usr/bin/env bash
# Home's reply latency per transport while home is busy, on a Linux home box:
#   bench/tls_load.sh [-r ROUNDS] [-b BURNERS] [-n UNITS] [-p PARALLEL] [-f FILES] [-c SPINS] [-k MAX_KIB] SPEC...
# SPEC is any --workers value: `tls:HOST:PORT`, an ssh host, `loopback`; or
# `tls:self`, an `xcom serve` started here on 127.0.0.1 with its own device key,
# paired with a home key made for the run (as M1_TRANSPORT=tls does).
# Each round runs every SPEC once, in turn, with BURNERS (default 16) CPU
# burners at nice 10 on home, the way a 16-way cargo build loads it. A run
# places UNITS (default 400) processes, PARALLEL (default 16) at a time, each
# reading FILES (default 24) files of 2 KiB to MAX_KIB (default 64) from a tree made fresh for the
# run, so every read is a cold miss that waits on home, and writing a copy of
# them, which the worker puts home. With SPINS, each unit
# spins that many awk loop turns after each read (1e6 is about 30 ms), which
# loads the worker the way a compile does. Prints one line per run
# and a table per SPEC: placed, home_wait per request and per process, start_us
# (median and p90) and wall. Exits 1 if a run fails or places nothing.
# Env: XCOM (default target/x86_64-unknown-linux-musl/release/xcom),
#      TLS_LOAD_ROOT (default /work/xcom-tlsload-$USER).
set -uo pipefail

rounds=3 burners=16 units=400 parallel=16 files=24 spins=0 max_kib=64
while getopts r:b:n:p:f:c:k: opt; do
    case $opt in
        r) rounds=$OPTARG ;; b) burners=$OPTARG ;; n) units=$OPTARG ;;
        p) parallel=$OPTARG ;; f) files=$OPTARG ;; c) spins=$OPTARG ;; k) max_kib=$OPTARG ;; *) sed -n 2,3p "$0" >&2; exit 2 ;;
    esac
done
shift $((OPTIND - 1))
[ $# -ge 1 ] || { sed -n 2,3p "$0" >&2; exit 2; }
repo=$(cd "$(dirname "$0")/.." && pwd)
xcom=${XCOM:-$repo/target/x86_64-unknown-linux-musl/release/xcom}
root=${TLS_LOAD_ROOT:-/work/xcom-tlsload-$USER}
[ -x "$xcom" ] || { echo "FAIL no xcom binary at $xcom (set XCOM)" >&2; exit 1; }
# The root sits in a shared directory and holds a script this run executes,
# so it must be this user's alone: another account could have made it first,
# or planted a symlink.
mkdir -m 700 "$root" 2>/dev/null
if [ ! -d "$root" ] || [ -L "$root" ] || [ "$(stat -c %U "$root")" != "$USER" ] \
    || [ $((0$(stat -c %a "$root") & 022)) -ne 0 ]; then
    echo "FAIL $root must be a directory owned by $USER, not a symlink, writable by nobody else;" \
        "remove it or set TLS_LOAD_ROOT" >&2
    exit 1
fi
mkdir -p "$root/bin" "$root/out"
work=$(mktemp -d "$root/out/run-XXXXXX")
echo "== work directory $work"

# The unit is under the exported root, so it runs from home's view.
unit=$root/bin/tls_load_unit.sh
unit_tmp=$(mktemp "$work/unit-XXXXXX")
cat >"$unit_tmp" <<UNIT
#!/bin/sh
# Copies every file of one unit's directory to OUT, spinning after each, the
# way a compile reads its inputs and writes its outputs; prints the index and
# the checksum of what it wrote.
#   tls_load_unit.sh DIR OUT
for f in "\$1"/*; do
    cat "\$f" >>"\$2"
    [ $spins -gt 0 ] && awk 'BEGIN { for (i = 0; i < $spins; i++) ; }'
done
cksum <"\$2" | sed "s|^|\$(basename "\$1") |"
UNIT
chmod 700 "$unit_tmp"
mv -f "$unit_tmp" "$unit"

make_tree() { # make_tree DIR: UNITS directories of FILES files each
    python3 -I - "$1" "$units" "$files" "$max_kib" <<'PY'
import os, random, sys
top, units, files, max_kib = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
rng = random.Random(top)
for u in range(units):
    d = os.path.join(top, str(u))
    os.makedirs(d)
    for f in range(files):
        with open(os.path.join(d, f"f{f}"), "wb") as out:
            out.write(rng.randbytes(rng.randint(2048, max_kib * 1024)))
PY
}

burner_pids=()
start_burners() {
    local i
    for ((i = 0; i < burners; i++)); do
        nice -n 10 sh -c 'while :; do :; done' &
        burner_pids+=($!)
    done
}
stop_burners() { [ ${#burner_pids[@]} -gt 0 ] && kill "${burner_pids[@]}" 2>/dev/null; burner_pids=(); }
trap stop_burners EXIT

serve_pid=
start_self_worker() { # writes the spec of a paired `xcom serve` on loopback to $work/self.spec
    local home=$work/state-home worker=$work/state-worker i=0
    mkdir -p "$home" "$worker"
    XDG_STATE_HOME=$worker "$xcom" trust add "$(XDG_STATE_HOME=$home "$xcom" id)" --name home --role home >/dev/null
    XDG_STATE_HOME=$home "$xcom" trust add "$(XDG_STATE_HOME=$worker "$xcom" id)" --name self --role worker >/dev/null
    XDG_STATE_HOME=$worker "$xcom" serve --listen 127.0.0.1:0 --json >"$work/serve.out" 2>"$work/serve.err" &
    serve_pid=$!
    until grep -q listening "$work/serve.out" 2>/dev/null; do
        i=$((i + 1))
        [ "$i" -le 100 ] && kill -0 "$serve_pid" 2>/dev/null || { cat "$work/serve.err" >&2; return 1; }
        sleep 0.1
    done
    python3 -I -c 'import json,sys; print("tls:" + json.load(open(sys.argv[1]))["listening"])' \
        "$work/serve.out" >"$work/self.spec"
}

# Each spec's home state: the run's own key for tls:self, this user's otherwise.
specs=() states=()
for spec in "$@"; do
    state=${XDG_STATE_HOME:-$HOME/.local/state}
    if [ "$spec" = tls:self ]; then
        start_self_worker || { echo "FAIL cannot start a loopback TLS worker" >&2; exit 1; }
        spec=$(cat "$work/self.spec") state=$work/state-home
    fi
    specs+=("$spec") states+=("$state")
done
trap 'stop_burners; [ -n "$serve_pid" ] && kill "$serve_pid" 2>/dev/null' EXIT

failed=0
run_one() { # run_one SPEC STATE LABEL
    local spec=$1 state=$2 label=$3 tree=$work/$3 code t0 t1
    make_tree "$tree"
    mkdir -p "$work/out-$label"
    t0=$EPOCHREALTIME
    (cd "$root" && XDG_STATE_HOME=$state XCOM_PLACE=$unit CARGO_TARGET_DIR=$root/out \
        "$xcom" run --workers "$spec" --place remote --log "$work/$label.jsonl" -- \
        bash -c 'for d in "$1"/*; do echo "$d" "$4/${d##*/}"; done | xargs -P "$2" -n2 "$RUSTC_WRAPPER" "$3"' \
        bash "$tree" "$parallel" "$unit" "$work/out-$label") \
        >"$work/$label.out" 2>"$work/$label.err"
    code=$?
    t1=$EPOCHREALTIME
    echo "$label $spec exit=$code wall_s=$(awk -v a="${t0/./}" -v b="${t1/./}" 'BEGIN{printf "%.2f", (b-a)/1e6}')" \
        | tee -a "$work/runs.txt"
    [ "$code" -eq 0 ] || { tail -5 "$work/$label.err"; failed=1; }
}

start_burners
for ((r = 1; r <= rounds; r++)); do
    for i in "${!specs[@]}"; do
        run_one "${specs[$i]}" "${states[$i]}" "r$r-s$((i + 1))"
    done
done
stop_burners

python3 -I "$repo/bench/tls_load.py" "$work" "${specs[@]}" || failed=1
exit $failed
