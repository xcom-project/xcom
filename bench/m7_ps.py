"""Processor-sharing event simulation of cargo builds on one or two boxes.

Pure core, no I/O: bench/m7_sim.py loads the graphs and prints, and
bench/m7_ps_test.py holds the tests.

Model (design rule 5 and the Simulator bullet):
- A unit has `work`, its CPU seconds, and `demand`, its average runnable
  threads. Both come from one profiling build (bench/m7_record_wrapper.py);
  a unit ends when its CPU is spent.
- A box has `slots` (its threads; home has one fewer under `xcom run`, for the
  broker) and a capacity O, the thread-equivalents xcom's processes get there
  at their own niceness. O may be a step series (t, O) per box, read from the
  sampler of bench/m7_arms.sh.
- A box grants min(O, slots, total demand of its running units) threads and
  shares them in proportion to demand. A unit progresses at its share times
  the box's thread speed, over 1 + slope when it is placed on a worker. The
  shares change whenever a unit starts or ends, and whenever O does.
- A placed unit takes c + (1 + slope) x its time: it holds its slot for c
  seconds first, drawing no capacity, then runs. Tau, the work-weighted tax,
  is only in the ceiling.
- Placement: among the boxes with a free slot, the highest expected rate of
  the unit after it joins, d x min(1, min(O, slots) / (D + d)) x speed, over
  1 + slope for a worker (D: the box's demand, d: the unit's). Home wins a
  tie. A process waits only when no box has a free slot. The short-process
  rule keeps a unit under c / 0.15 s at home.
- A lib or rlib unit may start when a lib dependency has its metadata (the
  frontend end); every other edge waits for the whole unit. Cargo starts the
  ready unit with the most transitive dependents first.
- A bin or build-script compile is not eligible and needs a home slot. A
  build-script run is not wrapped: it takes a jobserver token and runs at home
  outside the slots. It has demand 1 and adds its thread to home's cap.
"""
import heapq
import itertools
import sys
from dataclasses import dataclass, field

SHORT_RULE_SHARE = 0.15
GATE_RATIO_ONE = 0.87
ONE_BOX_TOLERANCE = 0.10
EPS = 1e-9
# The tax fit pooled over the three nice-0 runs of M6b, n = 90
# (bench/data/m7/tax-fit.json, bench/m7_fit.py), and the work-weighted tax of
# the same rows, for the ceiling only.
FIT_C, FIT_SLOPE = 0.1551, 0.0554
FIT_TAX_ALL, FIT_TAX_SHORT_RULE = 1.134, 1.082
HOME, WORKER, POOL = "home", "worker", "pool"
UNSLOTTED = "home-unslotted"


class GraphError(Exception):
    pass


# ---------------------------------------------------------------- the graph

@dataclass
class Unit:
    build: int
    name: str
    work: float                # CPU seconds
    rmeta_frac: float = 1.0
    eligible: bool = False
    rustc: bool = True
    full_deps: list = field(default_factory=list)
    rmeta_deps: list = field(default_factory=list)
    priority: int = 0
    demand: float = 1.0        # average runnable threads

    def solo_seconds(self):
        """Time at home's speed with every demanded thread granted."""
        return self.work / self.demand


@dataclass
class Workload:
    units: list
    builds: list


def topo_order(units):
    indeg = [len(u.full_deps) + len(u.rmeta_deps) for u in units]
    dependents = [[] for _ in units]
    for v, u in enumerate(units):
        for d in u.full_deps + u.rmeta_deps:
            dependents[d].append(v)
    order = [k for k, n in enumerate(indeg) if n == 0]
    for k in order:
        for v in dependents[k]:
            indeg[v] -= 1
            if indeg[v] == 0:
                order.append(v)
    if len(order) != len(units):
        raise GraphError("the dependency graph has a cycle")
    return order


def set_priorities(units):
    """Cargo's queue order: the count of transitive dependents."""
    dependents = [[] for _ in units]
    for v, u in enumerate(units):
        for d in u.full_deps + u.rmeta_deps:
            dependents[d].append(v)
    reach = [None] * len(units)
    for start in topo_order(units)[::-1]:
        bits = 0
        for v in dependents[start]:
            bits |= reach[v] | (1 << v)
        reach[start] = bits
    for k, u in enumerate(units):
        u.priority = bin(reach[k]).count("1")


def shifted(units, place):
    build, offset = place
    return [Unit(**{**u.__dict__, "build": build,
                    "full_deps": [offset + d for d in u.full_deps],
                    "rmeta_deps": [offset + d for d in u.rmeta_deps]}) for u in units]


def subset(workload, build_ids):
    keep = [k for k, u in enumerate(workload.units) if u.build in build_ids]
    new_index = {old: new for new, old in enumerate(keep)}
    new_build = {b: n for n, b in enumerate(sorted(build_ids))}
    units = [Unit(**{**workload.units[k].__dict__, "build": new_build[workload.units[k].build],
                     "full_deps": [new_index[d] for d in workload.units[k].full_deps],
                     "rmeta_deps": [new_index[d] for d in workload.units[k].rmeta_deps]}) for k in keep]
    return Workload(units, [workload.builds[b] for b in sorted(build_ids)])


def critical_path(workload):
    finish = [0.0] * len(workload.units)
    rmeta = [0.0] * len(workload.units)
    for k in topo_order(workload.units):
        u = workload.units[k]
        start = max([finish[d] for d in u.full_deps] + [rmeta[d] for d in u.rmeta_deps] + [0.0])
        finish[k] = start + u.solo_seconds()
        rmeta[k] = start + u.solo_seconds() * u.rmeta_frac
    per_build = [0.0] * len(workload.builds)
    for k, u in enumerate(workload.units):
        per_build[u.build] = max(per_build[u.build], finish[k])
    return per_build


def eligible_share(workload):
    total = sum(u.work for u in workload.units)
    return sum(u.work for u in workload.units if u.eligible) / total


# ---------------------------------------------------------------- the boxes

def step_series(capacity):
    """A capacity as a step series ((t, O), ...) sorted by t, or None for a
    constant. The first step holds before its own time."""
    if isinstance(capacity, (int, float)):
        return None
    series = tuple(sorted((float(t), float(o)) for t, o in capacity))
    if not series or any(o <= 0 for _, o in series):
        raise GraphError("a capacity series needs at least one step and every O above 0")
    return series


@dataclass
class Load:
    """What runs on a box: total demand, and how many of its units hold no slot."""
    demand: float = 0.0
    unslotted: int = 0


@dataclass
class Box:
    slots: int
    capacity: object  # O, thread-equivalents xcom's processes get here, or a step series
    speed: float      # per-thread speed, home = 1

    def capacity_at(self, t):
        series = step_series(self.capacity)
        if series is None:
            return self.capacity
        held = series[0][1]
        for start, o in series:
            if start <= t + EPS:
                held = o
        return held

    def next_change(self, t):
        """The first time after t at which O changes; workstation-a for a constant."""
        series = step_series(self.capacity)
        later = [start for start, _ in series or () if start > t + EPS]
        return min(later) if later else float("inf")

    def grant(self, load, t=0.0):
        """Threads the box gives its running units at time t: the least of O,
        its slots (plus one per unit that holds none) and their total demand."""
        return min(self.capacity_at(t), self.slots + load.unslotted, load.demand)


@dataclass
class Params:
    home_nproc: int = 12
    home_capacity: object = 6.9   # O, or a step series ((t, O), ...)
    worker_nproc: int = 16
    worker_capacity: object = 4.8
    sigma: float = 0.78
    # A placed unit takes c + (1 + slope) x its time. The short-process
    # rule keeps a unit under c / 0.15 at home.
    c: float = FIT_C
    slope: float = FIT_SLOPE
    short_rule: str = "on"
    # The median unit time U at home, for short_rule "auto": on when c > 0.15 U.
    unit_median: float = 0.61
    # Work-weighted tax of the units rule 5 would place, for the ceiling only.
    tax_all: float = FIT_TAX_ALL
    tax_short_rule: float = FIT_TAX_SHORT_RULE
    tau: float = 0.0  # overrides the two above in the ceiling

    def short_rule_on(self):
        if self.short_rule == "auto":
            return self.c > SHORT_RULE_SHARE * self.unit_median
        return self.short_rule == "on"

    def tax(self):
        """Tau of the ceiling formula. The rate never divides by it."""
        if self.tau:
            return self.tau
        return self.tax_short_rule if self.short_rule_on() else self.tax_all

    def stays_home_as_short(self, unit):
        return self.short_rule_on() and unit.solo_seconds() < self.c / SHORT_RULE_SHARE


def plain_boxes(p):
    return {HOME: Box(p.home_nproc, p.home_capacity, 1.0),
            WORKER: Box(p.worker_nproc, p.worker_capacity, p.sigma)}


def pool_boxes(p):
    """Under `xcom run` one home thread is the broker's."""
    return {HOME: Box(p.home_nproc - 1, p.home_capacity, 1.0),
            WORKER: Box(p.worker_nproc, p.worker_capacity, p.sigma)}


def choose_box(home, workers):
    """Rule 5 for an eligible process. home: (has a free slot, expected rate
    after one more); workers: [(name, has a free slot, expected rate after one
    more, over 1 + slope)]. The box with a free slot and the highest
    rate takes it, home on a tie; None when no box has a free slot."""
    home_free, home_rate = home
    free = [(rate, name) for name, is_free, rate in workers if is_free]
    best_rate, best = max(free) if free else (0.0, None)
    if home_free and home_rate >= best_rate - EPS:
        return HOME
    return best


@dataclass
class Case:
    workload: Workload
    params: Params


@dataclass
class Arm:
    """Where each build runs (HOME, WORKER or POOL), the boxes, and cargo's
    job limit per build. shared_tokens > 0 is one jobserver for every cargo."""
    places: list
    boxes: dict
    jobs: list
    shared_tokens: int = 0


class Sim:
    def __init__(self, case, arm):
        workload, params = case.workload, case.params
        self.w, self.arm, self.p = workload, arm, params
        self.divisor = 1.0 + params.slope
        n = len(workload.units)
        self.free = {name: box.slots for name, box in arm.boxes.items()}
        self.waiting_full = [set(u.full_deps) for u in workload.units]
        self.waiting_rmeta = [set(u.rmeta_deps) for u in workload.units]
        self.dependents = [[] for _ in range(n)]
        for v, u in enumerate(workload.units):
            for d in u.full_deps:
                self.dependents[d].append((v, "full"))
            for d in u.rmeta_deps:
                self.dependents[d].append((v, "rmeta"))
        self.ready = [[] for _ in workload.builds]
        self.running_jobs = [0] * len(workload.builds)
        self.tokens = 0
        self.pending = []
        self.running = {}   # unit -> [box, progress, past_rmeta, seconds of c left]
        self.t = 0.0
        self.done = 0
        self.placed = 0
        for k in range(n):
            self.maybe_ready(k)

    def maybe_ready(self, k):
        if not self.waiting_full[k] and not self.waiting_rmeta[k]:
            self.ready[self.w.units[k].build].append(k)
            self.waiting_full[k] = None

    def rank(self, k):
        return (self.w.units[k].priority, -k)

    def run(self):
        while self.done < len(self.w.units):
            self.dispatch()
            self.assign()
            if not self.running:
                raise GraphError("nothing runs and units remain; the graph or the slots are inconsistent")
            rates = self.rates()
            dt = min(self.seconds_to_event(k, rates) for k in self.running)
            dt = min(dt, min(box.next_change(self.t) for box in self.arm.boxes.values()) - self.t)
            self.advance(dt, rates)
            self.settle()
        return self.t

    def seconds_to_event(self, k, rates):
        _box, progress, _past, startup = self.running[k]
        if startup > 0.0:
            return startup
        return max(0.0, self.milestone(k) - progress) / rates[k]

    def load(self, name, computing_only):
        """Demand on a box. A build-script run (UNSLOTTED) loads home. A placed
        process in its c seconds draws nothing, so computing_only skips it."""
        load = Load()
        for k, (box, _progress, _past, startup) in self.running.items():
            if (box == name or (box == UNSLOTTED and name == HOME)) and not (computing_only and startup > 0.0):
                load.demand += self.w.units[k].demand
                load.unslotted += box == UNSLOTTED
        return load

    def assigned(self, name):
        return sum(1 for st in self.running.values() if st[0] == name)

    def rates(self):
        """CPU seconds per second of every running unit: its share of the
        box's grant, by demand."""
        loads = {name: self.load(name, True) for name in self.arm.boxes}
        grants = {name: box.grant(loads[name], self.t) for name, box in self.arm.boxes.items()}
        out = {}
        for k, (box, _progress, _past, startup) in self.running.items():
            if startup > 0.0:
                out[k] = 0.0
                continue
            home_side = HOME if box == UNSLOTTED else box
            rate = grants[home_side] * self.w.units[k].demand / loads[home_side].demand * self.arm.boxes[home_side].speed
            out[k] = rate / self.divisor if self.is_placed(k, box) else rate
        return out

    def is_placed(self, k, box):
        return box != HOME and box != UNSLOTTED and self.arm.places[self.w.units[k].build] == POOL

    def milestone(self, k):
        u = self.w.units[k]
        past = self.running[k][2]
        return u.work if past or u.rmeta_frac >= 1.0 else u.work * u.rmeta_frac

    def advance(self, dt, rates):
        self.t += dt
        for k, st in self.running.items():
            if st[3] > 0.0:
                st[3] = max(0.0, st[3] - dt)
                st[3] = 0.0 if st[3] <= EPS else st[3]
            else:
                st[1] += rates[k] * dt

    def settle(self):
        """Handle every unit that reached its next milestone."""
        for k in sorted(self.running):
            st = self.running[k]
            if st[3] > 0.0:
                continue
            target = self.milestone(k)
            if st[1] < target - EPS * (1.0 + target):
                continue
            st[1] = target
            if target < self.w.units[k].work:
                st[2] = True
                self.release(k, "rmeta")
            else:
                self.finish(k, st[0])

    def dispatch(self):
        """Cargo starts ready units while it has jobs or tokens; they wait in
        `pending` until a box has a slot."""
        if self.arm.shared_tokens:
            while self.tokens < self.arm.shared_tokens:
                ready = [k for r in self.ready for k in r]
                if not ready:
                    return
                k = max(ready, key=self.rank)
                self.ready[self.w.units[k].build].remove(k)
                self.tokens += 1
                self.pending.append(k)
            return
        for b, ready in enumerate(self.ready):
            while ready and self.running_jobs[b] < self.arm.jobs[b]:
                k = max(ready, key=self.rank)
                ready.remove(k)
                self.running_jobs[b] += 1
                self.pending.append(k)

    def assign(self):
        waiting = []
        for k in self.pending:
            box = self.choose(self.w.units[k])
            if box is None:
                waiting.append(k)
            else:
                self.launch(k, box)
        self.pending = waiting

    def expected_rate(self, name, u):
        """The unit's CPU rate after it joins the box, counting the units
        still in their c seconds as already there. A worker's is over 1 + slope."""
        box = self.arm.boxes[name]
        load = self.load(name, False)
        load.demand += u.demand
        rate = u.demand * box.grant(load, self.t) / load.demand * box.speed
        return rate if name == HOME else rate / self.divisor

    def choose(self, u):
        place = self.arm.places[u.build]
        if place != POOL:
            return place if self.free[place] > 0 else None
        if not u.rustc:
            return UNSLOTTED
        home_free = self.free[HOME] > 0
        if not u.eligible or self.p.stays_home_as_short(u):
            return HOME if home_free else None
        workers = [(name, self.free[name] > 0, self.expected_rate(name, u))
                   for name in self.arm.boxes if name != HOME]
        return choose_box((home_free, self.expected_rate(HOME, u)), workers)

    def launch(self, k, box):
        if box != UNSLOTTED:
            self.free[box] -= 1
        placed = self.is_placed(k, box)
        self.running[k] = [box, 0.0, False, self.p.c if placed else 0.0]
        if placed:
            self.placed += 1

    def release(self, k, kind):
        for v, edge in self.dependents[k]:
            if self.waiting_full[v] is None:
                continue
            if edge == "rmeta":
                self.waiting_rmeta[v].discard(k)
            elif kind == "full":
                self.waiting_full[v].discard(k)
            self.maybe_ready(v)

    def finish(self, k, box):
        u = self.w.units[k]
        del self.running[k]
        if box != UNSLOTTED:
            self.free[box] += 1
        if self.arm.shared_tokens:
            self.tokens -= 1
        else:
            self.running_jobs[u.build] -= 1
        self.done += 1
        self.release(k, "full")


def simulate(case, arm):
    sim = Sim(case, arm)
    return sim.run(), sim.placed


# ---------------------------------------------------------------- the arms

def one_box(case):
    """The builds together on home, each cargo with its own job limit."""
    p, n = case.params, len(case.workload.builds)
    return simulate(case, Arm([HOME] * n, plain_boxes(p), [p.home_nproc] * n))[0]


def worker_alone(case):
    """The builds together on the worker alone (the T_one candidate)."""
    p, n = case.params, len(case.workload.builds)
    return simulate(case, Arm([WORKER] * n, plain_boxes(p), [p.worker_nproc] * n))[0]


def split(case, on_worker):
    p = case.params
    places = [WORKER if b in on_worker else HOME for b in range(len(case.workload.builds))]
    jobs = [p.worker_nproc if place == WORKER else p.home_nproc for place in places]
    return simulate(case, Arm(places, plain_boxes(p), jobs))[0]


def pool(case):
    n = len(case.workload.builds)
    boxes = pool_boxes(case.params)
    tokens = sum(box.slots for box in boxes.values())
    return simulate(case, Arm([POOL] * n, boxes, [tokens] * n, shared_tokens=tokens))


def best_split(case, both_boxes=True):
    """The fastest division of whole builds. both_boxes: each box gets at least
    one build, as bench/m7_arms.sh requires; otherwise one box may take all."""
    n = len(case.workload.builds)
    sizes = range(1, n) if both_boxes else range(0, n + 1)
    options = []
    for r in sizes:
        for on_worker in itertools.combinations(range(n), r):
            options.append((split(case, set(on_worker)), on_worker))
    t, on_worker = min(options)
    return t, on_worker, options


def split_by_free_threads(case):
    """A job placer at start: largest build first, each to the box with the
    most capacity left; that box loses the build's mean parallelism."""
    w, boxes = case.workload, plain_boxes(case.params)
    left = {name: box.capacity_at(0.0) for name, box in boxes.items()}
    work = [0.0] * len(w.builds)
    for u in w.units:
        work[u.build] += u.work
    cps = critical_path(w)
    on_worker = []
    for b in sorted(range(len(w.builds)), key=lambda b: -work[b]):
        box = WORKER if left[WORKER] > left[HOME] else HOME
        left[box] -= min(work[b] / cps[b], boxes[box].slots)
        if box == WORKER:
            on_worker.append(b)
    on_worker = tuple(sorted(on_worker))
    return split(case, set(on_worker)), on_worker


def ceiling(case, t_one):
    """min(T_one / max CP_i, 1 / (1 - e), 1 + sigma / tau). CP_i is at home's
    speed; tau is the work-weighted tax."""
    workload, p = case.workload, case.params
    cps = critical_path(workload)
    e = eligible_share(workload)
    tau = p.tax()
    terms = {"graph": t_one / max(cps),
             "eligible": float("inf") if e >= 1 else 1 / (1 - e),
             "two_boxes": 1 + p.sigma / tau}
    boxes = pool_boxes(p)
    worker_over_home = (boxes[WORKER].capacity_at(0.0) * boxes[WORKER].speed / tau) / boxes[HOME].capacity_at(0.0)
    return {"ceiling": min(terms.values()), "terms": terms, "critical_paths_s": cps, "tau": tau,
            "eligible_share": e, "two_boxes_at_capacity": 1 + worker_over_home}


# ---------------------------------------------------------------- per-round

def predict(case, names):
    """All arms at the capacities in case.params. T_one is the smaller of home
    alone and the worker alone, since the worker may be the faster box."""
    home_alone, workstation_b_alone = one_box(case), worker_alone(case)
    t_one = min(home_alone, workstation_b_alone)
    t_split, on_worker, options = best_split(case)
    t_pool, placed = pool(case)
    named = lambda ids: [names[b] for b in ids]
    return {
        "one_box_s": home_alone,
        "worker_alone_s": workstation_b_alone,
        "t_one_s": t_one,
        "split_s": t_split,
        "split_on_worker": named(on_worker),
        "split_options": [{"on_worker": named(w), "s": t} for t, w in options],
        "pool_s": t_pool,
        "pool_placed": placed,
        "ratio_one": t_pool / t_one,
        "ratio_split": t_pool / t_split,
        "gate_pass": t_pool / t_one <= GATE_RATIO_ONE,
        **ceiling(case, t_one),
    }


def with_capacities(params, boxes):
    """Params at one round's measured capacities. boxes is (home, worker),
    each {"nproc": N, "capacity": O}."""
    home, worker = boxes
    return Params(**{**params.__dict__, "home_nproc": home["nproc"], "home_capacity": home["capacity"],
                     "worker_nproc": worker["nproc"], "worker_capacity": worker["capacity"]})


def t_one_measured(measured_home_one_s, simulated_worker_alone_s):
    """T_one of the design: the smaller of the measured one-box run on home
    and the simulated worker alone at that round's capacity."""
    return min(measured_home_one_s, simulated_worker_alone_s)


def one_box_check(predicted_s, measured_s):
    """A round is valid when the simulator, at the capacity series sampled
    during that round's one-box arm, lands within 10% of the measured time."""
    error = predicted_s / measured_s - 1
    return {"predicted_s": predicted_s, "measured_s": measured_s, "error": error,
            "valid": abs(error) <= ONE_BOX_TOLERANCE + EPS}


def gate(replays):
    """Round 1's gate: every replay, (label, predicted s, measured s), within
    10% of its measured time."""
    rows = [{"label": label, **one_box_check(predicted, measured)} for label, predicted, measured in replays]
    return {"rows": rows, "pass": all(r["valid"] for r in rows)}
