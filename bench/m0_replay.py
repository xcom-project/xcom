"""Replay recorded rustc invocations under strace and count exported-root calls.

usage: python3 -I m0_replay.py RECORD.jsonl TARGET_DIR PROJECT_DIR SCRATCH OUT.json [COUNT]

Run after the recorded build, in the same target dir, so inputs exist.
Samples COUNT (default 30) compile invocations evenly across the recording
(record order is dependency order), rewrites --out-dir into SCRATCH so the
build tree is not touched, and runs each under
`strace -f -y -e trace=%file,readlink`. A call counts when its path lies under
the project dir, ~/.cargo (minus bin/) or the target dir, or their realpaths. Children of rustc
(cc, mold) are included, as they would be remote too.
"""
import json
import os
import posixpath
import re
import statistics
import subprocess
import sys

OPEN = {"open", "openat", "openat2", "creat"}
STAT = {"stat", "lstat", "statx", "newfstatat", "fstatat64", "stat64", "lstat64",
        "access", "faccessat", "faccessat2"}
LINK = {"readlink", "readlinkat"}
CALL = re.compile(r"^(?:\d+\s+)?(\w+)\((.*)\)\s+=\s+(-?\d+|\?)(?:\s+(E\w+))?")
FIRST_ARG = re.compile(r'^(?:(?:AT_FDCWD|\d+)(?:<([^>]*)>)?,\s*)?"((?:[^"\\]|\\.)*)"')


def is_compile(rec):
    a = rec["argv"]
    return "--crate-name" in a and "-vV" not in a and "--print" not in " ".join(a)


def sample_even(items, k):
    n = len(items)
    return [items[(2 * j + 1) * n // (2 * k)] for j in range(k)]


def rewrite_out_dir(argv, scratch):
    out = []
    skip = False
    for a in argv:
        if skip:
            skip = False
            out.append(scratch)
        elif a == "--out-dir":
            out.append(a)
            skip = True
        elif a.startswith("--out-dir="):
            out.append("--out-dir=" + scratch)
        else:
            out.append(a)
    return out


def roots(project, target):
    """Exported roots plus their realpaths (~/.cargo may be a symlink to a shared dir)."""
    home = os.path.expanduser("~")
    cargo = os.path.join(home, ".cargo")
    base = [project, cargo, target]
    rs = sorted(set(base) | {os.path.realpath(p) for p in base})
    excluded = {os.path.join(cargo, "bin"), os.path.join(os.path.realpath(cargo), "bin")}
    return rs, excluded


def on_roots(path, rs, excluded):
    if any(path == e or path.startswith(e + "/") for e in excluded):
        return False
    return any(path == r or path.startswith(r + "/") for r in rs)


def classify(name, err):
    kind = "open" if name in OPEN else "stat" if name in STAT else "readlink" if name in LINK else "other"
    return kind, err == "ENOENT"


def count_trace(trace_path, cwd, rs, excluded):
    c = {"total": 0, "open": 0, "stat": 0, "readlink": 0, "other": 0, "enoent": 0}
    for line in open(trace_path, errors="replace"):
        m = CALL.match(line)
        if not m:
            continue
        name, args, _ret, err = m.groups()
        f = FIRST_ARG.match(args)
        if not f:
            continue
        dirfd_path, p = f.groups()
        base = dirfd_path if (dirfd_path and not p.startswith("/")) else cwd
        full = posixpath.normpath(p if p.startswith("/") else posixpath.join(base, p))
        if not on_roots(full, rs, excluded):
            continue
        kind, miss = classify(name, err)
        c["total"] += 1
        c[kind] += 1
        c["enoent"] += miss
    return c


def run_one(rec, scratch, tracefile):
    env = dict(os.environ)
    env.update(rec["env"])
    argv = rewrite_out_dir(rec["argv"], scratch)
    cmd = ["strace", "-f", "-y", "-s", "512", "-e", "trace=%file,readlink",
           "-o", tracefile, "--"] + argv
    r = subprocess.run(cmd, cwd=rec["cwd"], env=env, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL)
    return r.returncode


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(round(q * (len(xs) - 1))))]


def main(a):
    record, target, project, scratch, out = a[:5]
    k = int(a[5]) if len(a) > 5 else 30
    recs = [json.loads(l) for l in open(record)]
    compiles = [r for r in recs if is_compile(r)]
    rs, excluded = roots(project, target)
    os.makedirs(scratch, exist_ok=True)
    rows = []
    for j, rec in enumerate(sample_even(compiles, k)):
        sd = os.path.join(scratch, f"r{j}")
        os.makedirs(sd, exist_ok=True)
        tf = os.path.join(scratch, f"r{j}.strace")
        rc = run_one(rec, sd, tf)
        name = rec["argv"][rec["argv"].index("--crate-name") + 1]
        c = count_trace(tf, rec["cwd"], rs, excluded)
        c.update(crate=name, rc=rc)
        rows.append(c)
        os.remove(tf)
        print(json.dumps(c), flush=True)
    summary = {"compiles_recorded": len(compiles), "invocations_recorded": len(recs),
               "sampled": len(rows), "rc_nonzero": sum(r["rc"] != 0 for r in rows)}
    for key in ("total", "open", "stat", "readlink", "other", "enoent"):
        v = [r[key] for r in rows]
        summary[key] = {"median": statistics.median(v), "p90": pct(v, 0.9), "max": max(v)}
    json.dump({"summary": summary, "rows": rows}, open(out, "w"), indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main(sys.argv[1:])
