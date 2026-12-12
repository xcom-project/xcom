#!/usr/bin/env bash
# M7b, the held-out run of rule 5 v2, on the home box (workstation-a) from the
# repository root:
#   bench/m7b_decide.sh WORKER_IP [--rounds N] [--dry-run [--live]]
# Run it on workstation-a under nohup, after bench/m7b_prep.sh and its fix check
# have passed:
#   nohup bench/m7b_decide.sh 192.0.2.201 >~/xcom-bench/m7b/decide.out 2>&1 &
#
# This is bench/m7_decide.sh with the workload swapped. The three arms (one
# box, split, pool), the 9 rounds and their rotation, the O sampler every 30 s,
# the ssh master check before each round (and `ssh -O exit` after the last),
# the 8 h budget, the resume of finished rounds and the cmp of every pool tree
# against the one-box tree are that script's, run through its variables:
#   M7_PROJECTS   workspacex nextest game-sim, plus jobrunner when
#                 bench/m7b_work.py finds their work under 3500 thread-seconds
#                 by their timings (it does not: 4200.1 thread-s, from
#                 bench/workstation-a-cargo-timing.html and bench/data/workloads)
#   M7_ROOT       ~/xcom-bench/m7b (M7_ROOT of the run): sources, arm root,
#                 xcom binary and rounds. M7's tree under ~/xcom-bench/m7 is
#                 not touched
#   M7_EXEMPT_DIR bench/data/m7b: the equivalence sets bench/m7b_prep.sh wrote
#   M7_MODEL      bench/m7b_model.py: a bound for the round's display. It
#                 stands in for the simulator, which has no profile of this
#                 workload (see its header for what that costs)
#   M7_SPLIT_MODEL bench/m7b_model.py again: bench/m7_arms.sh calls it just
#                 before the split arm, on the capacity probed then, and
#                 builds the division with the lowest max(critical path,
#                 work / capacity) over the two boxes. The bound of all six
#                 divisions goes in the round's data (arms.jsonl, split arm)
#   M7_REPORTER   bench/m7b_report.py: the M7b verdict rows
# The master is the same one M7 uses, $XCOM_SSH_CONTROL_PATH (default
# ~/.xcom-ssh/workstation-b); see bench/m7_decide.sh for how to open it.
#
# Before round 1 it refuses to start unless
#   - bench/m7b_prep.sh left ~/xcom-bench/m7b/prep/prep.json (clones, fetches,
#     equivalence sets, the untimed pool build, the identity run and the
#     link kill case all passed),
#   - bench/m7b_prep.sh --fix-check left prep/fix-check.json with "pass": true,
#   - the unit history ($XDG_STATE_HOME/xcom/units.json) holds at least the
#     units the prep's pool build recorded.
# The timed rounds therefore run with a warm history. It writes the history's
# size to ROUNDS/history-at-start.json for the report.
#
# --rounds N   rounds to reach (default 9)
# --dry-run    offline, against fixtures: prints the workload and its work, the
#              rotation, the split the model picks for fixture capacities,
#              what a real run would refuse for, and the verdict section of
#              a report built from nine fixture rounds. Touches no box and
#              writes only to a temporary directory. With --live it instead
#              runs bench/m7_decide.sh --dry-run for this workload, which
#              needs the ssh master and measures both boxes.
set -uo pipefail

die() { echo "m7b_decide: $*" >&2; exit 2; }
usage() { sed -n 2,4p "$0" >&2; exit 2; }

worker="" rounds=9 dry=0 live=0
while [ $# -gt 0 ]; do
    case $1 in
        --rounds) [ $# -ge 2 ] || usage; rounds=$2; shift 2 ;;
        --rounds=*) rounds=${1#*=}; shift ;;
        --dry-run) dry=1; shift ;;
        --live) live=1; shift ;;
        -h | --help) usage ;;
        -*) echo "m7b_decide: unknown option $1" >&2; usage ;;
        *) [ -z "$worker" ] || usage; worker=$1; shift ;;
    esac
done
[ -n "$worker" ] || usage
[ "$live" -eq 0 ] || [ "$dry" -eq 1 ] || die "--live goes with --dry-run"
[[ $rounds =~ ^[1-9][0-9]*$ ]] || die "--rounds takes a positive whole number, not '$rounds'"

repo=$(cd "$(dirname "$0")/.." && pwd)
m7b=${M7B_ROOT:-$HOME/xcom-bench/m7b}
state=${XDG_STATE_HOME:-$HOME/.local/state}/xcom
history=$state/units.json
exempt_dir=$repo/bench/data/m7b
fixture=$repo/bench/data/m7b/fixture
read -r -a projects < <(python3 -I "$repo/bench/m7b_work.py" --projects)
[ ${#projects[@]} -ge 3 ] || die "bench/m7b_work.py gave no workload"

export M7_ROOT=$m7b M7_PROJECTS="${projects[*]}" M7_SRC=$m7b/src M7_EXEMPT_DIR=$exempt_dir
export M7_MODEL=$repo/bench/m7b_model.py M7_SPLIT_MODEL=$repo/bench/m7b_model.py M7_REPORTER=$repo/bench/m7b_report.py
export M7_DECIDE_DIR=${M7_DECIDE_DIR:-$m7b/decide}
export M7_REPORT=${M7_REPORT:-$repo/bench/m7b-report.md}
# bench/m7_decide.sh passes the simulator's profile on; the model ignores it.
export M7_PROFILE=$repo/bench/data/m7b/no-profile

units_in() { # units_in FILE: the number of units a history file holds, 0 when it has none
    python3 -I -c '
import json, sys
try:
    print(len(json.load(open(sys.argv[1]))["units"]))
except (OSError, ValueError, KeyError):
    print(0)' "$1"
}

json_field() { # json_field FILE FIELD: a top-level field, empty when the file or field is missing
    python3 -I -c '
import json, sys
try:
    print(json.load(open(sys.argv[1]))[sys.argv[2]])
except (OSError, ValueError, KeyError):
    pass' "$1" "$2"
}

# Why a real run would not start; one line each, none when it may.
refusals() {
    local p prep_units now
    for p in "${projects[@]}"; do
        [ -d "$m7b/src/$p" ] || echo "no source tree $m7b/src/$p (run bench/m7b_prep.sh)"
        [ -f "$exempt_dir/$p-exempt.txt" ] || echo "no equivalence set $exempt_dir/$p-exempt.txt (run bench/m7b_prep.sh)"
    done
    [ -x "$m7b/xcom-target/x86_64-unknown-linux-musl/release/xcom" ] || echo "no xcom binary under $m7b/xcom-target (run bench/m7b_prep.sh)"
    [ -f "$m7b/prep/prep.json" ] || echo "no $m7b/prep/prep.json: bench/m7b_prep.sh has not passed"
    [ "$(json_field "$m7b/prep/fix-check.json" pass)" = True ] || echo "no passing $m7b/prep/fix-check.json: run bench/m7b_prep.sh --fix-check WORKER_IP"
    prep_units=$(json_field "$m7b/prep/prep.json" history_units)
    now=$(units_in "$history")
    if [ -z "$prep_units" ] || [ "$now" -lt "${prep_units:-1}" ]; then
        echo "the unit history $history holds $now units; the prep's pool build recorded ${prep_units:-an unknown number}"
    fi
}

order_of() { # as bench/m7_decide.sh: a rotation of one,split,pool
    local rotations=(one,split,pool split,pool,one pool,one,split)
    echo "${rotations[$(( ($1 - 1) % 3 ))]}"
}

dry_run_offline() {
    local tmp n
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/m7b-dry-XXXXXX") || die "no temporary directory"
    echo "m7b_decide: dry run, offline, against fixtures; no box is touched"
    python3 -I "$repo/bench/m7b_work.py"
    echo "fixture capacities: home $(cat "$fixture/capacity.home.json"), worker $(cat "$fixture/capacity.worker.json")"
    echo "model: $(python3 -I "$M7_MODEL" --round "$fixture/capacity.home.json" "$fixture/capacity.worker.json")"
    echo "split arm, per round: probed just before the arm, divided by the lowest bound (illustrative worker probes: the fixture's, times 1 to 3)"
    for n in $(seq "$rounds"); do
        echo "round $n: order $(order_of "$n")"
        python3 -I "$repo/bench/m7b_decide_dry.py" "$fixture" "$n" "$(order_of "$n")" | sed 's/^/  /'
    done
    echo "refused for, on this box now:"
    local reasons
    reasons=$(refusals)
    if [ -n "$reasons" ]; then sed 's/^/  - /' <<<"$reasons"; else echo "  nothing: a real run would start"; fi
    python3 -I - "$repo" "$tmp" "$rounds" <<'PY'
import json, os, sys
repo, tmp, rounds = sys.argv[1], sys.argv[2], int(sys.argv[3])
sys.path.insert(0, os.path.join(repo, "bench"))
import m7b_report
for n in range(1, rounds + 1):
    r = m7b_report.fixture_round(n, 1000.0, 800.0, 760.0)
    r["fixture"] = True
    json.dump(r, open(os.path.join(tmp, f"round-{n}.json"), "w"))
json.dump({"path": "fixture", "units": 1250, "bytes": 90000, "prep_units": 1250},
          open(os.path.join(tmp, "history-at-start.json"), "w"))
PY
    echo "report from $rounds fixture rounds:"
    python3 -I "$M7_REPORTER" "$tmp" "$rounds" | sed -n '/^## Verdict/,/^## Ratios/p' | sed '$d'
    rm -f "$tmp"/round-*.json "$tmp/history-at-start.json" && rmdir "$tmp"
}

if [ "$dry" -eq 1 ]; then
    if [ "$live" -eq 1 ]; then
        exec "$repo/bench/m7_decide.sh" "$worker" --rounds "$rounds" --dry-run
    fi
    dry_run_offline
    exit 0
fi

reasons=$(refusals)
if [ -n "$reasons" ]; then
    echo "m7b_decide: not started:" >&2
    sed 's/^/  - /' <<<"$reasons" >&2
    exit 2
fi

mkdir -p "$M7_DECIDE_DIR"
if [ ! -f "$M7_DECIDE_DIR/history-at-start.json" ]; then
    python3 -I - "$history" "$m7b/prep/prep.json" "$M7_DECIDE_DIR/history-at-start.json" <<'PY'
import json, os, sys
history, prep, out = sys.argv[1:4]
units = len(json.load(open(history))["units"])
json.dump({"path": history, "units": units, "bytes": os.path.getsize(history),
           "prep_units": json.load(open(prep))["history_units"]}, open(out, "w"))
PY
fi
exec "$repo/bench/m7_decide.sh" "$worker" --rounds "$rounds"
