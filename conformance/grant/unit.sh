#!/usr/bin/env bash
# The grant profile's unit of work: unit.sh INDEX [SECONDS]
# Waits SECONDS (default 2) and prints "INDEX DIGEST". The line depends on
# INDEX only, so a home run and a placed run of the same units print the same
# set of lines. It reads no stdin and writes only to stdout, so xcom may place
# it when it is named with --program.
set -eu
index=$1
seconds=${2:-2}
sleep "$seconds"
printf '%s %s\n' "$index" "$(printf 'xcom-grant-unit %s' "$index" | sha256sum | cut -c1-16)"
