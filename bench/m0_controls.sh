#!/usr/bin/env bash
# M0 build helpers, run on a cluster box. Every build sets CARGO_TARGET_DIR and
# CARGO_BUILD_BUILD_DIR explicitly: the box config puts build-dir on /srv, which
# would hide deps/ from the target dir, and some boxes export a shared target dir.
#   m0_controls.sh plain  TARGET_DIR LOG        cold release build, no wrapper
#   m0_controls.sh record TARGET_DIR LOG JSONL  cold release build under m0_record.sh
#   m0_controls.sh manifest TARGET_DIR OUT      sha256 of every file under release/
set -eu
here=$(cd "$(dirname "$0")" && pwd)
src=$HOME/xcom-bench/workspacex

cold_build() {
  local target=$1 log=$2
  [ ! -e "$target" ] || { echo "refusing: $target exists" >&2; exit 2; }
  cd "$src"
  {
    echo "== uptime before"; uptime
    echo "== start $(date +%s.%N)"
  } >"$log"
  CARGO_TARGET_DIR=$target CARGO_BUILD_BUILD_DIR=$target \
    nice -n 10 cargo build --release >>"$log" 2>&1
  { echo "== end $(date +%s.%N)"; echo "== uptime after"; uptime; } >>"$log"
}

case "${1:-}" in
  plain) cold_build "$2" "$3" ;;
  record)
    export M0_RECORD_FILE=$4 RUSTC_WRAPPER=$here/m0_record.sh
    : >"$M0_RECORD_FILE"
    cold_build "$2" "$3" ;;
  manifest) (cd "$2/release" && find . -type f -print0 | sort -z | xargs -0 sha256sum) >"$3" ;;
  *) sed -n 2,7p "$0"; exit 2 ;;
esac
