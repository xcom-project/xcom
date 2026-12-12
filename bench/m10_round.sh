#!/usr/bin/env bash
# One M10 round of a group of pool series, from mac-laptop, boxes already held:
#   bench/m10_round.sh GROUP SERIES[,SERIES] WORKLOAD OUT_DIR K [SOLO,.. [SLOW,..|-]]
# SERIES are names from bench/m10_boxes.py (pool2 .. pool5, pool3t, pool2x) that share N. The round:
#   1. waits up to $M10_QUIET_S (default 300) for every member box to be quiet (m10_wait_quiet.sh,
#      side by side); a box that stays busy skips the round, which counts as invalid;
#   2. runs the one-box arm of every member box side by side (they are different machines), and
#      each series' pool arm one after another (xcom at workstation-a, workers over the ssh masters in
#      workstation-a's ~/.xcom-ssh). Odd rounds run the one-box phase first, even rounds the pool phase,
#      and the pool order rotates by K, so no arm always runs first.
# SOLO names the boxes whose one-box arm runs (default every member); SLOW the boxes the gate calls slow,
# which the judge checks when every arm ran (plan, amendment 7). Every member still waits for quiet and
# takes part in each pool arm.
# Leaves, in OUT_DIR, for round K:
#   rK.one-BOX.json  rK.S.json  rK.S.xcom.jsonl  rK.S.WORKER.samples  rK.arms  rK.done  rounds.log
# The side-by-side one-box phase replaces the sequential order of bench/m10_rounds.sh: the boxes share
# nothing, and a slow box's one-box arm (laptop-d 106 to 164 s at N=144, laptop-e 200 to 378 s) would otherwise dominate the window.
# Env: M10_DRY (print the ssh commands, run nothing), M10_QUIET_S.
set -uo pipefail
[ $# -ge 5 ] && [ $# -le 7 ] || { sed -n 2,3p "$0" >&2; exit 2; }
group=$1 series_list=$2 workload=$3 out=$4 k=$5 solo_arg=${6:-} slow_arg=${7:--}
here=$(cd "$(dirname "$0")" && pwd)
. "$here/m10_lib.sh"
mkdir -p "$out"
IFS=, read -r -a series <<<"$series_list"

members=() n=
for s in "${series[@]}"; do
    eval "$(python3 -I "$here/m10_report.py" series "$s")"
    [ -z "$n" ] || [ "$n" = "$S_N" ] || { echo "series in one group must share N" >&2; exit 2; }
    n=$S_N
    for m in $S_MEMBERS; do case " ${members[*]:-} " in *" $m "*) ;; *) members+=("$m") ;; esac; done
done

solo=("${members[@]}")
[ -z "$solo_arg" ] || IFS=, read -r -a solo <<<"$solo_arg"
for b in "${solo[@]}"; do case " ${members[*]} " in *" $b "*) ;; *) echo "solo arm of $b: not a member of $series_list" >&2; exit 2 ;; esac; done

log() { echo "$(date -u +%FT%TZ) round $k $*" | tee -a "$out/rounds.log" >&2; }

quiet_limit() { # idle baseline of the box plus 0.5 cores (workstation-a 1.6, workstation-b 0.8 as in m10_rounds.sh)
    python3 -I - "$here/data/m10" "$1" <<'PY'
import json, sys
data, box = sys.argv[1:]
try:
    j = json.load(open(f"{data}/gate/{box}.idle.json"))
    print(round(j["idle_busy_cpu_s"] / j["window_s"] + 0.5, 2))
except OSError:
    print(0.8)
PY
}

wait_all_quiet() {
    local b pids=() busy=
    for b in "${members[@]}"; do
        if [ -n "${M10_DRY:-}" ]; then echo "+ m10_wait_quiet.sh $b ${M10_QUIET_S:-300} $(quiet_limit "$b")" >&2; continue; fi
        "$here/m10_wait_quiet.sh" "$b" "${M10_QUIET_S:-300}" "$(quiet_limit "$b")" >>"$out/quiet.log" 2>&1 &
        pids+=("$b:$!")
    done
    for p in ${pids[@]+"${pids[@]}"}; do wait "${p#*:}" || busy="busy-${p%%:*}"; done
    echo "$busy"
}

label() { echo "w-$group-$workload-r$k-$1"; }

singles_phase() {
    local b pids=()
    for b in "${solo[@]}"; do
        ( box "$b" "$(held "$b" "$(root_of "$b")/bin/m10_payload.sh $workload $n $(slots_of "$b") $(label "one-$b")")" >"$out/r$k.one-$b.json" ) &
        pids+=($!)
    done
    for p in ${pids[@]+"${pids[@]}"}; do wait "$p"; done
    for b in "${solo[@]}"; do
        box "$b" "scratch-clean $(root_of "$b")/out/$(label "one-$b")" >/dev/null 2>&1
    done
    log "one-box arms: $(for b in "${solo[@]}"; do cut -c1-90 "$out/r$k.one-$b.json" | tr -d '\n'; echo -n ' | '; done)"
}

pool_arm() { # pool_arm SERIES
    local s=$1 w stop root=/work/xcom-m10 lab f
    lab=$(label "$s"); f=$out/r$k.$s.json
    eval "$(python3 -I "$here/m10_report.py" series "$s")"
    for w in $S_WORKERS; do
        stop=$(root_of "$w")/out/$lab.stop
        box "$w" "rm -f $stop; nohup bash -c '$(held "$w" "python3 -I - sample $stop 0.25 /nonexistent")' <$(root_of "$w")/bin/m7_foreign_watch.py >$(root_of "$w")/out/$lab.samples 2>/dev/null &"
    done
    nap 1
    box workstation-a "export M10_POOL_SOURCE='cat $root/workers-$s.json' XCOM_SSH_CONTROL_DIR=\$HOME/.xcom-ssh; $(held workstation-a "$root/bin/m10_payload.sh $workload $S_N $S_P $lab")" >"$f"
    for w in $S_WORKERS; do box "$w" "touch $(root_of "$w")/out/$lab.stop"; done
    nap 1
    for w in $S_WORKERS; do
        box "$w" "cat $(root_of "$w")/out/$lab.samples" >"$out/r$k.$s.$w.samples"
        box "$w" "scratch-clean $(root_of "$w")/out/$lab.samples $(root_of "$w")/out/$lab.stop" >/dev/null 2>&1
    done
    box workstation-a "cat $root/out/$lab/xcom.jsonl" >"$out/r$k.$s.xcom.jsonl"
    box workstation-a "scratch-clean $root/out/$lab" >/dev/null 2>&1
    log "$s $(cut -c1-120 "$f" | tr -d '\n')"
}

pools_phase() {
    local i
    for ((i = 0; i < ${#series[@]}; i++)); do pool_arm "${series[(k + i) % ${#series[@]}]}"; done
}

python3 -I - "$out/r$k.arms" "${solo[*]}" "${slow_arg//,/ }" <<'PY'
import json, sys
path, solo, slow = sys.argv[1:]
json.dump({"solo": solo.split(), "slow": [] if slow == "-" else slow.split()}, open(path, "w"))
PY
busy=$(wait_all_quiet)
if [ -n "$busy" ]; then
    log "skipped: $busy"
    echo "skipped $busy" >"$out/r$k.done"
    exit 0
fi
if [ $((k % 2)) -eq 1 ]; then singles_phase; nap 5; pools_phase; else pools_phase; nap 5; singles_phase; fi
echo done >"$out/r$k.done"
