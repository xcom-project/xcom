#!/usr/bin/env bash
# M0 check. Recomputes the ceiling from the cargo timings HTML and checks that
# the recorded M0 files exist. Exits 0 when the numbers and files are there.
#   bench/m0_baseline.sh --check
set -eu
here=$(cd "$(dirname "$0")" && pwd)

[ "${1:-}" = "--check" ] || { sed -n 2,5p "$0"; exit 2; }

python3 -I "$here/m0_ceiling.py" "$here/workstation-b-cargo-timing.html" \
  --t-single 333 --t-single 228.6 |
  python3 -I -c '
import json, sys
r = json.load(sys.stdin)
print("units", r["units"], "critical_path_s", r["critical_path_s"],
      "work_over_slots_s", r["work_over_slots_s"], "ceiling", r["ceiling"])
assert r["units"] == 503, "unit count changed"
'

python3 -I "$here/m0_ceiling.py" "$here/workstation-a-cargo-timing.html" --t-single 260 |
  python3 -I -c '
import json, sys
r = json.load(sys.stdin)
print("workstation-a timings: critical_path_s", r["critical_path_s"], "ceiling", r["ceiling"])
'

missing=0
for f in data/workspacex-rustc-invocations.jsonl data/m0-replay-n.json data/m0-identity.txt; do
  if [ -s "$here/$f" ] || [ -s "$here/$f.gz" ]; then echo "ok      $f"; else echo "MISSING $f"; missing=1; fi
done
exit $missing
