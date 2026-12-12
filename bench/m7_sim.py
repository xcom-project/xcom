"""Predict the three M7 arms (one box, split, pool) and the ceiling.

usage: python3 -I bench/m7_sim.py [options]        predictions, for people
       python3 -I bench/m7_sim.py --json            one JSON object, for programs
       python3 -I bench/m7_sim.py --round HOME.json WORKER.json [--json]
                                                    one round's prediction from
                                                    its measured capacities
       python3 -I bench/m7_sim.py --check-round ATTEMPT_DIR [--json]
                                                    one round's one-box error
                                                    from its sampled O series
       python3 -I bench/m7_sim.py --gate ROUND_DIR [--json]
                                                    round 1's gate: the one-box
                                                    arm and both split halves
       python3 -I bench/m7_sim.py --profile-summary [--json]
                                                    what the profile holds
       python3 -I bench/m7_sim.py --map [--json]    pool against split for
                                                    the profiled builds
       python3 -I bench/m7_sim.py --self-test       runs bench/m7_ps_test.py
Every mode but --self-test reads --profile DIR (default bench/data/m7/profile).

The model is a processor-sharing event simulation, bench/m7_ps.py (design rule
5): a unit has CPU work and thread demand; a box grants min(O, slots, total
demand) threads and shares them by demand. A placed unit takes
c + (1 + slope) x its time, and the short-process rule keeps a unit under
c / 0.15 s at home. c and slope are the fit of bench/data/m7/tax-fit.json; tau,
the work-weighted tax, is only in the ceiling. This file loads the inputs and
prints; the core does no I/O.

Input per project: the profile of one cold build of the three projects
together on home, from bench/m7_profile.sh (units.jsonl, builds.jsonl): each
rustc unit's CPU seconds and demand, and each build's total CPU. A build-script
run gets the build's CPU less the rustc sum, by wall time, with demand 1.
Cargo's unit graph (bench/data/m7/NAME-unit-graph.json.gz) gives the
dependency edges and matches each unit to its profile row by package, version,
class, features and opt-level. The cargo --timings HTML of one cold build
alone on home (bench/data/workloads/NAME-timings.html.gz) gives only the
share of a unit's time before its metadata is out and the build-script runs'
wall times. The timings record one dependency per unit, so the unit graph
supplies the rest. A unit the profile lacks, or a profile row no unit takes,
is an error.

Capacity files (--round) are bench/m7_capacity.py output: {nproc, slots,
capacity, ...}. The default capacities are the probes taken before the
held-out runs (M7a): workstation-a 6.9, workstation-b 4.8.

Series files (--check-round) are bench/m7_capacity.py --series output, one
{t, O, nproc, ...} line per sample, kept by bench/m7_arms.sh as
ATTEMPT_DIR/ARM.O.home.jsonl and ARM.O.worker.jsonl. The simulator holds each
sample's O until the next one. --check-round simulates the one-box arm at the
series of that arm and compares it with the arm's measured makespan in
ATTEMPT_DIR/arms.jsonl; the round is valid when the error is within 10%.

The gate (--gate) is round 1's, from ROUND_DIR: arms.jsonl (the one-box
makespan), one.O.home.jsonl, and for each half of the split arm
split.home.json / split.worker.json (m7_together.sh's record: its projects and
makespan_s) with split.O.home.jsonl / split.O.worker.jsonl. It replays the
one-box arm on home, the split's home half on home and its worker half on the
worker alone, each at its own series, and passes when all three land within
10% of their measured times.

Split by free threads (map mode) is what a job placer does at start: builds
in order of total work, each to the box with the most capacity left, which
then loses the build's mean parallelism (work over critical path).
"""
import argparse
import gzip
import json
import os
import re
import sys
from dataclasses import dataclass, field

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)  # python3 -I leaves the script's directory off sys.path

import m7_ps as ps  # noqa: E402
from m7_ps import Unit, Workload  # noqa: E402

WORKLOAD = ["nushell", "rust-analyzer", "tracker"]
FOURTH = "nextest"
MAP_BUILDS = ["nushell", "rust-analyzer", "tracker", "nextest"]
MAP_SIZES = (1, 2, 3, 4)
TARGET_CEILING = 1.5
# A unit that sampled no runnable time still has a thread's worth of intent.
MIN_DEMAND = 0.01
PROFILE_DIR = os.path.join(BENCH, "data", "m7", "profile")


class ProfileError(Exception):
    pass


# ---------------------------------------------------------------- the graph

def read_text(path):
    opener = gzip.open if path.endswith(".gz") else open
    with opener(path, "rt", encoding="utf-8") as f:
        return f.read()


def timings_units(path):
    m = re.search(r"const UNIT_DATA = (\[.*?\n\]);", read_text(path), re.S)
    if not m:
        sys.exit(f"m7_sim: no UNIT_DATA in {path}; it must be cargo --timings HTML")
    return json.loads(m.group(1))


def timings_class(target):
    if target == "":
        return "lib"
    if target == " build-script":
        return "bs"
    if target == " build-script (run)":
        return "run"
    return "bin"


def rmeta_frac(u):
    for name, sec in u.get("sections") or []:
        if name == "frontend" and u["duration"] > 0:
            return min(1.0, sec["end"] / u["duration"])
    return 1.0


def graph_class(g):
    if g["mode"] == "run-custom-build":
        return "run"
    kinds = g["target"]["kind"]
    if kinds == ["custom-build"]:
        return "bs"
    if "bin" in kinds:
        return "bin"
    return "lib"


def pkg_name_candidates(g):
    frag = g["pkg_id"].rsplit("#", 1)[-1]
    if "@" in frag:
        return [frag.rsplit("@", 1)[0]]
    base = g["pkg_id"].split("#")[0].split("?")[0].rstrip("/").rsplit("/", 1)[-1]
    tname = g["target"]["name"]
    return [base, tname, tname.replace("_", "-")]


def pkg_version(g):
    return g["pkg_id"].rsplit("#", 1)[-1].rsplit("@", 1)[-1]


def match_graph(t_units, graph):
    """Map unit-graph index -> timings index. Duplicates of one key (a crate
    built twice, for the host at opt-level 0 and for the target) pair the
    lower opt-level with the shorter recorded time."""
    names = {(u["name"], u["version"]) for u in t_units}
    by_key = {}
    for k, u in enumerate(t_units):
        key = (u["name"], u["version"], timings_class(u["target"]), tuple(sorted(u["features"])))
        by_key.setdefault(key, []).append(k)
    g_key = {}
    for gi, g in enumerate(graph["units"]):
        ver = pkg_version(g)
        name = next((n for n in pkg_name_candidates(g) if (n, ver) in names), None)
        key = (name, ver, graph_class(g), tuple(sorted(g["features"])))
        g_key.setdefault(key, []).append(gi)
    mapping = {}
    for key, gis in g_key.items():
        tis = by_key.get(key, [])
        if len(tis) != len(gis):
            continue
        gis = sorted(gis, key=lambda i: str(graph["units"][i]["profile"]["opt_level"]))
        tis = sorted(tis, key=lambda i: t_units[i]["duration"])
        mapping.update(zip(gis, tis))
    return mapping


def is_proc_macro(g):
    return "proc-macro" in g["target"]["kind"]


def pipelined(g):
    return graph_class(g) == "lib" and not is_proc_macro(g) and g["mode"] == "build"


def graph_edges(graph, mapping):
    """(full, rmeta) dependency lists per timings index, from the unit graph."""
    full, rmeta = {}, {}
    for gi, g in enumerate(graph["units"]):
        if gi not in mapping:
            continue
        v = mapping[gi]
        for dep in g["dependencies"]:
            d = mapping.get(dep["index"])
            if d is None:
                continue
            both_libs = pipelined(g) and pipelined(graph["units"][dep["index"]])
            (rmeta if both_libs else full).setdefault(v, []).append(d)
    return full, rmeta


def recorded_edges(t_units):
    pos = {u["i"]: k for k, u in enumerate(t_units)}
    full, rmeta = {}, {}
    for k, u in enumerate(t_units):
        for v in u["unblocked_units"]:
            full.setdefault(pos[v], []).append(k)
        for v in u["unblocked_rmeta_units"]:
            rmeta.setdefault(pos[v], []).append(k)
    return full, rmeta


@dataclass
class Profile:
    """Rows of bench/m7_profile.sh: rustc records and cargo's CPU per build."""
    rustc: dict   # build name -> [records of bench/m7_record_wrapper.py]
    cargo: dict   # build name -> the record of bench/m7_record_cargo.sh

    def has(self, name):
        return name in self.rustc and name in self.cargo


def read_jsonl(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def build_name(row):
    return os.path.basename(row["target_dir"].rstrip("/"))


def load_profile(directory):
    """Group the profile files by build: the project is the name of the
    target dir, which m7_together.sh sets to TARGET_ROOT/PROJECT."""
    paths = [os.path.join(directory, f) for f in ("units.jsonl", "builds.jsonl")]
    missing = [p for p in paths if not os.path.exists(p)]
    if missing:
        raise ProfileError(f"no {', '.join(missing)}; run bench/m7_profile.sh PROFILE_DIR on the home box "
                           f"and pass --profile PROFILE_DIR")
    rustc, cargo = {}, {}
    for row in read_jsonl(paths[0]):
        # A rustc with no -C metadata is a probe a build script ran (autocfg,
        # proc-macro2, thiserror), not a cargo unit, and some fail on purpose.
        # Its CPU stays in the build script's share of the cargo record.
        if not row.get("metadata"):
            continue
        rustc.setdefault(build_name(row), []).append(row)
    for row in read_jsonl(paths[1]):
        # A build script may run cargo itself (nushell does, twice). That cargo
        # is a descendant of the build's own, so its CPU is already in the
        # outer record; keep the longest record and drop the nested ones.
        held = cargo.get(build_name(row))
        if held is None or row["wall_s"] > held["wall_s"]:
            cargo[build_name(row)] = row
    failed = [n for n, r in cargo.items() if r["exit"] != 0] + [n for n, rs in rustc.items() if any(r["exit"] for r in rs)]
    if failed:
        raise ProfileError(f"the profiled build of {', '.join(sorted(set(failed)))} failed; its CPU is not a build's")
    return Profile(rustc, cargo)


def unit_key(t_unit, opt_level):
    """The key bench/m7_record_wrapper.py writes: PKG VERSION CLASS FEATURES oOPT."""
    return (f'{t_unit["name"]} {t_unit["version"]} {timings_class(t_unit["target"])} '
            f'{",".join(sorted(t_unit["features"]))} o{opt_level}')


def profile_keys(t_units, opt_levels):
    """Timings index -> (profile key, recorded duration), for every unit cargo
    compiled with rustc. opt_levels: timings index -> opt-level of its graph unit."""
    return {ti: (unit_key(t_units[ti], opt), t_units[ti]["duration"])
            for ti, opt in opt_levels.items() if timings_class(t_units[ti]["target"]) != "run"}


def match_profile(keyed, rows):
    """Timings index -> profile row. Units and rows of one key pair by order of
    wall time (a crate built twice with one key). A unit without a row, or a
    row without a unit, is an error."""
    units_by_key, rows_by_key = {}, {}
    for ti, (key, duration) in keyed.items():
        units_by_key.setdefault(key, []).append((duration, ti))
    for row in rows:
        rows_by_key.setdefault(row["key"], []).append(row)
    problems = [f"{key}: {len(units_by_key.get(key, []))} units, {len(rows_by_key.get(key, []))} profile rows"
                for key in sorted(set(units_by_key) | set(rows_by_key))
                if len(units_by_key.get(key, [])) != len(rows_by_key.get(key, []))]
    if problems:
        raise ProfileError(f"{len(problems)} keys differ between the unit graph and the profile: "
                           + "; ".join(problems[:5]))
    matched = {}
    for key, units in units_by_key.items():
        by_time = [ti for _, ti in sorted(units)]
        matched.update(zip(by_time, sorted(rows_by_key[key], key=lambda r: r["wall_s"])))
    return matched


def build_script_cpu_s(cargo_cpu_s, rows):
    """What the cargo tree used beyond the rustc units and the wrapper's own:
    the build-script runs, and cargo itself."""
    rest = cargo_cpu_s - sum(r["cpu_s"] + r["wrapper_cpu_s"] for r in rows)
    if rest < 0:
        raise ProfileError(f"the rustc records sum to {cargo_cpu_s - rest:.1f} CPU s, over the cargo tree's "
                           f"{cargo_cpu_s:.1f}; the profile files are from different builds")
    return rest


def run_unit_cpu(rest_s, walls):
    """CPU for each build-script run: the rest shared out by the runs' wall times."""
    total = sum(walls)
    return [rest_s * w / total if total > 0 else rest_s / len(walls) for w in walls]


def timings_edges(t_units, graph):
    """(full, rmeta) dependency lists per timings index, the unit graph's where
    it matches, and the graph mapping."""
    full, rmeta = recorded_edges(t_units)
    mapping = match_graph(t_units, graph)
    g_full, g_rmeta = graph_edges(graph, mapping)
    for k in set(mapping.values()):
        full[k], rmeta[k] = g_full.get(k, []), g_rmeta.get(k, [])
    return (full, rmeta), mapping


def load_build(name, ctx):
    """The build's units with indices local to it, and a summary."""
    sources, profile = ctx.sources, ctx.profile
    t_units = timings_units(sources.timings(name))
    if not os.path.exists(sources.graph(name)):
        raise ProfileError(f"no unit graph {sources.graph(name)}; a profile row is matched to a unit through it")
    if not profile.has(name):
        raise ProfileError(f"the profile has no build named {name}; it has {', '.join(sorted(profile.cargo))}")
    graph = json.loads(read_text(sources.graph(name)))
    (full, rmeta), mapping = timings_edges(t_units, graph)
    rows = profile.rustc[name]
    opt_levels = {ti: graph["units"][gi]["profile"]["opt_level"] for gi, ti in mapping.items()}
    row_of = match_profile(profile_keys(t_units, opt_levels), rows)
    runs = [k for k, u in enumerate(t_units) if timings_class(u["target"]) == "run"]
    rest = build_script_cpu_s(profile.cargo[name]["cpu_s"], rows)
    run_cpu = dict(zip(runs, run_unit_cpu(rest, [t_units[k]["duration"] for k in runs])))
    units = []
    for k, u in enumerate(t_units):
        cls = timings_class(u["target"])
        work, demand = (run_cpu[k], 1.0) if cls == "run" else (row_of[k]["cpu_s"], max(MIN_DEMAND, row_of[k]["demand"]))
        units.append(Unit(
            build=0, name=f'{u["name"]} {u["version"]}{u["target"]}',
            work=work, demand=demand, rmeta_frac=rmeta_frac(u),
            eligible=cls == "lib", rustc=cls != "run",
            full_deps=full.get(k, []), rmeta_deps=rmeta.get(k, [])))
    return units, {"name": name, "units": len(units), "graph_matched": len(mapping),
                   "cargo_cpu_s": profile.cargo[name]["cpu_s"], "rustc_cpu_s": sum(r["cpu_s"] for r in rows)}


@dataclass
class Sources:
    timings_dir: str
    graph_dir: str
    timings_names: dict

    def timings(self, name):
        return os.path.join(self.timings_dir, self.timings_names.get(name, f"{name}-timings.html.gz"))

    def graph(self, name):
        return os.path.join(self.graph_dir, f"{name}-unit-graph.json.gz")


def load_workload(names, ctx):
    units, builds = [], []
    for b, name in enumerate(names):
        us, info = load_build(name, ctx)
        units.extend(ps.shifted(us, (b, len(units))))
        builds.append(info)
    ps.set_priorities(units)
    return Workload(units, builds)


# ---------------------------------------------------------------- the runs

@dataclass
class Context:
    sources: Sources
    params: ps.Params
    profile: Profile
    names: list = field(default_factory=lambda: list(WORKLOAD))

    def but(self, **kw):
        return Context(**{**self.__dict__, **kw})


def workload_case(names, ctx):
    return ps.Case(load_workload(names, ctx), ctx.params)


def predict(ctx):
    case = workload_case(ctx.names, ctx)
    return {"builds": case.workload.builds, **ps.predict(case, ctx.names)}


def read_capacity(path):
    """The last JSON line of bench/m7_capacity.py output."""
    lines = [l for l in open(path) if l.strip()]
    if not lines:
        sys.exit(f"m7_sim: {path} is empty; it must hold bench/m7_capacity.py output")
    c = json.loads(lines[-1])
    if c.get("nproc", 0) < 1 or c.get("capacity", 0) <= 0:
        sys.exit(f"m7_sim: {path} has no positive nproc and capacity: {lines[-1].strip()}")
    return c


def read_series(path):
    """((t, O), ...) and nproc from the lines of a bench/m7_capacity.py --series run."""
    with open(path) as f:
        rows = [json.loads(l) for l in f if l.strip()]
    if not rows:
        raise ValueError(f"{path} has no samples")
    if any(r["O"] <= 0 for r in rows):
        raise ValueError(f"{path} has a sample with O at or below 0")
    return tuple((r["t"], r["O"]) for r in rows), rows[0]["nproc"]


def arm_series(attempt, arm):
    """The home and worker series of one arm: {"home": {"nproc", "series"}, ...}, or None."""
    paths = {box: os.path.join(attempt, f"{arm}.O.{box}.jsonl") for box in ("home", "worker")}
    if not all(os.path.exists(p) for p in paths.values()):
        return None
    return {box: dict(zip(("series", "nproc"), read_series(path))) for box, path in paths.items()}


def measured_makespan(attempt, arm):
    with open(os.path.join(attempt, "arms.jsonl")) as f:
        for line in f:
            if line.strip() and json.loads(line)["arm"] == arm:
                return json.loads(line)["makespan_s"]
    raise ValueError(f"{attempt}/arms.jsonl has no {arm} arm")


def check_round(ctx, attempt):
    """The one-box arm replayed at the O series sampled during it, against its
    measured makespan. Also returns every arm's series, for the round's record."""
    series = {arm: s for arm in ("one", "split", "pool") if (s := arm_series(attempt, arm))}
    if "one" not in series:
        raise ValueError(f"{attempt} has no one.O.home.jsonl and one.O.worker.jsonl; the sampler did not run")
    one = series["one"]
    params = ps.with_capacities(ctx.params, ({"nproc": one["home"]["nproc"], "capacity": one["home"]["series"]},
                                             {"nproc": one["worker"]["nproc"], "capacity": one["worker"]["series"]}))
    case = workload_case(ctx.names, ctx.but(params=params))
    check = ps.one_box_check(ps.one_box(case), measured_makespan(attempt, "one"))
    check["worker_alone_s"] = ps.worker_alone(case)
    return {"one_box_check": check,
            "capacity_series": {arm: {box: [[t, o] for t, o in v[box]["series"]] for box in v}
                                for arm, v in series.items()}}


def at_series(params, side):
    """Params with one box's capacity and threads replaced, from (side, series, nproc)."""
    where, series, nproc = side
    home, worker = ({"nproc": params.home_nproc, "capacity": params.home_capacity},
                    {"nproc": params.worker_nproc, "capacity": params.worker_capacity})
    box = {"nproc": nproc, "capacity": series}
    return ps.with_capacities(params, (box, worker) if where == ps.HOME else (home, box))


def replay(ctx, job):
    """One arm's builds on one box, at the series sampled during it. job:
    (where, names, series file)."""
    where, names, path = job
    series, nproc = read_series(path)
    case = workload_case(names, ctx.but(params=at_series(ctx.params, (where, series, nproc))))
    return ps.one_box(case) if where == ps.HOME else ps.worker_alone(case)


def read_json(path):
    with open(path) as f:
        return json.load(f)


def gate_jobs(ctx, attempt):
    """Round 1's three replays: (label, (where, names, series file), measured s).
    The halves' projects and times are m7_together.sh's record of each side."""
    home_half = read_json(os.path.join(attempt, "split.home.json"))
    worker_half = read_json(os.path.join(attempt, "split.worker.json"))
    in_round = lambda name: os.path.join(attempt, name)
    return [
        (f'one-box arm: {", ".join(ctx.names)} on home', (ps.HOME, ctx.names, in_round("one.O.home.jsonl")),
         measured_makespan(attempt, "one")),
        (f'split, home half: {", ".join(home_half["projects"])} on home',
         (ps.HOME, home_half["projects"], in_round("split.O.home.jsonl")), home_half["makespan_s"]),
        (f'split, worker half: {", ".join(worker_half["projects"])} on the worker',
         (ps.WORKER, worker_half["projects"], in_round("split.O.worker.jsonl")), worker_half["makespan_s"])]


def gate_round(ctx, attempt):
    """Round 1's gate: replay the one-box arm and each half of the split arm."""
    return ps.gate([(label, replay(ctx, job), measured) for label, job, measured in gate_jobs(ctx, attempt)])


def profile_summary(ctx):
    """Per build: units, CPU of the cargo tree, CPU of the rustc units, and the
    share left to build-script runs (it also holds cargo's own and the wrapper's)."""
    rows = []
    for name in sorted(ctx.profile.cargo):
        rustc = ctx.profile.rustc.get(name, [])
        cargo_cpu = ctx.profile.cargo[name]["cpu_s"]
        rustc_cpu = sum(r["cpu_s"] for r in rustc)
        wrapper_cpu = sum(r["wrapper_cpu_s"] for r in rustc)
        rows.append({"build": name, "rustc_units": len(rustc), "cargo_cpu_s": cargo_cpu, "rustc_cpu_s": rustc_cpu,
                     "wrapper_cpu_s": wrapper_cpu, "build_script_runs_cpu_s": cargo_cpu - rustc_cpu - wrapper_cpu,
                     "mean_demand": (sum(r["demand"] * r["wall_s"] for r in rustc) / sum(r["wall_s"] for r in rustc)
                                     if rustc else 0.0)})
    return rows


def predict_round(ctx, capacities):
    """One round's arms from its measured capacities, before the arms run."""
    rctx = ctx.but(params=ps.with_capacities(ctx.params, capacities))
    p = rctx.params
    r = predict(rctx)
    r["capacities"] = {"home": {"nproc": p.home_nproc, "capacity": p.home_capacity},
                       "worker": {"nproc": p.worker_nproc, "capacity": p.worker_capacity}}
    return r


def map_rows(ctx):
    """Pool against two job placements for growing sets of builds."""
    rows = []
    profiled = [n for n in MAP_BUILDS if ctx.profile.has(n)]
    for size in [s for s in MAP_SIZES if s <= len(profiled)]:
        names = profiled[:size]
        case = workload_case(names, ctx)
        home_alone, workstation_b_alone = ps.one_box(case), ps.worker_alone(case)
        t_fast, fast, _ = ps.best_split(case, both_boxes=False)
        t_free, free = ps.split_by_free_threads(case)
        t_pool, placed = ps.pool(case)
        rows.append({"builds": names, "one_box_s": home_alone, "worker_alone_s": workstation_b_alone,
                     "t_one_s": min(home_alone, workstation_b_alone),
                     "split_fastest_s": t_fast, "split_fastest_on_worker": [names[b] for b in fast],
                     "split_free_s": t_free, "split_free_on_worker": [names[b] for b in free],
                     "pool_s": t_pool, "pool_placed": placed,
                     "pool_over_fastest": t_pool / t_fast, "pool_over_free": t_pool / t_free,
                     "ratio_one": t_pool / min(home_alone, workstation_b_alone)})
    return rows


def with_fourth_if_short(ctx):
    """nextest joins the workload when the three-build ceiling is under 1.5
    and the profile has it."""
    r = predict(ctx)
    if r["ceiling"] < TARGET_CEILING and FOURTH not in ctx.names and ctx.profile.has(FOURTH):
        return ctx.but(names=ctx.names + [FOURTH]), True
    return ctx, False


# ---------------------------------------------------------------- the surface

def parse_args(argv):
    a = argparse.ArgumentParser(description="Predict the M7 arms and the ceiling.")
    a.add_argument("--home-nproc", type=int, default=12, help="home's hardware threads (workstation-a: 12)")
    a.add_argument("--home-capacity", type=float, default=6.9,
                   help="O at home, thread-equivalents (bench/m7_capacity.py; workstation-a before the held-out run: 6.9)")
    a.add_argument("--worker-nproc", type=int, default=16, help="the worker's hardware threads (workstation-b: 16)")
    a.add_argument("--worker-capacity", type=float, default=4.8,
                   help="O at the worker (workstation-b before the held-out run: 4.8)")
    a.add_argument("--sigma", type=float, default=0.78, help="worker speed per thread, home = 1 (memchr probe 0.78)")
    a.add_argument("--c", type=float, default=ps.FIT_C, help="fixed cost per placed process, s; sets the short rule")
    a.add_argument("--slope", type=float, default=ps.FIT_SLOPE,
                   help="a placed process runs 1 + slope times slower: placed = c + (1 + slope) x its time")
    a.add_argument("--tax-all", type=float, default=ps.FIT_TAX_ALL,
                   help="tau of the ceiling: work-weighted tax of every eligible unit")
    a.add_argument("--tax-short-rule", type=float, default=ps.FIT_TAX_SHORT_RULE,
                   help="tau of the ceiling with the short-process rule on")
    a.add_argument("--tau", type=float, default=0.0, help="one fixed tau for the ceiling; overrides the two above")
    a.add_argument("--short-rule", choices=["auto", "on", "off"], default="off",
                   help="keep eligible processes under c/0.15 at home; auto: on when c > 0.15 U")
    a.add_argument("--unit-median", type=float, default=0.61, help="U, median unit time at home, s")
    a.add_argument("--builds", default=",".join(WORKLOAD), help="comma-separated project names")
    a.add_argument("--timings-dir", default=os.path.join(BENCH, "data", "workloads"))
    a.add_argument("--graph-dir", default=os.path.join(BENCH, "data", "m7"))
    a.add_argument("--nushell-timings", default="nushell-timings.html.gz",
                   help="file in --timings-dir for nushell (run 1 405.3 s, or nushell-run2-timings.html.gz)")
    mode = a.add_mutually_exclusive_group()
    mode.add_argument("--round", nargs=2, metavar=("HOME_CAPACITY", "WORKER_CAPACITY"),
                      help="predict one round from two files of bench/m7_capacity.py output")
    mode.add_argument("--check-round", metavar="ATTEMPT_DIR",
                      help="one round's one-box prediction error from its sampled O series")
    mode.add_argument("--gate", metavar="ROUND_DIR",
                      help="round 1's gate: the one-box arm and each split half within 10% of their measured times")
    mode.add_argument("--profile-summary", action="store_true", help="the profile's CPU by build")
    mode.add_argument("--map", action="store_true", help="pool against split for the profiled builds")
    mode.add_argument("--self-test", action="store_true")
    a.add_argument("--profile", default=PROFILE_DIR, metavar="DIR",
                   help="output of bench/m7_profile.sh (default bench/data/m7/profile)")
    a.add_argument("--json", action="store_true", help="print one JSON object")
    return a.parse_args(argv)


def params_of(args):
    return ps.Params(home_nproc=args.home_nproc, home_capacity=args.home_capacity,
                     worker_nproc=args.worker_nproc, worker_capacity=args.worker_capacity,
                     sigma=args.sigma, tax_all=args.tax_all, tax_short_rule=args.tax_short_rule, tau=args.tau,
                     c=args.c, slope=args.slope, short_rule=args.short_rule, unit_median=args.unit_median)


def report_arms(r):
    print(f'  home alone {r["one_box_s"]:7.1f} s   worker alone {r["worker_alone_s"]:7.1f} s   '
          f'T_one {r["t_one_s"]:7.1f} s')
    print(f'  split      {r["split_s"]:7.1f} s   worker builds: {", ".join(r["split_on_worker"])}')
    print(f'  pool       {r["pool_s"]:7.1f} s   {r["pool_placed"]} processes placed')
    print(f'  ratio_one {r["ratio_one"]:.3f} (gate {ps.GATE_RATIO_ONE}: {"PASS" if r["gate_pass"] else "FAIL"})   '
          f'ratio_split {r["ratio_split"]:.3f}')


def report_ceiling(r):
    t = r["terms"]
    print(f'  ceiling    {r["ceiling"]:.3f} = min(graph {t["graph"]:.3f}, eligible {t["eligible"]:.3f}, '
          f'1 + sigma/tau {t["two_boxes"]:.3f}); tau {r["tau"]:.3f}')
    print(f'  1 + worker box / home box at these capacities: {r["two_boxes_at_capacity"]:.3f}')
    print(f'  critical paths s: {", ".join(f"{x:.1f}" for x in r["critical_paths_s"])}; '
          f'eligible share {r["eligible_share"]:.3f}')


def report(result):
    r = result["run"]
    print(f'workload: {", ".join(b["name"] for b in r["builds"])}')
    for b in r["builds"]:
        print(f'  {b["name"]}: {b["units"]} units, {b["graph_matched"]} matched to the unit graph, '
              f'{b["rustc_cpu_s"]:.1f} rustc CPU s of {b["cargo_cpu_s"]:.1f} in the build')
    report_arms(r)
    report_ceiling(r)
    for o in r["split_options"]:
        print(f'    split option, worker builds {", ".join(o["on_worker"])}: {o["s"]:.1f} s')
    if result["fourth_build_added"]:
        print(f"\nThe three-build ceiling is below {TARGET_CEILING}, so {FOURTH} was added as a fourth build.")


def report_round(r):
    c = r["capacities"]
    print(f'capacities: home {c["home"]["capacity"]} of {c["home"]["nproc"]} threads, '
          f'worker {c["worker"]["capacity"]} of {c["worker"]["nproc"]}')
    report_arms(r)


def report_check(r):
    c = r["one_box_check"]
    print(f'one box at the sampled O: predicted {c["predicted_s"]:.1f} s, measured {c["measured_s"]:.1f} s, '
          f'error {c["error"]:+.1%}: {"VALID" if c["valid"] else "NOT VALID"} '
          f'(within {ps.ONE_BOX_TOLERANCE:.0%} is valid)')
    for arm, boxes in r["capacity_series"].items():
        mean = lambda xs: sum(o for _, o in xs) / len(xs)
        print(f'  {arm}: {len(boxes["home"])} samples, mean O home {mean(boxes["home"]):.2f}, '
              f'worker {mean(boxes["worker"]):.2f}')


def report_gate(result):
    for row in result["rows"]:
        print(f'{row["label"]}: predicted {row["predicted_s"]:.1f} s, measured {row["measured_s"]:.1f} s, '
              f'error {row["error"]:+.1%}: {"within" if row["valid"] else "OUTSIDE"} {ps.ONE_BOX_TOLERANCE:.0%}')
    print(f'round-1 gate: {"PASS" if result["pass"] else "FAIL"}')


def report_summary(result):
    print("| Build | rustc units | Cargo tree CPU s | rustc CPU s | Wrapper CPU s | Build-script runs and cargo CPU s "
          "| Mean demand |")
    print("|---|---|---|---|---|---|---|")
    for r in result["builds"]:
        print(f'| {r["build"]} | {r["rustc_units"]} | {r["cargo_cpu_s"]:.1f} | {r["rustc_cpu_s"]:.1f} | '
              f'{r["wrapper_cpu_s"]:.1f} | {r["build_script_runs_cpu_s"]:.1f} | {r["mean_demand"]:.2f} |')


def report_map(result):
    p = result["params"]
    print(f'Capacities: home {p["home_capacity"]} of {p["home_nproc"]} threads, worker {p["worker_capacity"]} of '
          f'{p["worker_nproc"]} at sigma {p["sigma"]}; tax {result["tax"]:.3f}.\n')
    print("| Builds | T_one s | Split, fastest s | Split, free threads s | Pool s | Pool / T_one "
          "| Pool / fastest | Pool / free threads |")
    print("|---|---|---|---|---|---|---|---|")
    on = lambda names: ", ".join(names) if names else "none"
    for r in result["rows"]:
        print(f'| {", ".join(r["builds"])} | {r["t_one_s"]:.1f} | {r["split_fastest_s"]:.1f} '
              f'(worker: {on(r["split_fastest_on_worker"])}) | {r["split_free_s"]:.1f} '
              f'(worker: {on(r["split_free_on_worker"])}) | {r["pool_s"]:.1f} | {r["ratio_one"]:.3f} | '
              f'{r["pool_over_fastest"]:.3f} | {r["pool_over_free"]:.3f} |')


def run_self_test():
    import unittest
    import m7_ps_test
    import m7_record_wrapper_test
    loader = unittest.defaultTestLoader
    suite = unittest.TestSuite([loader.loadTestsFromModule(m7_ps_test),
                                loader.loadTestsFromModule(m7_record_wrapper_test)])
    return 0 if unittest.TextTestRunner(verbosity=1).run(suite).wasSuccessful() else 1


def compute(args, ctx):
    """The mode's result, its printer, and its exit code."""
    if args.round:
        return predict_round(ctx, [read_capacity(p) for p in args.round]), report_round, 0
    if args.check_round:
        return check_round(ctx, args.check_round), report_check, 0
    if args.gate:
        result = gate_round(ctx, args.gate)
        return result, report_gate, 0 if result["pass"] else 1
    if args.profile_summary:
        return {"builds": profile_summary(ctx)}, report_summary, 0
    if args.map:
        return {"params": ctx.params.__dict__, "tax": ctx.params.tax(), "rows": map_rows(ctx)}, report_map, 0
    ctx, fourth = with_fourth_if_short(ctx)
    return {"params": ctx.params.__dict__, "run": predict(ctx), "fourth_build_added": fourth}, report, 0


def main(argv):
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        ctx = Context(Sources(args.timings_dir, args.graph_dir, {"nushell": args.nushell_timings}),
                      params_of(args), load_profile(args.profile), names=args.builds.split(","))
        result, human, code = compute(args, ctx)
    except (ProfileError, ValueError, OSError, KeyError) as e:
        sys.exit(f"m7_sim: {type(e).__name__}: {e}")
    if args.json:
        print(json.dumps(result))
    else:
        human(result)
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
