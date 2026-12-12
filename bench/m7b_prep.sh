#!/usr/bin/env bash
# M7b prep, on the home box (workstation-a) from the repository root:
#   bench/m7b_prep.sh WORKER_IP [--redo-sets]
#   bench/m7b_prep.sh --fix-check WORKER_IP
# Run each under nohup; the full prep takes about an hour, the fix check about
# half of that:
#   nohup bench/m7b_prep.sh 192.0.2.201 >~/xcom-bench/m7b/prep.out 2>&1 &
#   nohup bench/m7b_prep.sh --fix-check 192.0.2.201 >~/xcom-bench/m7b/fix-check.out 2>&1 &
# Every ssh to the worker goes over the master at $XCOM_SSH_CONTROL_PATH
# (default ~/.xcom-ssh/workstation-b), as in bench/m7_decide.sh, which says how to open
# it. This script never ends the master.
#
# Do not run either mode while M7 runs: both load the same two boxes. They
# refuse to start while an M7 driver or arm is alive.
#
# Full prep, one PASS or FAIL line per step; exits 0 only if all pass:
#   (1) pinned clones of the M7b projects on both boxes, at the same path
#       under ~/xcom-bench/m7b/src, clean at the pinned commits
#   (2) cargo fetch --locked --offline succeeds for each on both boxes
#   (3) stable rustc has one commit at home, on the worker, and for the
#       worker's agents user
#   (4) xcom (this checkout) built for x86_64-unknown-linux-musl under
#       ~/xcom-bench/m7b/xcom-target
#   (5) the equivalence sets bench/data/m7b/PROJECT-exempt.txt: two cold
#       builds at home and one on the worker (bench/m7_identity_pair.sh). Kept
#       when they exist; --redo-sets makes them again
#   (6) one untimed pool build of the workload, which fills the unit history
#       ($XDG_STATE_HOME/xcom/units.json); every unit that ran 3 s or more
#       has an entry afterwards
#   (7) the identity run: that pool tree against the plain home tree of (5),
#       bench/m7_identity.py check, outside the equivalence set
#   (8) [rule 5 v2 only; under v1 a bin is never placed] bins were placed on
#       the worker in that pool build
#   (9) [rule 5 v2 only; same reason] the link kill case with bins placed: bench/m6_kill.sh e kills the
#       agent while the bin links on the worker; it passes, and its log shows
#       the bin placed on the worker and rerun for agent_exit
#   (9b) bench/m6_kill.sh d, the proc-macro link kill, still passes
# It writes ~/xcom-bench/m7b/prep/prep.json when every step passed; the timed
# run (bench/m7b_decide.sh) will not start without it. The files go to
# ~/xcom-bench/m7b/prep.
#
# Fix check (--fix-check): two uncounted pool builds of the M7 workload
# (nushell, rust-analyzer, tracker, from ~/xcom-bench/m7/src), each a cold
# build under `xcom run` with the same flags as bench/m7_arms.sh's pool arm,
# each followed by bench/m7b_fixcheck.py on its placement log. Round 1 runs
# with whatever history the box holds; round 2 with the history round 1 left.
# Pass means round 2 (a) ran a process on the worker in the pool's last 150 s
# and (b) never had two binaries at home at once. Round 1 is printed and
# does not decide. The result is ~/xcom-bench/m7b/prep/fix-check.json, which
# the timed run also needs. The rounds are pool arms only: the check is about
# the pool, so the one-box and split arms add nothing to it.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

usage() { sed -n 2,4p "$0" >&2; exit 2; }
mode=prep worker="" redo_sets=0
while [ $# -gt 0 ]; do
    case $1 in
        --fix-check) mode=fix; shift ;;
        --redo-sets) redo_sets=1; shift ;;
        -h | --help) usage ;;
        -*) echo "m7b_prep: unknown option $1" >&2; usage ;;
        *) [ -z "$worker" ] || usage; worker=$1; shift ;;
    esac
done
[ -n "$worker" ] || usage
[ "$mode" = fix ] && [ "$redo_sets" -eq 1 ] && usage

repo=$(cd "$(dirname "$0")/.." && pwd)
m7=$HOME/xcom-bench/m7
m7b=${M7B_ROOT:-$HOME/xcom-bench/m7b}
src=$m7b/src
prep=$m7b/prep
exempt_dir=$repo/bench/data/m7b
history=${XDG_STATE_HOME:-$HOME/.local/state}/xcom/units.json
triple=x86_64-unknown-linux-musl
xcom=$m7b/xcom-target/$triple/release/xcom
ctl=${XCOM_SSH_CONTROL_PATH:-$HOME/.xcom-ssh/workstation-b}
worker_speed=0.78
failed=0
read -r -a projects < <(python3 -I "$repo/bench/m7b_work.py" --projects)

# Home paths for the clones: the repository each project is cloned from.
declare -A origin=(
    [workspacex]=$HOME/Workspace/projects/workspacex
    [nextest]=$HOME/xcom-bench/nextest
    [game-sim]=$HOME/Workspace/projects/game-sim
)
declare -A pinned=(
    [workspacex]=06718fecfe0a51a8a6f893fc65597376d760e7d4
    [nextest]=6b3f994577a98874a2e0ea5bef77fbbab3434044
    [game-sim]=72ca438c4ed4191a22ad0c0a1cd307533731c5b4
)

# The same toolchain and reproducibility settings as every M7 build.
export RUSTUP_TOOLCHAIN=stable RUSTUP_AUTO_INSTALL=0 SOURCE_DATE_EPOCH=1794441600
unset CARGO_INCREMENTAL
export XCOM_SSH_CONTROL_PATH=$ctl
export M7_ROOT=$m7b M7_PROJECTS="${projects[*]}" M7_SRC=$src M7_EXEMPT_DIR=$exempt_dir

die() { echo "m7b_prep: $*" >&2; exit 2; }
report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}
on_worker() { ssh -o BatchMode=yes -o ControlPath="$ctl" "$worker" "$@"; }
units_in() { python3 -I -c '
import json, sys
try:
    print(len(json.load(open(sys.argv[1]))["units"]))
except (OSError, ValueError, KeyError):
    print(0)' "$1"; }
slope() { python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1]))["slope"])' "$repo/bench/data/m7/tax-fit.json"; }

require_master() {
    ssh -S "$ctl" -O check "$worker" >/dev/null 2>&1 && ssh -S "$ctl" -o BatchMode=yes "$worker" true >/dev/null 2>&1 && return 0
    cat >&2 <<EOF
m7b_prep: the ssh master to $worker is gone ($ctl). Reopen it from a session that
holds a key to $worker (ssh -A from the Mac), then rerun this command:
    mkdir -p -m 700 ~/.xcom-ssh
    ssh -M -S $ctl -o ControlPersist=12h -fN $worker
EOF
    exit 3
}

refuse_while_m7_runs() {
    if pgrep -f 'm7_decide\.sh|m7_arms\.sh' >/dev/null; then
        die "an M7 driver is running on this box. Both boxes are M7's until it has finished; rerun when it has."
    fi
    [ -e "$m7/arm" ] && die "$m7/arm exists: an M7 arm is running or was cut off. Leave it to M7."
    return 0
}

for p in "${projects[@]}"; do
    [ -n "${pinned[$p]:-}" ] || die "no pinned commit for $p in this script; add its origin and commit"
done
refuse_while_m7_runs
require_master
mkdir -p "$m7b" "$prep"
echo "== load home $(cut -d' ' -f1-3 /proc/loadavg), worker $(on_worker cat /proc/loadavg | cut -d' ' -f1-3); projects ${projects[*]}"

# ---------- (1) clones ----------
tree_state() { # tree_state PROJECT: "COMMIT CHANGED_FILES" of a tree here
    echo "$(git -C "$src/$1" rev-parse HEAD 2>/dev/null) $(git -C "$src/$1" status --porcelain 2>/dev/null | wc -l)"
}

make_clones() {
    local p
    mkdir -p "$src"
    for p in "${projects[@]}"; do
        if [ ! -d "$src/$p/.git" ]; then
            git clone -q --no-hardlinks "${origin[$p]}" "$src/$p" && git -C "$src/$p" checkout -q --detach "${pinned[$p]}" ||
                echo "m7b_prep: cannot clone $p from ${origin[$p]} at ${pinned[$p]}" >&2
        fi
        # The worker gets the same tree, .git included, so its state can be checked.
        on_worker "test -d '$src/$p/.git'" 2>/dev/null ||
            { tar -C "$src" -cf - "$p" | on_worker "mkdir -p '$src' && tar -C '$src' -xf -"; } ||
            echo "m7b_prep: cannot copy $p to the worker" >&2
    done
}

check_clones() {
    local p bad=()
    [ "$(on_worker 'echo $HOME')" = "$HOME" ] || bad+=("the boxes' home directories differ, so paths differ")
    for p in "${projects[@]}"; do
        [ "$(tree_state "$p")" = "${pinned[$p]} 0" ] || bad+=("home:$p")
        [ "$(on_worker "git -C $src/$p rev-parse HEAD; git -C $src/$p status --porcelain | wc -l" 2>/dev/null | tr '\n' ' ')" = "${pinned[$p]} 0 " ] || bad+=("worker:$p")
    done
    [ ${#bad[@]} -eq 0 ]
    report $? "(1) pinned clones on both boxes, clean" "${bad[*]:-${#projects[@]} projects at $src}"
}

# ---------- (2) fetch offline ----------
check_fetches() {
    local p bad=()
    for p in "${projects[@]}"; do
        (cd "$src/$p" && cargo fetch --locked --offline >/dev/null 2>&1) || bad+=("home:$p")
        on_worker "cd $src/$p && RUSTUP_TOOLCHAIN=stable RUSTUP_AUTO_INSTALL=0 cargo fetch --locked --offline >/dev/null 2>&1" || bad+=("worker:$p")
    done
    [ ${#bad[@]} -eq 0 ]
    report $? "(2) cargo fetch --locked --offline" "${bad[*]:-all present}${bad[*]:+; run cargo fetch --locked once with a network in that tree on that box}"
}

# ---------- (3) toolchain ----------
commit_of() { grep commit-hash | cut -d' ' -f2; }

check_toolchain() {
    local home away agents
    home=$(rustc -vV | commit_of)
    away=$(on_worker 'RUSTUP_TOOLCHAIN=stable rustc -vV' | commit_of)
    agents=$(on_worker "sudo -n -u agents bash -lc 'rustup run stable rustc -vV'" 2>/dev/null | commit_of)
    [ -n "$home" ] && [ "$home" = "$away" ] && [ "$home" = "$agents" ]
    report $? "(3) stable rustc matches" "home ${home:0:9}, worker ${away:0:9}, worker agents ${agents:0:9}"
}

# ---------- (4) xcom ----------
build_xcom() {
    rustup target add "$triple" >/dev/null 2>&1 || true
    (cd "$repo" && CARGO_TARGET_DIR=$m7b/xcom-target nice -n 10 cargo build --release --target "$triple" >"$prep/xcom-build.log" 2>&1)
    report $? "(4) xcom built for $triple" "$xcom, commit $(git -C "$repo" rev-parse --short HEAD)"
}

# ---------- (5) equivalence sets ----------
make_sets() {
    local p have=1
    for p in "${projects[@]}"; do [ -s "$exempt_dir/$p-exempt.txt" ] || have=0; done
    [ -d "$m7b/id-b1" ] || have=0
    if [ "$have" -eq 1 ] && [ "$redo_sets" -eq 0 ]; then
        report 0 "(5) equivalence sets" "kept: $(for p in "${projects[@]}"; do printf '%s %s; ' "$p" "$(wc -l <"$exempt_dir/$p-exempt.txt")"; done)"
        return
    fi
    mkdir -p "$exempt_dir"
    local code=0
    "$repo/bench/m7_identity_pair.sh" pair "$worker" id-b1-$$ >"$prep/sets.out" 2>&1 || code=1
    [ "$code" -eq 0 ] && { "$repo/bench/m7_identity_pair.sh" again id-b2-$$ >>"$prep/sets.out" 2>&1 || code=1; }
    [ "$code" -eq 0 ] && { "$repo/bench/m7_identity_pair.sh" sets "$worker" "id-b1-$$" "id-b2-$$" >>"$prep/sets.out" 2>&1 || code=1; }
    if [ "$code" -eq 0 ]; then
        # The plain tree the identity run compares against keeps a fixed name.
        [ -e "$m7b/id-b1" ] && mv "$m7b/id-b1" "$m7b/id-b1.$(date +%s)"
        mv "$m7b/id-b1-$$" "$m7b/id-b1"
    fi
    report "$code" "(5) equivalence sets (two cold builds at home, one on the worker)" "see $prep/sets.out; commit bench/data/m7b/*-exempt.txt"
}

# ---------- (6) the untimed pool build, and the history ----------
pool_build() {
    local arm=$m7b/arm code before after
    [ -e "$arm" ] && die "$arm exists on this box; move it away first"
    on_worker "test ! -e '$arm'" || die "$arm exists on the worker; move it away first"
    [ -e "$prep/pool-tree" ] && die "$prep/pool-tree exists from an earlier prep; move $prep away to start again"
    before=$(units_in "$history")
    (cd "$src" && CARGO_TARGET_DIR=$arm CARGO_BUILD_BUILD_DIR=$arm exec "$xcom" run --workers "$worker" \
        --speed "$worker=$worker_speed" --slope "$(slope)" --log "$prep/pool.jsonl" -- \
        "$repo/bench/m7_together.sh" "$arm" "${projects[@]}" >"$prep/pool.home.json" 2>"$prep/pool.err")
    code=$?
    mv "$arm" "$prep/pool-tree"
    after=$(units_in "$history")
    echo "$after" >"$prep/history.count"
    [ "$code" -eq 0 ] && [ "$after" -gt "$before" ]
    report $? "(6) untimed pool build, unit history filled" "exit $code; history $before -> $after units; $(tr -d '\n' <"$prep/pool.home.json" | cut -c1-200)"
}

check_history_covers_long_units() {
    local out
    out=$(python3 -I - "$prep/pool.jsonl" "$history" <<'PY'
import json, sys
log = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
units = json.load(open(sys.argv[2]))["units"]
long_units = {l["unit"] for l in log if l.get("unit") and l["wall_ms"] >= 3000}
missing = sorted(u for u in long_units if u not in units)
print(f"{len(long_units) - len(missing)} of {len(long_units)} units of 3 s or more are in the history")
sys.exit(0 if len(missing) <= 0.1 * len(long_units) else 1)
PY
)
    report $? "(6b) the history holds the units that ran 3 s or more" "$out"
}

# ---------- (7) the identity run ----------
check_identity() {
    local p bad=() detail=""
    for p in "${projects[@]}"; do
        if python3 -I "$repo/bench/m7_identity.py" check "$m7b/id-b1/$p" "$prep/pool-tree/$p" "$exempt_dir/$p-exempt.txt" >"$prep/identity.$p.json"; then
            detail+="$p same; "
        else
            bad+=("$p"); detail+="$p DIFFERS ($prep/identity.$p.json); "
        fi
    done
    [ ${#bad[@]} -eq 0 ]
    report $? "(7) identity run: pool tree against the plain tree, outside the equivalence set" "$detail"
}

# ---------- (8) bins placed ----------
check_bins_placed() {
    local out
    out=$(python3 -I "$repo/bench/m7b_fixcheck.py" "$prep/pool.jsonl")
    python3 -I -c '
import json, sys
r = json.loads(sys.argv[1])
sys.exit(0 if r.get("bins_placed", 0) >= 1 else 1)' "$out"
    report $? "(8) bins placed on the worker in the pool build" "$out"
}

# ---------- (9) the link kill case with bins placed ----------
# Case (d) loses the worker before the bin starts, so its bin always runs
# home (no_worker); case (e) kills during the bin's own link on the worker.
check_kill_case() {
    local out code run bins
    out=$(CARGO_TARGET_DIR=$m7b/xcom-target "$repo/bench/m6_kill.sh" "$worker" e 2>&1)
    code=$?
    echo "$out" | grep -E '^(PASS|FAIL|== \(e)' | sed 's/^/    /'
    # The work directory this invocation printed, not the newest one on disk.
    run=$(echo "$out" | sed -n 's/^== work directory \([^,]*\),.*/\1/p' | head -1)
    bins=$(python3 -I - "$run/e.jsonl" <<'PY'
import json, sys
try:
    lines = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
except OSError:
    lines = []
print(sum(1 for l in lines if l["placement"] == "remote" and ";bin;" in (l.get("unit") or "")
          and l["rerun"] and l["rerun_reason"] == "agent_exit"))
PY
)
    [ "$code" -eq 0 ] && [ -n "$run" ] && [ "${bins:-0}" -ge 1 ]
    report $? "(9) bench/m6_kill.sh e: kill during a bin link on the worker, rerun at home, identical" \
        "exit $code; $bins bin(s) placed on the worker and rerun for agent_exit in ${run:-no run directory}"
}

# Case (d) still has to pass with bins eligible.
check_proc_macro_kill_case() {
    local out code
    out=$(CARGO_TARGET_DIR=$m7b/xcom-target "$repo/bench/m6_kill.sh" "$worker" d 2>&1)
    code=$?
    echo "$out" | grep -E '^(PASS|FAIL)' | sed 's/^/    /'
    report "$code" "(9b) bench/m6_kill.sh d: kill during a proc-macro link, rerun at home, identical" \
        "exit $code; $(echo "$out" | sed -n 's/^== work directory \([^,]*\),.*/\1/p' | head -1)"
}

finish_prep() {
    [ "$failed" -eq 0 ] || { echo "== prep failed; $prep/prep.json not written"; return; }
    python3 -I - "$prep/prep.json" "$(git -C "$repo" rev-parse HEAD)" "$(cat "$prep/history.count")" "${projects[*]}" <<'PY'
import datetime, json, sys
out, commit, units, projects = sys.argv[1:5]
json.dump({"ok": True, "commit": commit, "history_units": int(units), "projects": projects.split(),
           "when": datetime.datetime.now(datetime.timezone.utc).isoformat()}, open(out, "w"))
PY
    echo "== prep passed; $prep/prep.json written. Next: bench/m7b_prep.sh --fix-check $worker"
}

# ---------- the fix check ----------
fix_round() { # fix_round N: pool build of the M7 workload; prints the check's JSON; exit is the check's
    local n=$1 dir=$m7b/fix/round-$1 arm=$m7b/fix/round-$1/arm p
    local fix_projects=(nushell rust-analyzer tracker) fsrc=${M7_FIX_SRC:-$m7/src}
    [ -e "$dir" ] && die "$dir exists from an earlier fix check; move $m7b/fix away to start again"
    mkdir -p "$dir"
    (cd "$fsrc" && M7_SRC=$fsrc CARGO_TARGET_DIR=$arm CARGO_BUILD_BUILD_DIR=$arm exec "$xcom" run --workers "$worker" \
        --speed "$worker=$worker_speed" --slope "$(slope)" --log "$dir/pool.jsonl" -- \
        env M7_SRC="$fsrc" "$repo/bench/m7_together.sh" "$arm" "${fix_projects[@]}" >"$dir/pool.home.json" 2>"$dir/pool.err")
    echo "round $n: pool exit $?, $(tr -d '\n' <"$dir/pool.home.json" | cut -c1-160)" >&2
    python3 -I "$repo/bench/m7b_fixcheck.py" "$dir/pool.jsonl" | tee "$dir/fixcheck.json"
    local code=${PIPESTATUS[0]}
    # Only trees this check made, cleaned with cargo as bench/m7_decide.sh does.
    for p in "${fix_projects[@]}"; do
        [ -f "$arm/$p/CACHEDIR.TAG" ] && (cd "$fsrc/$p" && CARGO_TARGET_DIR=$arm/$p CARGO_BUILD_BUILD_DIR=$arm/$p cargo clean --offline -q)
    done
    return "$code"
}

fix_check() {
    [ -x "$xcom" ] || { build_xcom; [ "$failed" -eq 0 ] || exit 1; }
    mkdir -p "$m7b/fix"
    local r1 r2 c1 c2
    r1=$(fix_round 1); c1=$?
    require_master
    r2=$(fix_round 2); c2=$?
    report "$c1" "(fix-check round 1, cold history for these units; informational)" "$r1"
    report "$c2" "(fix-check round 2, warm history: the worker runs in the last 150 s, no two bins at home)" "$r2"
    python3 -I - "$prep/fix-check.json" "$c2" "$r1" "$r2" "$(git -C "$repo" rev-parse HEAD)" <<'PY'
import json, sys
out, c2, r1, r2, commit = sys.argv[1:6]
json.dump({"pass": c2 == "0", "commit": commit, "round1": json.loads(r1 or "{}"), "round2": json.loads(r2 or "{}")},
          open(out, "w"))
PY
    echo "== wrote $prep/fix-check.json"
    [ "$c2" -eq 0 ]
}

if [ "$mode" = fix ]; then
    fix_check
    exit $?
fi

make_clones
check_clones
check_fetches
check_toolchain
build_xcom
[ "$failed" -eq 0 ] || { echo "== stopping: fix the steps above first"; exit 1; }
make_sets
[ "$failed" -eq 0 ] || { echo "== stopping: no equivalence sets"; exit 1; }
require_master
pool_build
if [ -f "$prep/pool.jsonl" ]; then
    check_history_covers_long_units
    check_identity
    check_bins_placed
fi
require_master
check_kill_case
require_master
check_proc_macro_kill_case
finish_prep
exit $failed
