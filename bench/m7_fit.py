"""Fit c and slope of a placed process over the replay rows of several runs.

usage: python3 -I bench/m7_fit.py ROWS.jsonl [ROWS.jsonl ...] [--out FILE]

Rows are the `replay` output of bench/m5_tools.py (one JSON line per compile,
placed and worker-local). The fit is the one `bench/m5_cargo.sh` prints:
least squares of (placed wall - local wall) on local wall, over the rows where
both runs exited 0, here pooled over every file. The intercept is c, the
slope is slope: placed = c + (1 + slope) x local.

The fit fails when fewer than 10 rows survive, or when c or slope comes out
at or below 0; the fallback is the design owner's c 0.146, slope 0.062.
Also prints the work-weighted tax (sum placed over sum local) over every row
and over the rows the short-process rule keeps (local at or above c / 0.15),
which the ceiling uses as tau.

Prints one JSON object; --out also writes it.
"""
import json
import os
import sys

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m5_tools  # noqa: E402

MIN_ROWS = 10
FALLBACK_C, FALLBACK_SLOPE = 0.146, 0.062
SHORT_RULE_SHARE = 0.15


def usable(row):
    return row["placed"]["exit"] == 0 and row["local"].get("exit") == 0 and bool(row["local"]["wall"])


def read_rows(path):
    return [r for r in (json.loads(line) for line in open(path) if line.strip()) if usable(r)]


def work_weighted(rows):
    local = sum(r["local"]["wall"] for r in rows)
    return sum(r["placed"]["wall"] for r in rows) / local if local else float("nan")


def fit_rows(rows):
    """The result dict for the pooled rows."""
    out = {"n": len(rows), "method": "least squares of placed - local on local, bench/m5_tools.py fit"}
    if len(rows) >= 2:
        slope, c = m5_tools.fit([(r["local"]["wall"], r["placed"]["wall"] - r["local"]["wall"]) for r in rows])
    else:
        slope, c = float("nan"), float("nan")
    out["fitted"] = {"c": c, "slope": slope}
    failed = len(rows) < MIN_ROWS or not (c > 0 and slope > 0)
    out["fit_failed"] = failed
    out["c"], out["slope"] = (FALLBACK_C, FALLBACK_SLOPE) if failed else (round(c, 4), round(slope, 4))
    bar = out["c"] / SHORT_RULE_SHARE
    kept = [r for r in rows if r["local"]["wall"] >= bar]
    out["short_rule_bar_s"] = round(bar, 3)
    out["tax_all"] = round(work_weighted(rows), 3)
    out["tax_short_rule"] = round(work_weighted(kept), 3)
    out["rows_kept_by_short_rule"] = len(kept)
    return out


def main(argv):
    out_path = None
    if "--out" in argv:
        k = argv.index("--out")
        out_path = argv[k + 1]
        argv = argv[:k] + argv[k + 2:]
    if not argv:
        sys.exit(__doc__)
    result = {"sources": [os.path.basename(p) for p in argv], **fit_rows([r for p in argv for r in read_rows(p)])}
    text = json.dumps(result, indent=1)
    print(text)
    if out_path:
        with open(out_path, "w") as f:
            f.write(text + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
