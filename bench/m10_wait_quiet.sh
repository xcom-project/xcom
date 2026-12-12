#!/usr/bin/env bash
# Wait until a box has no foreign work: bench/m10_wait_quiet.sh BOX [MAX_SECONDS [CORES]]
# Two 10 s windows in a row with under CORES (default 0.5) busy cores (user, nice, system, irq,
# softirq, steal ticks of /proc/stat, so niced gates count). Exit 0 when quiet,
# 69 after MAX_SECONDS (default 900) still busy: a jobsched hold does not cut a
# lease already running short, so the box can be held and still be busy.
set -uo pipefail
. "$(dirname "$0")/m10_lib.sh"
box=$1 max=${2:-900} limit=${3:-0.5}
start=$(date +%s) quiet_windows=0
# laptop-d's login shell is not bash, so the command goes in through bash -s.
busy() { ssh -o LogLevel=ERROR -o BatchMode=yes "$(ssh_target_of "$box")" bash -s <<<"awk '/^cpu /{print \$2+\$3+\$4+\$7+\$8+\$9}' /proc/stat"; }
while [ $(( $(date +%s) - start )) -lt "$max" ]; do
    a=$(busy); sleep 10; b=$(busy)
    cores=$(awk -v a="$a" -v b="$b" 'BEGIN{printf "%.2f", (b-a)/100/10}')
    echo "$box busy cores $cores"
    if awk -v c="$cores" -v l="$limit" 'BEGIN{exit !(c < l)}'; then quiet_windows=$((quiet_windows + 1)); else quiet_windows=0; fi
    [ "$quiet_windows" -ge 2 ] && { echo "$box quiet after $(( $(date +%s) - start )) s"; exit 0; }
done
# Name what kept it busy: the three cgroups (services, scopes) that used the most CPU over 5 s. A hold
# stops jobsched work only; on 2026-11-29 a user service's training queue kept workstation-a at 1.9 cores.
busiest() { ssh -o LogLevel=ERROR -o BatchMode=yes "$(ssh_target_of "$box")" bash -s <<'SH'
snap() { find /sys/fs/cgroup -name cpu.stat -path '*.s*' 2>/dev/null | while read -r f; do
    d=${f%/cpu.stat}; case $d in */user@*.service) ;; *.service|*.scope) awk -v d="${d#/sys/fs/cgroup/}" '/^usage_usec/{print d, $2}' "$f";; esac; done; }
a=$(snap); sleep 5; b=$(snap)
join <(sort <<<"$a") <(sort <<<"$b") | awk '{c=($3-$2)/5e6; if (c >= 0.1) printf "%.2f %s\n", c, $1}' | sort -rn | head -3 | tr '\n' ';'
SH
}
echo "$box still busy after $max s; busiest: $(busiest)" >&2
exit 69
