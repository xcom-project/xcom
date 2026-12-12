# M10 plan: pooling independent CPU-bound processes

M10 asks the question M7 and M9 left open for the workload xcom's README would
sell it on: many flat, independent, CPU-heavy processes of seconds each, run
through `xargs -P`. M7 lost on builds (a thin-LTO link is one thread, then a
burst) and M9 lost on tests (a placed process costs 22.8 ms median; each test
is too short). A process of 2 to 4 s pays that cost once in a hundred.

Written 2026-11-15, before any box-alone gate number. What I had
seen before writing: one calibration run of each unit on workstation-a while a
build was running there (so the timings are loaded and not used for any
number below), and the source of `src/eligibility.rs` at this commit.

## Workloads

| # | Workload | Unit (one process) | Output proof |
|---|---|---|---|
| 1 | `sweep`: a fixed-iteration integer kernel (`bench/m10_kernel.rs`, static musl binary, one seed in, 64-bit hash out) | seed `i`, 450 M rounds, about 2 s alone on one workstation-a thread | `sha256` of the sorted `seed hash` lines |
| 2 | `gamesim`: `gamesim sim hello-room` of game-sim (wasm game under wasmtime, 8 bots, `--replay-twice`) | a block of 150 seeds, `--seed 150*i+1` | `sha256` of the sorted `block digest` lines; the digest hashes each seed's outcome, event count, replay verdict and final snapshot hash |

N = 144 units per run, 4 times the 36 threads of workstation-a (12), workstation-b (16) and
laptop-d (8) together. The same N for every arm, so every arm does the same work.

A private document-evaluation workspace was looked at and not used: it runs one
process over a fixture set and has no per-fixture process. game-sim' `gamesim sim`
is one process per game, and one seed takes 2 ms after a 0.45 s wasm
compile, so a one-seed process is far under a second. A block of 150 seeds
is what makes a unit of 2 s. That is a choice of mine about how to cut a
seed range, and the report says so.

## Boxes and arms

Home is workstation-a. Workers are workstation-b and laptop-d. Workstation-c is not used in the first series. A separate
machine only orchestrates over ssh. Every arm runs `seq 0 143 | xargs -P P -n1
m10_unit.sh WORKLOAD`, P being the slots of the arm's boxes.

| Arm | Boxes | P |
|---|---|---|
| one-workstation-a | workstation-a | 12 |
| one-workstation-b | workstation-b | 16 |
| one-laptop-d | laptop-d | 8 |
| pool2 | `xcom run --workers workstation-b` at workstation-a, around the same `xargs` | 28 |
| pool3 | `xcom run --workers workstation-b,laptop-d` at workstation-a | 36 |

## Gates before any arm

1. **Gate 0, can xcom place the unit at all.** `xcom run --log` around the
   sweep with `--place remote`, then count the log rows whose placement is
   `remote`. At this commit `src/eligibility.rs` returns `NotRustc` for any
   program not named `rustc`, and M9's gate A saw the same for `true`. If
   fewer than 90% of units are placed, a pool arm measures one box plus
   session cost, not pooling. It is then not run in rounds, and the report
   says what was observed.
2. **Gate 1, per-process times.** Each box alone, held, runs each workload 3
   times at its own P with every unit timed. Also 5 solo runs of one unit.
3. **Gate 2, ceiling.** List-scheduling replay of those times
   (`bench/m10_ceiling.py`, tested by `bench/m10_ceiling_test.py`) over the
   pool's slots, no placement cost, each unit taking the time it took on that
   slot's box. ceiling = pooled makespan / best one-box makespan, both
   replayed. Above 0.87 is a No-go for that workload and pool size and its
   arms are not run. The replay uses the first repeat of each box that has
   no foreign load; the other two show the spread.

## Rounds and validity (if arms run)

9 paired rounds. Each round runs every arm once, in an order rotated by one
per round. `ratio` = pool makespan / best of the three one-box makespans of
the same round (the brief's baseline); `ratio_members` uses the best of the
pool's own boxes only. Both are reported.

A round is invalid if: any arm's digest differs from the others, any arm
finished fewer than 144 units or exited non-zero, a pool arm placed fewer
than 90% of units, or foreign CPU on any box in the arm exceeded 3% of that
box's capacity over the arm (`foreign_cpu_s` in `bench/m10_payload.sh`: busy
ticks of `/proc/stat` minus the CPU of this run's own children). Idle
foreign load is measured first, for 60 s per box, and the report gives it.
Three invalid rounds in a row stop the run. laptop-d is a WSL2 VM, so load
from Windows outside the VM is invisible to this check; I cannot close that
gap and say so.

## Verdict

Same as M7: **Go** when the median ratio is 0.87 or below and the one-sided
sign test on rounds below 1.0 gives p below 0.04 (8 of 9 rounds below 1.0
gives 0.0195). The median has a 95% CI by percentile bootstrap, 10000
resamples, seed 20261115 (M7's method). **No-go** when the gate ceiling is
above 0.87, or the median ratio is 1.0 or more. Anything else is Marginal.

## Prediction, written before any gate number

- **Gate 0.** Workstation-b of 144 units are placed. I read the code and M9's log; I
  am 95% sure. Pool arms then equal one-workstation-a plus a session cost near
  0.4 s (M9: 407 ms for an `xcom run` of `true`).
- **Gate 1.** Per-process time at full load: sweep about 3.5 s on workstation-a
  (SMT: 12 threads on 6 cores, about 1.75 times the 2 s solo), 4 to 7 s on
  workstation-b, 6 to 10 s on laptop-d. gamesim units are about 20% longer than the
  sweep's on each box. The best single box is workstation-b or workstation-a within 25% of
  each other; I put 55% on workstation-a.
- **Gate 2.** Units are identical and long, so there is no tail problem and
  the ceiling follows the throughput of the boxes. pool2 ceiling 0.50 to 0.60,
  pool3 ceiling 0.42 to 0.52, both under 0.87, for both workloads. A
  workload that fails Gate 2 would surprise me; the likely cause would be
  one box far faster than the others.
- **If xcom could place the units**, I expect a ratio 0.05 to 0.15 above the
  ceiling for the sweep (placement cost 23 ms against 3 s units, about 1%,
  plus the tax M5 measured for processes over 5 s of 1.04) and the same for
  gamesim, whose units read the wasm and manifest through the FUSE mount.

## Amendments

Written 2026-11-15 after the plan's first commit (first commit), and before any arm ran.

1. **xcom could not place these units; a program rule was added first.** Gate
   0's premise failed in the code, as the plan feared: `assess` returned
   `NotRustc` for any program. The bench branch gained `xcom run --program PATH` (or `XCOM_PLACE=P1:P2`):
   an opted-in program is judged by rustc's argument, path, stdin and output
   rules, runs from home's copy through xcomfs when it lies under an exported
   root, and elsewhere must hash the same on the worker. The units are
   reached as `xargs -P N "$RUSTC_WRAPPER" PROGRAM`, the wrapper form xcom
   already had. The pool arms therefore run `xargs` around the kernel
   directly, not through `m10_unit.sh`, and the sweep's pool command is the
   plan's unchanged `seq | xargs` with one extra word.
   Gate 0 passed on 2026-11-15 13:59Z: 28 of 28 sweep processes logged
   `remote` on workstation-b, digests equal to the local run (`bench/data/m10/probe.jsonl`).
2. **Foreign load.** The plan's 3% rule stands. Workstation-a carries another
   session's chain of heavy jobs (`heavy.lock`, a calibration
   run of another project) that does not take a jobsched lease, so a hold on workstation-a does
   not clear it. The gate script waits for quiet and the report says what it
   got.
3. **Later phase, not run: workstation-c.** After the above, workstation-c joins as a
   fourth box: one-workstation-c as a baseline arm, and a 4-box pool (workstation-a,
   workstation-b, laptop-d, workstation-c) with N = 4 x 68 threads. Workstation-c is the main
   builder, so using it needs a scheduled window with CI jobs stopped. This plan fixes the arm and the rules (same rounds, same
   validity, same verdict line) and takes no number from it.
4. **Placed share and foreign load, fixed after round 1 of the sweep and
   before round 2.** (a) A pool arm places a share of its units at home by
   design, so the 90% rule above is wrong for pool rounds. A pool round is
   valid when at least 40% of its units were logged `remote`; the replay
   puts about 60% of the sweep's units on workstation-b, and under 40% means the
   worker sat idle. Round 1 placed 62%. (b) Foreign load is counted above
   each box's idle baseline, taken as 60 s of nothing from our side
   (`bench/data/m10/gate/BOX.idle.json`): workstation-a 1.10 cores, workstation-b 0.29,
   laptop-d 0.16. A run is invalid when foreign CPU above that baseline
   exceeds 3% of the box's capacity over the arm. On workstation-b the pool arm's
   foreign CPU is the box's busy ticks over the arm minus the
   `worker_run_us` of the units placed there. (c) laptop-d is not an xcom
   worker (no `bwrap`, `xcom doctor` fails), so pool3 and the laptop-d
   one-box arm do not run in rounds. laptop-d's gate times still give the
   pool3 ceiling.
5. **The 2026-11-17 window, written 2026-11-16 before any arm of it ran**.
   (a) Series: pool2 (workstation-a, workstation-b) and pool3 (+ laptop-d) at N = 144, pool4 (+ workstation-c) at
   N = 272 = 4 x 68 threads as amendment 3 fixed. If laptop-d fails `xcom workers --refresh`
   (no `bwrap` before the nightly system update), pool3 and one-laptop-d are not run and the
   4-box series becomes pool3h (workstation-a, workstation-b, workstation-c) at N = 240 = 4 x 60. If workstation-c fails, there
   is no 4-box series. (b) Pool2 and pool3 share one round (the same one-box arms), pool4 has its
   own, so a round is a group: one-box arm of every member, then each pool. (c) The one-box arms of a
   round run at the same time on their own boxes. They share no machine, and one-laptop-d alone is
   106 s (sweep) to 164 s (gamesim) at N = 144, so run one after another they would leave room for
   about 3 passes. The pool arms run one after another and never overlap anything. Odd rounds run the
   one-box phase first, even rounds the pool phase. (d) Validity is amendment 4's, per series: a
   series is judged on its members' one-box arms and its pool arm, with the foreign-CPU check
   on every member (workstation-c: its own idle baseline from its gate). (e) The rule "three invalid
   rounds in a row stop the run" is now code: a workload ends after 3 rounds in a row in which no series
   was valid (`bench/m10_window_plan.py`, tested). (f) 9 valid rounds each do not fit in 01:00 to 03:30
   with the 4-box series, so the runner always starts the group and workload with the fewest valid
   rounds that still fits before the rounds stop (20 min before the end, and 5 min before any hold
   expires), which levels the counts; a series with under 5 valid rounds is reported as not decided.
   (g) Workstation-c has no gate times: its gate (`bench/m10_gate.sh workstation-c`) runs first, under the hold,
   and a pool whose ceiling then exceeds 0.87 is not run. The ceiling of a pool with N above the
   144 gate units replays the 144 timed units over again (units are identical). (h) One jobsched hold per
   box for the whole window and `jobrunner stop` on each; the rounds begin only when all are in place.
6. **The scaling-curve window, written 2026-11-17 before any arm of it ran** (boxes and series are one table,
   `bench/m10_boxes.py`). The question was how wide the clustering goes on
   machines that are quite different: workstation-a (12 threads), workstation-b (16), workstation-c (32), laptop-d (8, WSL2,
   slower) and laptop-e (4 cores, no AVX2).
   (a) **Curve.** One box is added at a time, in a fixed order, and N is 4 times the pool's threads:

   | Series | Boxes | Threads | N |
   |---|---|---|---|
   | pool2 | workstation-a, workstation-b | 28 | 112 |
   | pool3 | + workstation-c | 60 | 240 |
   | pool4 | + laptop-d | 68 | 272 |
   | pool5 | + laptop-e | 72 | 288 |
   | pool3t | workstation-a, workstation-b, laptop-e | 32 | 128 |
   | pool2x | workstation-a, workstation-b (control for pool3t) | 28 | 128 |

   pool3 is amendment 5's pool3h and pool4 is its pool4, so their rounds compare. pool2 is at N = 112
   and not 144, and amendment 5's pool3 (workstation-a, workstation-b, laptop-d) is not in the curve.
   (b) **Slow-box contrast.** pool3t against pool2x runs in one round at one N (128), so the two share
   their one-box arms and sit minutes apart. The contrast is pool3t's makespan over pool2x's in each
   round where both are valid (median, bootstrap CI as above); below 1.0 the slow box helps. The
   ordinary ratio of each series (pool makespan over the best one-box arm of its round) is reported too.
   (c) **Arms.** As in amendment 5: every member's one-box arm runs in every round, side by side, and
   each series' pool arm runs after the others. Series with the same N share a round (a group, named g
   and N). The slow boxes dominate a round: laptop-e alone is about 200 s (sweep) to 378 s (gamesim) at N = 144.
   (d) **Order.** Sweep before gamesim, since a complete curve of one workload is worth more than two thin
   ones; within a workload the group with the fewest valid rounds goes next, in the table's order.
   Three invalid rounds in a row end a workload (amendment 5e) and now also a group: one noisy box
   invalidates every pool it is in, and valid rounds of other groups between them would hide that.
   (e) **A box that fails** is left out with its reason, and so is every series that needs it; the rest
   run. Only workstation-a and workstation-b end the run.
   (f) **Gate rule, a change to the code that matches the plan's Gate 2.** The replay uses the first
   repeat with no foreign load (at most 3% of capacity above idle). The code had taken the least loaded
   repeat. Now, when no repeat is clean, the least loaded is used and the box's gate is flagged
   `loaded`, in the report and here: workstation-a gamesim (repeat 2, 4.6%) and laptop-e gamesim (repeat 1, 3.85%).
   Gate replays of 2026-11-15 and 2026-11-17 moved by at most 0.005, except workstation-c' sweep (first clean
   repeat 14.4 s, was the third, 11.7 s): sweep pool3 at N = 240 0.573 to 0.527, sweep pool4 0.542 to 0.487.
   (g) **Time.** Rounds on 2026-11-17 took 30 to 33 s more than their slowest one-box arm plus their
   pool arm (36 rounds, two outliers of 85 and 105 s). The estimate (`m10_window_plan.py estimate`)
   uses that, and was 8 to 14% above the four measured medians. Nine valid rounds of each series do not
   fit with every solo arm in every round: from about 01:08 to 03:10 the scheduler would reach 9
   (pool2), 7 (pool3) and 6 each for pool4, pool5 and the contrast in sweep, and gamesim would not run.
   Amendment 7 replaces that. The estimates are derived.
7. **Skipped solo arms and the LAN address of laptop-e, written 2026-11-17 before any arm of the curve window
   ran** (the maintainer's ruling). (a) A box whose gate replay at the group's N is more than 2 times the best
   member's cannot be the best one-box arm, so it cannot set the ratio. Its solo arm is skipped. (b) Guard:
   round 1 and every third round after it (4, 7, ...) run every member's solo arm, and the judge asserts that
   each skipped box measured more than 2 times the best arm of that round. Rounds are counted per group and
   workload, invalid ones included. A box that fails the check ends the skipping for that group and
   workload: every later round runs every solo arm. A round that fails the check stays valid. (c) A skipped box
   still takes part in each pool arm, and the foreign-CPU check on it over the pool arm stands (amendment
   4b). Its solo arm's own check is not made in a skipping round. The round replay of the report uses
   only rounds that ran every solo arm. (d) At the gate times, the slow boxes of a sweep group are workstation-a
   in pool3, workstation-a and laptop-d in pool4, workstation-a, laptop-d and laptop-e in pool5, and laptop-e in
   pool3t+pool2x; gamesim also skips workstation-b in pools 3 to 5 (workstation-c is 3 times faster). Home's solo arm is
   skipped like the others when it is slow. (e) Estimate (derived, `m10_window_plan.py estimate`): a pool5
   sweep round falls from 457 s to 106 s and a gamesim one from 817 s to 89 s; the scheduler then reaches 9
   valid sweep rounds on every series in 122 min, and gamesim 3 (pool2), 2 (pool3), 2 (pool4), 0 and 0.
   (f) ssh from mac-laptop to laptop-e goes to its LAN address (`user@192.0.2.147`, the first address
   `scripts/xcom-cluster-source` lists, which the masters from workstation-a use): the tailnet policy opens only
   :7620 to laptop-e, not :22. Each box has an ssh target in `bench/m10_boxes.py`, which a test checks against
   the cluster source.
8. **Foreign-load floor, pool4b, a window id of its own and the hold's CPU weighting, written 2026-11-17 for
   the next window.** (a) A box's foreign CPU breaks the 3% rule (amendments 4b, 6f) only when it is also
   over 0.5 cores above idle: 3% of laptop-e is 0.12 cores and of workstation-a 0.36, which a daemon's burst
   exceeds. The floor applies to a round's judge and to the gate's clean repeat. (b) Series `pool4b`
   (workstation-a, workstation-b, workstation-c, laptop-e, N = 256) is the 4-box point for a night when laptop-d's hold does not
   come; it runs in its own group beside the others. Six groups need about 140 min of rounds to reach 9 valid
   sweep rounds each (`m10_window_plan.py estimate`); a 150-minute window leaves 130, so with every box in
   the last groups have 8. With laptop-d out, the four groups reach 9 in 122 min. (c) A window's id is the
   night and the local time minute it started; its data directory, report section and jobsched owners carry it, so
   a second run on one night does not write over the first. (d) A box that left the window is not admitted:
   its worker is in no source file and gets no master. (e) The processes a round starts on a box run under
   `cpu-scope OWNER --`, so the jobsched hold's CPU weighting protects them: the one-box arms, the pool
   arm's `xcom run` at home and each worker's sampler. Units that xcom places on a worker over ssh are not
   covered: they run under the worker's ssh session, and covering them needs xcom to start its agent under
   cpu-scope.
