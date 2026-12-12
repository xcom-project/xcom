#!/usr/bin/env bash
# M10 paired rounds, from mac-laptop, boxes already held through jobsched:
#   bench/m10_rounds.sh WORKLOAD OUT_DIR [ROUNDS]     WORKLOAD is sweep or gamesim
# Each round runs every arm once in an order rotated by one per round:
#   one-workstation-a  one-workstation-b  pool2 (xcom at workstation-a, worker workstation-b)
# one-laptop-d and pool3 are not run (see bench/m10-report.md: laptop-d has no
# bwrap, so it cannot be an xcom worker, and it is 4 times slower than the others).
# Before a round it waits up to $M10_QUIET_S (default 300) for workstation-a and workstation-b
# to be quiet (bench/m10_wait_quiet.sh); a box that stays busy skips the round,
# which counts as invalid. Leaves in OUT_DIR, per round K and arm A:
#   rK.A.json      the arm's payload line (makespan, digest, units, foreign CPU)
#   rK.pool2.xcom.jsonl      xcom's placement log
#   rK.pool2.workstation-b.samples    workstation-b's busy ticks every 0.25 s through the arm
#   rounds.log     the order and the clock times of each arm
# Each arm's own output directory is pruned with scratch-clean.
set -uo pipefail
[ $# -ge 2 ] || { sed -n 2,3p "$0" >&2; exit 2; }
workload=$1 out=$2 rounds=${3:-9}
here=$(cd "$(dirname "$0")" && pwd)
n=144
root=/work/xcom-m10
mkdir -p "$out"
arms=(one-workstation-a one-workstation-b pool2)
ssh_opts=(-o LogLevel=ERROR -o BatchMode=yes)
box() { local b=$1; shift; ssh "${ssh_opts[@]}" "$b" bash -s <<<"export M10_ROOT=$root; $*"; }

run_arm() { # run_arm ROUND ARM
    local r=$1 arm=$2 label=r$1-$2 f=$out/r$1.$2.json
    case $arm in
        one-workstation-a) box workstation-a "$root/bin/m10_payload.sh $workload $n 12 $label" >"$f" ;;
        one-workstation-b) box workstation-b "$root/bin/m10_payload.sh $workload $n 16 $label" >"$f" ;;
        pool2)
            local stop=$root/out/$label.stop
            box workstation-b "rm -f $stop; nohup python3 -I - sample $stop 0.25 /nonexistent <$root/bin/m7_foreign_watch.py >$root/out/$label.samples 2>/dev/null &" 
            sleep 1
            box workstation-a "export M10_POOL_SOURCE='cat $root/workers-workstation-b.json' XCOM_SSH_CONTROL_DIR=\$HOME/.xcom-ssh; $root/bin/m10_payload.sh $workload $n 28 $label" >"$f"
            box workstation-b "touch $stop"
            sleep 1
            box workstation-b "cat $root/out/$label.samples" >"$out/r$r.pool2.workstation-b.samples"
            box workstation-a "cat $root/out/$label/xcom.jsonl" >"$out/r$r.pool2.xcom.jsonl"
            box workstation-b "scratch-clean $root/out/$label.samples $root/out/$label.stop" >/dev/null 2>&1
            ;;
    esac
    box workstation-a "scratch-clean $root/out/$label" >/dev/null 2>&1
    [ "$arm" = one-workstation-b ] && box workstation-b "scratch-clean $root/out/$label" >/dev/null 2>&1
    echo "$(date -u +%FT%TZ) round $r $arm $(cut -c1-200 "$f")" >>"$out/rounds.log"
}

for ((r = 1; r <= rounds; r++)); do
    if [ -s "$out/r$r.done" ]; then continue; fi
    quiet=ok
    # workstation-a carries one niced foreign core all the time (idle baseline 1.10 cores in
    # bench/data/m10/gate/workstation-a.idle.json), so its limit is that plus 0.5.
    for b in workstation-a workstation-b; do
        limit=$([ "$b" = workstation-a ] && echo 1.6 || echo 0.8)
        "$here/m10_wait_quiet.sh" "$b" "${M10_QUIET_S:-300}" "$limit" >>"$out/quiet.log" 2>&1 || quiet=busy-$b
    done
    if [ "$quiet" != ok ]; then
        echo "$(date -u +%FT%TZ) round $r skipped: $quiet" | tee -a "$out/rounds.log"
        echo "skipped $quiet" >"$out/r$r.done"
        continue
    fi
    k=$(( (r - 1) % ${#arms[@]} ))
    for ((i = 0; i < ${#arms[@]}; i++)); do
        run_arm "$r" "${arms[(k + i) % ${#arms[@]}]}"
    done
    echo done >"$out/r$r.done"
done
