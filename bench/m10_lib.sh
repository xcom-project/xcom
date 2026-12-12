#!/usr/bin/env bash
# Shared by bench/m10_round.sh and bench/m10_window.sh (source it). With M10_DRY set, box() prints the
# command it would send and sends nothing.
ssh_opts=(-o LogLevel=ERROR -o BatchMode=yes -o ConnectTimeout=15)

# ALL_BOXES, root_of, slots_of, ssh_target_of and is_essential come from the one table, bench/m10_boxes.py.
eval "$(python3 -I "$(dirname "${BASH_SOURCE[0]}")/m10_boxes.py" shell)"

# Runs "CMD..." on BOX under bash -s (laptop-d's login shell is not bash). ~/.local/bin is on the path
# because a non-interactive ssh shell on laptop-d lacks it.
box() {
    local b=$1; shift
    if [ -n "${M10_DRY:-}" ]; then echo "+ ssh $b: $*" >&2; return 0; fi
    ssh "${ssh_opts[@]}" "$(ssh_target_of "$b")" bash -s <<<"export PATH=\$HOME/.local/bin:\$PATH M10_ROOT=$(root_of "$b"); $*"
}

nap() { [ -n "${M10_DRY:-}" ] || sleep "$1"; }

# held BOX CMD: the command line to send to BOX for CMD, run as the work of that box's jobsched hold when
# M10_HOLD_PREFIX is set (bench/m10_window.sh sets it): `cpu-scope OWNER -- CMD`, which puts CMD in the
# scope that cpu-weight raises to the top. A box without cpu-scope runs CMD as it is. CMD is one
# program with its arguments; give assignments before it.
held() {
    local b=$1; shift
    [ -n "${M10_HOLD_PREFIX:-}" ] || { echo "$*"; return; }
    echo "if command -v cpu-scope >/dev/null 2>&1; then cpu-scope ${M10_HOLD_PREFIX}$b -- $*; else $*; fi"
}

# The built inputs (kernel, gamesim, game tree) are named in bench/m10_inputs.pins, one line each:
# NAME PLATFORM VERSION SHA256. bench/m10_inputs.sh writes the file, bench/m10_seed.sh reads it.
INPUTS_PINS=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/m10_inputs.pins
INPUT_NAMES=(xcom-m10-kernel xcom-m10-gamesim xcom-m10-hp-run)
input_pin() { awk -v n="$1" -v f="$2" '$1 == n { print $f }' "$INPUTS_PINS"; } # f: 2 platform, 3 version, 4 sha256

sha256_of() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
