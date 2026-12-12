#!/usr/bin/env bash
# M9 gate B, one suite, on the quiet box (workstation-c):
#   bench/m9_gate_b_run.sh SUITE OUT_DIR
# Runs `cargo nextest run` from /work/m9/archives/SUITE.tar.zst, extracted at
# the absolute path it was built at (/work/m9/target/SUITE) with the source
# tree at /work/m9/src/SUITE, all threads, no fail-fast. Leaves in OUT_DIR:
#   SUITE.libtest.jsonl  stdout of the run (one JSON event per line)
#   SUITE.stderr         nextest's own report
#   SUITE.run.json       {"suite", "exit", "wall_s", "run_s", "toolchain"}; wall_s is the
#                        whole command, archive extraction included; run_s is the
#                        time nextest's Summary line gives for running the tests,
#                        the one-box wall time of gate B
# Feed the .jsonl and wall_s to bench/m9_gate_b.py. A failing test does not stop
# the script; the exit code is recorded. Deletes nothing.
set -uo pipefail
[ $# -eq 2 ] || { sed -n 2,3p "$0" >&2; exit 2; }
suite=$1 out=$2
m9=${M9_ROOT:-/work/m9}
export RUSTUP_TOOLCHAIN=${M9_TOOLCHAIN:-1.99.1}
export NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1
mkdir -p "$out" "$m9/run" "$m9/target/$suite" || exit 2
[ -f "$m9/archives/$suite.tar.zst" ] || { echo "no archive $m9/archives/$suite.tar.zst" >&2; exit 2; }
# nextest extracts the target directory to EXTRACT_TO/target, but tests that read
# env!("CARGO_BIN_EXE_*") have the build's path baked in: TARGET_DIR/debug/BIN.
# The link makes both names one directory (seen: 57 jobsched tests failed with
# "No such file or directory" without it).
[ -e "$m9/target/$suite/debug" ] || ln -s target/debug "$m9/target/$suite/debug"
cd "$m9/run" || exit 2
t0=$EPOCHREALTIME
cargo-nextest nextest run --archive-file "$m9/archives/$suite.tar.zst" \
    --extract-to "$m9/target/$suite" --extract-overwrite --no-fail-fast \
    --message-format libtest-json >"$out/$suite.libtest.jsonl" 2>"$out/$suite.stderr"
code=$?
t1=$EPOCHREALTIME
python3 -I - "${t0/./}" "${t1/./}" "$code" "$suite" "$RUSTUP_TOOLCHAIN" "$out/$suite.stderr" >"$out/$suite.run.json" <<'PY'
import json, re, sys
a, b, code, suite, tc, stderr = sys.argv[1:]
m = re.search(r"Summary \[\s*([0-9.]+)s\]", open(stderr, errors="replace").read())
print(json.dumps({"suite": suite, "exit": int(code), "wall_s": round((int(b) - int(a)) / 1e6, 2),
                  "run_s": float(m.group(1)) if m else None, "toolchain": tc}))
PY
cat "$out/$suite.run.json"
