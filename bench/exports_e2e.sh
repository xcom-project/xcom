#!/usr/bin/env bash
# What a run exports, end to end, on the home box from the repository root:
#   bench/exports_e2e.sh WORKER_IP
# Needs what bench/m3_session.sh needs: an ssh agent that logs in to the
# worker (from another box: ssh -A), and the worker's key pinned in xcom's
# known_hosts. Builds xcom, makes a git project whose library includes an
# untracked file (notes.txt) and a tracked .env, and checks that
#   (1) a placed build of it is byte-identical to a plain build, with the
#       rustc process run again at home for the reason unexported_path, and
#       the path it asked for in the log,
#   (2) with --export-untracked and --export-file .env the same build is
#       placed with no rerun, and identical,
#   (3) with --export-untracked alone the .env still sends the process home,
#       and the build is identical,
#   (4) xcom doctor --exports lists notes.txt as withheld (untracked) and
#       .env as withheld (secret-shaped), as one JSON object.
# Prints one PASS or FAIL line per check; exits 1 if any check fails.
# Each run leaves its files in a new directory under ~/xcom-bench/exports.
set -uo pipefail
# Our workers run placed processes as the agents account; xcom's default is the login user.
export XCOM_WORKER_USER=${XCOM_WORKER_USER:-agents}

[ $# -eq 1 ] || { echo "usage: $0 WORKER_IP" >&2; exit 2; }
worker=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
xcom_target=${CARGO_TARGET_DIR:-$repo/target}
target_triple=x86_64-unknown-linux-musl
failed=0

report() { # report STATUS NAME [DETAIL]
    if [ "$1" -eq 0 ]; then echo "PASS $2${3:+ ($3)}"; else echo "FAIL $2${3:+ ($3)}"; failed=1; fi
}

list_files() { (cd "$1" && find . -type f | sort); }

# Cargo keys its rustc query cache by a hash that includes the wrapper path
# (bench/m1_loopback.sh), so .rustc_info.json is compared by its outputs.
RUSTC_INFO=./.rustc_info.json

same_tree() { # same_tree A B
    local a=$1 b=$2 diffs=0 f
    diff <(list_files "$a") <(list_files "$b") >&2 || { echo "file sets differ: $a $b" >&2; return 1; }
    while IFS= read -r f; do
        if [ "$f" = "$RUSTC_INFO" ]; then
            python3 -I - "$a/$f" "$b/$f" <<'PY' || { echo "differs: $f outputs" >&2; diffs=$((diffs + 1)); }
import json, sys
def outputs(path):
    return sorted(json.dumps(v, sort_keys=True) for v in json.load(open(path))["outputs"].values())
sys.exit(0 if outputs(sys.argv[1]) == outputs(sys.argv[2]) else 1)
PY
        elif ! cmp -s "$a/$f" "$b/$f"; then
            echo "differs: $f" >&2
            diffs=$((diffs + 1))
        fi
    done < <(list_files "$a")
    [ "$diffs" -eq 0 ]
}

# The log lines of a run that ran again at home, as REASON PATH.
reruns() { # reruns LOG
    python3 -I - "$1" <<'PY'
import json, sys
for line in open(sys.argv[1]):
    row = json.loads(line)
    if row["rerun"]:
        print(row["rerun_reason"], row.get("rerun_path") or "-")
PY
}

echo "== building xcom ($target_triple)"
rustup target add "$target_triple" >/dev/null 2>&1 || true
if ! (cd "$repo" && CARGO_TARGET_DIR=$xcom_target nice -n 10 cargo build -q --release --target "$target_triple"); then
    echo "FAIL build xcom"
    exit 1
fi
xcom="$xcom_target/$target_triple/release/xcom"

mkdir -p "$HOME/xcom-bench/exports"
work=$(mktemp -d "$HOME/xcom-bench/exports/run-XXXXXX")
proj="$work/proj"
echo "== work directory $work"
# Cargo may keep its intermediate files apart from the target directory, so
# a cold build needs both gone (bench/m3_session.sh does the same).
export CARGO_TARGET_DIR="$work/target" CARGO_BUILD_BUILD_DIR="$work/build"
unset CARGO_INCREMENTAL

mkdir -p "$proj/src"
cat >"$proj/Cargo.toml" <<'EOF'
[package]
name = "probe"
version = "0.1.0"
edition = "2021"
EOF
cat >"$proj/src/lib.rs" <<'EOF'
pub const NOTE: &str = include_str!("../notes.txt");
pub const KEY: &str = include_str!("../.env");
pub fn total() -> usize {
    NOTE.len() + KEY.len()
}
EOF
echo "an untracked note" >"$proj/notes.txt"
echo "TOKEN=not-a-real-secret" >"$proj/.env"
(cd "$proj" && env -u RUSTC_WRAPPER cargo generate-lockfile --offline -q \
    && git init -q . && git add Cargo.toml Cargo.lock src/lib.rs .env)

# placed LABEL FLAG...: a cold placed build at the plain build's paths. The
# caller moves the target aside when it has looked at it.
placed() {
    local label=$1
    shift
    (cd "$proj" && "$xcom" run --workers "$worker" --place remote --log "$work/$label.jsonl" "$@" -- \
        cargo build --release --offline 2>"$work/$label.err")
}

(cd "$proj" && env -u RUSTC_WRAPPER cargo build --release --offline 2>"$work/plain.err") \
    || { cat "$work/plain.err"; report 1 "plain build"; exit 1; }
aside() { mv "$CARGO_TARGET_DIR" "$work/target.$1" && mv "$CARGO_BUILD_BUILD_DIR" "$work/build.$1"; }
# Both trees of a build equal both of the plain one.
same_builds() { same_tree "$work/target.plain" "$CARGO_TARGET_DIR" && same_tree "$work/build.plain" "$CARGO_BUILD_BUILD_DIR"; }
aside plain

echo "== (1) default: the untracked file and the .env send the process home"
placed default
code=$?
[ "$code" -ne 0 ] && tail -5 "$work/default.err"
reruns "$work/default.jsonl" >"$work/default.reruns"
cat "$work/default.reruns"
grep -q "^unexported_path .*/proj/\(notes.txt\|.env\)$" "$work/default.reruns" \
    && same_builds && [ "$code" -eq 0 ]
report $? "(1) rerun at home for unexported_path, build identical" \
    "exit $code, $(wc -l <"$work/default.reruns" | tr -d ' ') rerun(s), $(find "$CARGO_TARGET_DIR" "$CARGO_BUILD_BUILD_DIR" -type f | wc -l | tr -d ' ') files compared"
aside default

echo "== (2) --export-untracked --export-file .env: placed, no rerun"
placed named --export-untracked --export-file .env
code=$?
[ "$code" -ne 0 ] && tail -5 "$work/named.err"
remote=$(grep -c '"placement":"remote"' "$work/named.jsonl")
reruns "$work/named.jsonl" >"$work/named.reruns"
[ "$code" -eq 0 ] && [ "$remote" -ge 1 ] && [ ! -s "$work/named.reruns" ] \
    && same_builds
report $? "(2) named files are served, build identical" \
    "exit $code, $remote placed, $(wc -l <"$work/named.reruns" | tr -d ' ') rerun(s)"
aside named

echo "== (3) --export-untracked alone: the .env still sends the process home"
placed untracked --export-untracked
code=$?
[ "$code" -ne 0 ] && tail -5 "$work/untracked.err"
reruns "$work/untracked.jsonl" >"$work/untracked.reruns"
cat "$work/untracked.reruns"
grep -q "^unexported_path .*/proj/\.env$" "$work/untracked.reruns" \
    && same_builds && [ "$code" -eq 0 ]
report $? "(3) a secret-shaped file is refused even with --export-untracked" "exit $code"
aside untracked

echo "== (4) doctor --exports in the project"
(cd "$proj" && "$xcom" doctor --exports --json >"$work/doctor.json")
doctor_code=$?
python3 -I - "$work/doctor.json" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1]))
root = next(r for r in doc["roots"] if r["class"] == "read-only")
held = {w["why"]: w["examples"] for w in root["withheld"]}
ok = (".git" in root["never_served"]
      and held.get("untracked") == ["notes.txt"] and held.get("secret-shaped") == [".env"])
sys.exit(0 if ok else 1)
PY
report $(( doctor_code + $? )) "(4) doctor --exports names the withheld files" "$(head -c 300 "$work/doctor.json")"

exit $failed
