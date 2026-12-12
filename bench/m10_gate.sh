#!/usr/bin/env bash
# M10 gates 1 and 2, inputs: per-process times of both workloads on one box alone.
#   bench/m10_gate.sh BOX OUT_DIR       (from mac-laptop; the box must be held)
# On BOX, in order: 60 s of idle (CPU the box spends with nothing of ours
# running), then for each workload 5 solo runs of unit 0 and 3 full runs
# (N=144 units, P=the box's threads, every unit timed). Leaves in OUT_DIR:
#   idle.json  BOX.WORKLOAD.solo.times  BOX.WORKLOAD.rK.times  BOX.WORKLOAD.rK.json
# Feed the .times files to bench/m10_ceiling.py. Deletes nothing but the box's
# own out/ run directories, through scratch-clean.
set -uo pipefail
[ $# -eq 2 ] || { sed -n 2,3p "$0" >&2; exit 2; }
box=$1 out=$2
. "$(dirname "$0")/m10_lib.sh"
root=$(root_of "$box")
slots=$(slots_of "$box") || { echo "unknown box $box" >&2; exit 2; }
n=${M10_N:-144}
mkdir -p "$out"
# The command goes in through bash -s: laptop-d's login shell is not bash.
r() { ssh -o LogLevel=ERROR -o BatchMode=yes "$(ssh_target_of "$box")" bash -s <<<"export M10_ROOT=$root; $*"; }

# M10_SKIP_QUIET=1 measures a box that never gets quiet; the report then flags the
# foreign CPU of every run instead.
if [ -z "${M10_SKIP_QUIET:-}" ]; then
    "$(dirname "$0")/m10_wait_quiet.sh" "$box" "${M10_QUIET_S:-900}" >"$out/$box.quiet.log" || { cat "$out/$box.quiet.log"; exit 69; }
else
    echo "quiet wait skipped" >>"$out/$box.quiet.log"
fi
r "$root/bin/m10_idle.sh 60" >"$out/$box.idle.json"
cat "$out/$box.idle.json"

for wl in sweep gamesim; do
    for k in 1 2 3 4 5; do
        r "M10_TIMES=$root/out/solo-$wl.times $root/bin/m10_unit.sh $wl 0" >/dev/null
    done
    r "cat $root/out/solo-$wl.times; rm -f $root/out/solo-$wl.times" >"$out/$box.$wl.solo.times"
    for k in 1 2 3; do
        label=gate-$wl-r$k
        r "$root/bin/m10_payload.sh $wl $n $slots $label times" >"$out/$box.$wl.r$k.json"
        r "cat $root/out/$label/times.txt" >"$out/$box.$wl.r$k.times"
        cat "$out/$box.$wl.r$k.json"
        r "scratch-clean $root/out/$label" >/dev/null 2>&1
    done
done
