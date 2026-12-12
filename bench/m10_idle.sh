#!/usr/bin/env bash
# CPU a box spends with none of our work running: m10_idle.sh SECONDS
# Prints one JSON line: busy ticks (100 per CPU second) over the window and load1.
set -uo pipefail
busy() { awk '/^cpu /{print $2+$3+$4+$7+$8+$9}' /proc/stat; }
b0=$(busy); l=$(cut -d' ' -f1 /proc/loadavg); sleep "$1"; b1=$(busy)
echo "{\"idle_busy_cpu_s\":$(awk -v a="$b0" -v b="$b1" 'BEGIN{printf "%.2f", (b-a)/100}'),\"window_s\":$1,\"load1_before\":$l}"
