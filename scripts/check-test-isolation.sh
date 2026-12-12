#!/bin/sh
# Runs the test suite with HOME and the XDG directories pointed at an empty
# scratch tree, and fails if anything wrote into it. xcom prunes its run
# directory to the newest 50 finished runs, so a test that runs xcom against
# the real state directory can evict a user's runs.
#
# Usage: [CHECK_ISOLATION_IGNORE="PATH ..."] scripts/check-test-isolation.sh
#        [cargo nextest run arguments]
#
# CHECK_ISOLATION_IGNORE holds space-separated paths relative to the scratch
# tree, such as "state/tool". Those paths and everything under them are not
# reported. Use it when the build environment's own tooling, not the tests,
# keeps files under HOME or an XDG directory. Any other path still fails.
set -eu

# The toolchain finds itself through HOME, so name it before HOME moves.
CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export CARGO_HOME RUSTUP_HOME

sentinel=$(mktemp -d)
trap 'rm -rf "$sentinel"' EXIT INT TERM
mkdir "$sentinel/home" "$sentinel/state" "$sentinel/cache" "$sentinel/config"

# Build under the real HOME, then run the tests under the sentinel.
cargo nextest run --workspace --no-run "$@"
status=0
env -u XCOM_STATE_DIR \
    HOME="$sentinel/home" \
    XDG_STATE_HOME="$sentinel/state" \
    XDG_CACHE_HOME="$sentinel/cache" \
    XDG_CONFIG_HOME="$sentinel/config" \
    cargo nextest run --workspace --no-fail-fast "$@" || status=$?

leaked=$(cd "$sentinel" && find home state cache config -mindepth 1 | sort)
set -f
for ignored in ${CHECK_ISOLATION_IGNORE:-}; do
    leaked=$(printf '%s\n' "$leaked" | awk -v p="${ignored%/}" \
        'NF && $0 != p && index($0, p "/") != 1')
done
set +f
if [ -n "$leaked" ]; then
    echo "FAIL: the tests wrote outside their own scratch directories:" >&2
    echo "$leaked" | head -40 >&2
    echo "$leaked" | wc -l | xargs echo "leaked paths:" >&2
    exit 1
fi
[ "$status" -eq 0 ] || { echo "FAIL: the tests failed (exit $status)" >&2; exit "$status"; }
echo "PASS: the tests wrote nothing under HOME or the XDG directories"
