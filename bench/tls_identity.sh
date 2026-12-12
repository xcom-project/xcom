#!/usr/bin/env bash
# Two-box TLS check, on the home box from the repository root. The home needs
# no ssh to the worker; the worker runs `xcom serve` and the two have paired
# by hand (xcom id, xcom trust add).
#   bench/tls_identity.sh tls:HOST:PORT [PROJECT]     identity
#   bench/tls_identity.sh --refused tls:HOST:PORT      the same home, unpaired
# identity: PROJECT (default XCOM_BENCH_WORKSPACEX, else ~/xcom-bench/workspacex) built
#   cold twice by plain cargo, then once through `xcom run --workers SPEC`,
#   all at the same paths. bench/identity.py compares the target trees: the
#   file sets match and each file matches in the strongest form the two plain
#   builds agree on. The log must show remote placements. One planted byte
#   must fail the comparison.
# --refused: for a home the worker has not paired. `xcom doctor` fails with the
#   fix, and a small run leaves the worker out and places nothing remotely.
# Prints one PASS or FAIL line per check; exits 1 if any fails. Each run's
# files go to a new directory under ~/xcom-bench/tls.
set -uo pipefail

refused=0
if [ "${1:-}" = --refused ]; then refused=1; shift; fi
[ $# -ge 1 ] || { sed -n 2,4p "$0" >&2; exit 2; }
spec=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
identity_tool="$repo/bench/identity.py"
xcom=${XCOM:-$repo/target/x86_64-unknown-linux-musl/release/xcom}
project=${2:-${XCOM_BENCH_WORKSPACEX:-$HOME/xcom-bench/workspacex}}
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

[ -x "$xcom" ] || { echo "FAIL no xcom binary at $xcom (set XCOM)"; exit 1; }
mkdir -p "$HOME/xcom-bench/tls"
work=$(mktemp -d "$HOME/xcom-bench/tls/run-XXXXXX")
echo "== work directory $work"
echo "== home device $("$xcom" id 2>/dev/null)"

host=${spec#tls:}
host=${host%%:*}
ssh_note=$(env -u SSH_AUTH_SOCK ssh -o BatchMode=yes -o ConnectTimeout=5 "$host" true 2>&1 | tail -1)
echo "== ssh from here to $host without an agent: ${ssh_note:-it worked}"

clean_target() { # clean_target DIR
    [ -e "$1" ] || return 0
    (cd "$project" && CARGO_TARGET_DIR=$1 CARGO_BUILD_BUILD_DIR=$1 cargo clean -q)
}

doctor() {
    "$xcom" doctor "$spec" >"$work/doctor.out" 2>&1
    local code=$?
    cat "$work/doctor.out"
    return $code
}

identity() {
    local target=$HOME/xcom-bench/target-tls-$(hostname) plain_code=0 xcom_code placed total n result same
    doctor
    report $? "xcom doctor $spec"
    echo "== identity: $project cold, two plain controls then xcom run --workers $spec"
    for n in 1 2; do
        clean_target "$target"
        (cd "$project" && CARGO_TARGET_DIR=$target CARGO_BUILD_BUILD_DIR=$target \
            nice -n 10 env -u RUSTC_WRAPPER cargo build --release -q 2>"$work/plain$n.err") || plain_code=1
        python3 -I "$identity_tool" manifest "$target" "$work/control$n.json" >/dev/null
    done
    clean_target "$target"
    (cd "$project" && CARGO_TARGET_DIR=$target CARGO_BUILD_BUILD_DIR=$target \
        "$xcom" run --workers "$spec" --log "$work/identity.jsonl" -- \
        nice -n 10 cargo build --release -q 2>"$work/xcom.err")
    xcom_code=$?
    [ "$xcom_code" -ne 0 ] && tail -20 "$work/xcom.err"
    placed=$(grep -c '"placement":"remote"' "$work/identity.jsonl")
    total=$(wc -l <"$work/identity.jsonl" | tr -d ' ')
    python3 -I "$identity_tool" manifest "$target" "$work/xcom.json" >/dev/null
    result=$(python3 -I "$identity_tool" compare "$work/control1.json" "$work/control2.json" "$work/xcom.json" 2>"$work/identity.diff")
    same=$?
    [ "$same" -ne 0 ] && head -20 "$work/identity.diff"
    [ "$plain_code" -eq 0 ] && [ "$xcom_code" -eq 0 ] && [ "$same" -eq 0 ] && [ "$placed" -ge 1 ]
    report $? "build over TLS is identical" "exit $xcom_code, $placed of $total processes placed remote, $result"
    local planted
    planted=$(python3 -I "$identity_tool" plant "$work/xcom.json" "$target" "$work/planted.json")
    ! python3 -I "$identity_tool" compare "$work/control1.json" "$work/control2.json" "$work/planted.json" >/dev/null 2>&1
    report $? "planted byte is caught" "$planted"
}

refused() {
    local ws=$work/ws code placed
    doctor
    [ $? -ne 0 ] && grep -q 'xcom trust add' "$work/doctor.out"
    report $? "xcom doctor $spec fails and names the fix"
    cp -R "$repo/tests/fixtures/ws" "$ws"
    (cd "$ws" && CARGO_TARGET_DIR=target CARGO_BUILD_BUILD_DIR=build "$xcom" run --workers "$spec" \
        --place remote --log "$work/refused.jsonl" -- cargo build --release --offline 2>"$work/refused.err")
    code=$?
    cat "$work/refused.err"
    placed=$(grep -c '"placement":"remote"' "$work/refused.jsonl")
    [ "$placed" -eq 0 ] && grep -q 'left out' "$work/refused.err" && grep -q 'xcom trust add' "$work/refused.err"
    report $? "unpaired home: worker left out, nothing placed remote, fix named" "exit $code, $placed placed remote"
}

if [ "$refused" -eq 1 ]; then refused; else identity; fi
exit $failed
