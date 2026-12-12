"""Helpers for bench/m5_cargo.sh. Each subcommand prints one result line.

  measure LABEL OUT -- CMD...     run CMD; append wall, own CPU and home's
                                  foreign CPU seconds to OUT; exit as CMD
  manifest DIR OUT                sha256 of every file under DIR/release
  compare A B EXCLUDE             same files and bytes outside EXCLUDE's list
  plant MANIFEST TARGET OUT       MANIFEST with one rlib's hash replaced by
                                  that of a copy with one byte changed
  replay RECORD TARGET N WORKER KNOWN_HOSTS OUT
                                  inside `xcom run --place remote`: N compiles
                                  from RECORD, each placed and worker-local,
                                  in alternating order; one JSON row each
  tax ROWS PROCESS_LOG FILE_LOG   the tax table, c and slope, the work-weighted
                                  tax, the phase split, service time, triggers
  arms LABEL=ROWS[,ROWS]...       median and work-weighted tax per arm
"""
import hashlib
import json
import os
import resource
import shlex
import statistics
import subprocess
import sys
import time

STRIPPED_ENV = {"CARGO_MAKEFLAGS", "RUSTC_WRAPPER", "XCOM_SOCK", "MAKEFLAGS", "MFLAGS"}


def busy_ticks():
    fields = open("/proc/stat").readline().split()[1:9]
    values = [int(f) for f in fields]
    return sum(values) - values[3] - values[4]


def measure(args):
    sep = args.index("--")
    label, out, cmd = args[0], args[1], args[sep + 1:]
    hz = os.sysconf("SC_CLK_TCK")
    t0, b0 = time.time(), busy_ticks()
    code = subprocess.call(cmd)
    wall, busy = time.time() - t0, (busy_ticks() - b0) / hz
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    own = usage.ru_utime + usage.ru_stime
    row = f"{label}\t{wall:.1f}\t{own:.1f}\t{max(0.0, busy - own):.1f}\t{code}\n"
    open(out, "a").write(row)
    print(f"{label}: wall {wall:.1f} s, own CPU {own:.1f} s, foreign CPU {max(0.0, busy - own):.1f} s, exit {code}")
    return code


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def is_build_script_output(rel):
    parts = rel.split("/")
    return len(parts) == 4 and parts[1] == "build" and parts[3] == "output"


def content_hash(path, rel):
    """sha256 of the bytes; of the sorted lines for a build script's stdout,
    whose order follows the jobs it ran in parallel (zstd-sys prints one
    `exit status` per C compile as each ends)."""
    if not is_build_script_output(rel):
        return sha256(path)
    lines = sorted(open(path, "rb").read().splitlines(keepends=True))
    return hashlib.sha256(b"".join(lines)).hexdigest()


def manifest(args):
    target, out = args
    root = os.path.join(target, "release")
    rows = []
    for dirpath, _, files in os.walk(root):
        for name in files:
            path = os.path.join(dirpath, name)
            if os.path.isfile(path) and not os.path.islink(path):
                rel = "./" + os.path.relpath(path, root)
                rows.append((content_hash(path, rel), rel))
    rows.sort(key=lambda r: r[1])
    with open(out, "w") as f:
        f.writelines(f"{h}  {p}\n" for h, p in rows)
    print(f"{len(rows)} files")


def read_manifest(path):
    return dict((line[66:].rstrip("\n"), line[:64]) for line in open(path))


def compare(args):
    a, b, exclude = args
    skip = {line.strip() for line in open(exclude) if line.startswith("./")}
    ma, mb = read_manifest(a), read_manifest(b)
    sa, sb = set(ma) - skip, set(mb) - skip
    only = sorted(sa ^ sb)
    differ = sorted(p for p in sa & sb if ma[p] != mb[p])
    for p in only[:5]:
        print(f"only in one tree: {p}", file=sys.stderr)
    for p in differ[:5]:
        print(f"differs: {p}", file=sys.stderr)
    print(f"{len(sa & sb)} files compared, {len(differ)} differ, {len(only)} in one tree only, {len(skip)} excluded")
    return 0 if not only and not differ else 1


def plant(args):
    manifest_path, target, out = args
    entries = read_manifest(manifest_path)
    victim = next(p for p in sorted(entries) if p.endswith(".rlib"))
    data = bytearray(open(os.path.join(target, "release", victim[2:]), "rb").read())
    data[64] ^= 0x5A
    entries[victim] = hashlib.sha256(bytes(data)).hexdigest()
    with open(out, "w") as f:
        f.writelines(f"{h}  {p}\n" for p, h in sorted(entries.items()))
    print(victim)


def is_compile(rec):
    a = rec["argv"]
    return "--crate-name" in a and "-vV" not in a and "--print" not in " ".join(a)


def is_placeable(rec):
    """A compile a worker may take: build scripts and binaries stay home."""
    return is_compile(rec) and option(rec["argv"], "--crate-type") in ("lib", "rlib", "proc-macro")


def sample_even(items, k):
    n = len(items)
    return [items[(2 * j + 1) * n // (2 * k)] for j in range(k)]


def with_out_dir(argv, out_dir):
    out, skip = [], False
    for a in argv:
        if skip:
            out.append(out_dir)
            skip = False
        elif a == "--out-dir":
            out.append(a)
            skip = True
        elif a.startswith("--out-dir="):
            out.append("--out-dir=" + out_dir)
        else:
            out.append(a)
    return out


def option(argv, name):
    for i, a in enumerate(argv):
        if a == name and i + 1 < len(argv):
            return argv[i + 1]
    return None


LOCAL_RUNNER = r"""
import json, os, subprocess, sys, time
job = json.load(sys.stdin)
os.makedirs(job["out"], exist_ok=True)
t0 = time.time()
code = subprocess.call(["nice", "-n", "10"] + job["argv"], cwd=job["cwd"], env=job["env"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
print(json.dumps({"wall": time.time() - t0, "exit": code}))
"""


def run_placed(rec, out_dir):
    # Cargo makes the output directory before rustc runs; rustc does not.
    os.makedirs(out_dir, exist_ok=True)
    env = {k: v for k, v in rec["env"].items() if k not in STRIPPED_ENV}
    env["XCOM_SOCK"] = os.environ["XCOM_SOCK"]
    argv = [os.environ["RUSTC_WRAPPER"]] + with_out_dir(rec["argv"], out_dir)
    t0 = time.time()
    code = subprocess.call(argv, cwd=rec["cwd"], env=env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return {"wall": time.time() - t0, "exit": code}


def run_local(rec, where):
    out_dir, ssh = where
    env = {k: v for k, v in rec["env"].items() if k not in STRIPPED_ENV}
    job = {"argv": with_out_dir(rec["argv"], out_dir), "cwd": rec["cwd"], "env": env, "out": out_dir}
    cmd = ssh + ["python3", "-I", "-c", shlex.quote(LOCAL_RUNNER)]
    done = subprocess.run(cmd, input=json.dumps(job), capture_output=True, text=True)
    if done.returncode != 0:
        return {"wall": None, "exit": done.returncode, "error": done.stderr[-300:]}
    return json.loads(done.stdout)


def replay(args):
    record, target, n, worker, known_hosts, out = args
    recs = [json.loads(line) for line in open(record)]
    sample = sample_even([r for r in recs if is_placeable(r)], int(n))
    ssh = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
           "-o", f"UserKnownHostsFile={known_hosts}", worker]
    with open(out, "w") as f:
        for i, rec in enumerate(sample):
            base = os.path.join(target, "m5-replay")
            placed_dir, local_dir = f"{base}/p{i}", f"{base}/l{i}"
            first = "placed" if i % 2 == 0 else "local"
            runs = {}
            for kind in ([first, "local" if first == "placed" else "placed"]):
                runs[kind] = (run_placed(rec, placed_dir) if kind == "placed"
                              else run_local(rec, (local_dir, ssh)))
            row = {"i": i, "crate": option(rec["argv"], "--crate-name"),
                   "kind": option(rec["argv"], "--crate-type"), "first": first,
                   "placed": runs["placed"], "local": runs["local"]}
            f.write(json.dumps(row) + "\n")
            f.flush()
            print(f"{i:2} {row['crate']:<28} {row['kind']:<10} placed {runs['placed']['wall']:.2f}"
                  f" local {runs['local']['wall'] if runs['local']['wall'] is not None else float('nan'):.2f}",
                  flush=True)


def pct(xs, q):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(q * len(xs)))] if xs else float("nan")


def fit(points):
    """Least squares (slope, intercept) of y on x."""
    n = len(points)
    mx = sum(x for x, _ in points) / n
    my = sum(y for _, y in points) / n
    sxx = sum((x - mx) ** 2 for x, _ in points)
    slope = sum((x - mx) * (y - my) for x, y in points) / sxx if sxx else 0.0
    return slope, my - slope * mx


def size_class(local):
    return "<1 s" if local < 1 else "1-5 s" if local <= 5 else ">5 s"


def tax(args):
    rows_path, process_log, file_log = args
    rows = [json.loads(line) for line in open(rows_path)]
    rows = [r for r in rows if r["placed"]["exit"] == 0 and r["local"].get("exit") == 0
            and r["local"]["wall"]]
    logs = [json.loads(line) for line in open(process_log)]
    remote = [l for l in logs if l["placement"] == "remote" and l["crate"]]
    if len(rows) < 2:
        print(f"no tax: {len(rows)} invocations ran both placed and local with exit 0")
        return 1
    tax_table(rows)
    slope, c = fit([(r["local"]["wall"], r["placed"]["wall"] - r["local"]["wall"]) for r in rows])
    print(f"fit: placed - local = {c:.3f} s + {slope:.3f} * local (n={len(rows)})")
    work_weighted(rows, c)
    phase_split(rows, remote)
    share = placed_costs(remote)
    service_times(file_log)
    triggers(c, share)


def tax_table(rows):
    print("| Class | n | Tax median | Tax p90 |")
    print("|---|---|---|---|")
    groups = [("all", lambda r: True), ("lib", lambda r: r["kind"] == "lib"),
              ("proc-macro", lambda r: r["kind"] == "proc-macro")]
    groups += [(c, (lambda c: lambda r: size_class(r["local"]["wall"]) == c)(c))
               for c in ("<1 s", "1-5 s", ">5 s")]
    for name, keep in groups:
        ratios = [r["placed"]["wall"] / r["local"]["wall"] for r in rows if keep(r)]
        if ratios:
            print(f"| {name} | {len(ratios)} | {statistics.median(ratios):.2f} | {pct(ratios, 0.9):.2f} |")
        else:
            print(f"| {name} | 0 | - | - |")


def work_weighted(rows, c):
    """Sum placed wall over sum local wall: over every row, and over the rows
    the short-process rule would place (a last run of c / 0.15 or more; the
    worker-local wall stands in for the last logged run)."""
    bar = max(c, 0.0) / 0.15
    kept = [r for r in rows if r["local"]["wall"] >= bar]
    for label, chosen in (("all rows", rows), (f"short-process rule on (local >= {bar:.2f} s)", kept)):
        local = sum(r["local"]["wall"] for r in chosen)
        placed = sum(r["placed"]["wall"] for r in chosen)
        tax = placed / local if local else float("nan")
        print(f"work-weighted tax, {label}: {tax:.3f} (n={len(chosen)}, placed {placed:.1f} s / local {local:.1f} s)")


def joined(rows, remote):
    """Each replay row with its placed process's log line. The replay runs
    one placed process at a time, so each row takes the next unused line
    of its crate in id order."""
    left = sorted(remote, key=lambda l: l["id"])
    pairs = []
    for r in sorted(rows, key=lambda r: r["i"]):
        line = next((l for l in left if l.get("crate") == r["crate"]), None)
        if line is not None:
            left.remove(line)
            pairs.append((r, line))
    return pairs


def phase_split(rows, remote):
    """Where the placed - local overhead goes, summed over the paired rows:
    start (spawn to exec), the run's excess over the worker-local run, exit to
    home (last puts, output, trip), and the rest (stub, socket, placement)."""
    pairs = [(r, l) for r, l in joined(rows, remote) if l.get("worker_run_us") is not None]
    if not pairs:
        print("phase split: no placed process logged its phases")
        return
    s = lambda f: sum(f(r, l) for r, l in pairs)
    overhead = s(lambda r, l: r["placed"]["wall"] - r["local"]["wall"])
    start = s(lambda r, l: ((l.get("start_us") or 0) + (l.get("token_wait_us") or 0)) / 1e6)
    run_excess = s(lambda r, l: l["worker_run_us"] / 1e6 - r["local"]["wall"])
    exit_home = s(lambda r, l: (l.get("exit_to_home_us") or 0) / 1e6)
    flush = s(lambda r, l: (l.get("exit_flush_us") or 0) / 1e6)
    put_s = s(lambda r, l: l.get("put_us", 0) / 1e6)
    put_mb = s(lambda r, l: l.get("put_bytes", 0) / 1e6)
    rest = overhead - start - run_excess - exit_home
    print(f"phase split over {len(pairs)} placed rows, overhead {overhead:.2f} s "
          f"(placed {s(lambda r, l: r['placed']['wall']):.2f} s, local {s(lambda r, l: r['local']['wall']):.2f} s):")
    print("| Phase | Seconds | Share of overhead |")
    print("|---|---|---|")
    for name, secs in (("start (spawn to exec, token wait included)", start),
                       ("run excess (worker run - worker-local run)", run_excess),
                       ("exit to home (of which on the worker before the exit frame: "
                        f"{flush:.2f} s)", exit_home),
                       ("rest (stub, socket, placement, stub exit)", rest)):
        print(f"| {name} | {secs:.2f} | {100 * secs / overhead if overhead else 0:.0f}% |")
    print(f"put: {put_s:.2f} s for {put_mb:.1f} MB over the paired rows")


def placed_costs(remote):
    """Prints what the placed processes cost; returns the cold-miss share in %."""
    walls = sum(l["wall_ms"] for l in remote) / 1000
    cold = sum(l.get("cold_miss_us", 0) for l in remote) / 1e6
    home_wait = sum(l.get("home_wait_us", 0) for l in remote) / 1e6
    puts = sum(l.get("put_bytes", 0) for l in remote)
    token = [l.get("token_wait_us") or 0 for l in remote]
    starts = [l["start_us"] / 1000 for l in remote if l.get("start_us") is not None]
    print(f"placed processes {len(remote)}: wall {walls:.1f} s, cold-miss wait {cold:.2f} s "
          f"({100 * cold / walls if walls else 0:.1f}% of placed wall), all home waits {home_wait:.2f} s, "
          f"put {puts / 1e6:.1f} MB, start median {pct(starts, 0.5):.1f} ms, token wait median {pct(token, 0.5) / 1000:.1f} ms")
    return 100 * cold / walls if walls else 0.0


def service_times(file_log):
    service = {}
    for line in open(file_log):
        op, us, _, _ = line.rstrip("\n").split("\t", 3)
        service.setdefault(op, []).append(int(us) / 1000)
    reads = [t for op in ("dir", "get", "stat") for t in service.get(op, [])]
    allreq = [t for ts in service.values() for t in ts]
    print(f"home service time: reads p50 {pct(reads, 0.5):.3f} ms p90 {pct(reads, 0.9):.3f} ms (n={len(reads)}); "
          f"all p50 {pct(allreq, 0.5):.3f} ms p90 {pct(allreq, 0.9):.3f} ms (n={len(allreq)})")


def triggers(c, share):
    for u in (0.61, 1.08):
        state = "ON" if c > 0.15 * u else "off"
        print(f"trigger short-process rule (c > 0.15 U, U = {u} s, bar {0.15 * u:.3f} s): {state}")
    print(f"trigger pre-lease (cold misses > 10% of placed wall): {'ON' if share > 10 else 'off'} ({share:.1f}%)")
    print("trigger ranged fetch (L > 15% of T_single): off (M0: L = 9.16 s, 4.0% of 228.6 s)")


def arms(args):
    print("| Arm | n | Tax median | Tax p90 | Work-weighted | Fit c s | Fit slope |")
    print("|---|---|---|---|---|---|---|")
    for arg in args:
        label, files = arg.split("=", 1)
        rows = [json.loads(line) for f in files.split(",") for line in open(f)]
        rows = [r for r in rows if r["placed"]["exit"] == 0 and r["local"].get("exit") == 0
                and r["local"]["wall"]]
        ratios = [r["placed"]["wall"] / r["local"]["wall"] for r in rows]
        weighted = sum(r["placed"]["wall"] for r in rows) / sum(r["local"]["wall"] for r in rows)
        slope, c = fit([(r["local"]["wall"], r["placed"]["wall"] - r["local"]["wall"]) for r in rows])
        print(f"| {label} | {len(rows)} | {statistics.median(ratios):.2f} | {pct(ratios, 0.9):.2f} "
              f"| {weighted:.3f} | {c:.3f} | {slope:.3f} |")


COMMANDS = {"measure": measure, "manifest": manifest, "compare": compare,
            "plant": plant, "replay": replay, "tax": tax, "arms": arms}


def main():
    command = COMMANDS.get(sys.argv[1] if len(sys.argv) > 1 else "")
    if command is None:
        sys.exit(__doc__)
    sys.exit(command(sys.argv[2:]) or 0)


if __name__ == "__main__":
    main()
