#!/bin/sh
# A placed unit gets exactly home's environment (docs/spec/frames.md), so its PATH is home's: on a worker
# without /nix/store `env bash` finds no bash and the unit exits 127. Start under sh, add the
# standard directories after home's, and run the rest under bash.
[ -n "${M10_UNIT_BASH:-}" ] || { command -v bash >/dev/null 2>&1 || PATH=$PATH:/usr/local/bin:/usr/bin:/bin; M10_UNIT_BASH=1 exec bash "$0" "$@"; }
# M10, one unit of work in its own process, on any box:
#   m10_unit.sh WORKLOAD INDEX     WORKLOAD is `sweep` or `gamesim`
# Prints one line, "INDEX DIGEST", that depends on the work only. When
# $M10_TIMES names a file, appends "INDEX WALL_SECONDS" to it (one short
# write per unit, so concurrent units do not interleave).
# Env: M10_ROOT (default: the parent of this script's directory), M10_ROUNDS for the sweep kernel.
set -uo pipefail
workload=$1 index=$2
# The root is where this script lives: a placed unit runs from home's path, a box with another root
# (laptop-d: /var/tmp) runs it from its own.
root=${M10_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}
t0=$EPOCHREALTIME
case $workload in
    sweep) "$root/bin/m10_kernel" "$index" ${M10_ROUNDS:-} ;;
    gamesim) "$root/bin/m10_gamesim_unit.sh" "$index" ;;
    *) echo "m10_unit.sh: unknown workload $workload" >&2; exit 2 ;;
esac
code=$?
t1=$EPOCHREALTIME
if [ -n "${M10_TIMES:-}" ]; then
    echo "${t1/./} ${t0/./} $index" | awk '{printf "%d %.4f\n", $3, ($1 - $2) / 1e6}' >>"$M10_TIMES"
fi
exit $code
