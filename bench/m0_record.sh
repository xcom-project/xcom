#!/usr/bin/env bash
# RUSTC_WRAPPER recorder. Cargo calls it as `m0_record.sh RUSTC ARGS...`.
# Appends one JSON line per invocation to $M0_RECORD_FILE (argv, cwd, the env
# cargo sets), then execs rustc, so the build is unchanged.
#   M0_RECORD_FILE=$PWD/rec.jsonl RUSTC_WRAPPER=$PWD/m0_record.sh cargo build --release
set -u
: "${M0_RECORD_FILE:?set M0_RECORD_FILE to the JSONL path}"

line=$(python3 -I -c '
import json, os, re, sys, time
keep = re.compile(r"^(CARGO|OUT_DIR$|RUSTFLAGS$|RUSTC|RUSTDOC|DEP_|TARGET$|HOST$|PROFILE$|OPT_LEVEL$|DEBUG$|NUM_JOBS$|LD_LIBRARY_PATH$|PATH$)")
env = {k: v for k, v in os.environ.items() if keep.match(k)}
print(json.dumps({"t": time.time(), "pid": os.getppid(), "cwd": os.getcwd(),
                  "argv": sys.argv[1:], "env": env}, separators=(",", ":")))
' "$@")

# flock keeps lines whole when many rustc start at once (lines exceed PIPE_BUF).
printf '%s\n' "$line" | flock "$M0_RECORD_FILE.lock" tee -a "$M0_RECORD_FILE" >/dev/null

exec "$@"
