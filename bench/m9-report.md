# M9 gates A and B: report

## Prediction, written before any number

Written 2026-11-15, before "go" and before any run on workstation-c. The
commit time of this file is the evidence that it came first. Test archives
were still building on workstation-b; no test duration of any suite was known.

- **Gate A.** One `xcom run --workers workstation-c -- true` costs 150 to 400 ms
  wall (centre 250 ms): ssh master check, agent start and teardown. Placing
  one rustc inside a run costs a median 50 to 90 ms wall (xcom's own
  `start_us` near 40 ms; M3's limit was 50 ms). A bare `ssh ... true` over the
  master costs 5 to 20 ms. Reading the source, `xcom run ... true` places
  nothing at all: `src/eligibility.rs` places only rustc, so `true` stays at
  home. The gate as the plan words it measures session cost, not placement.
  I therefore also measure the placed-rustc probe of `bench/m3_session.sh`.
- **Gate B.** jobsched, tracker, jobrunner and deployer fail: their tests are
  unit and CLI tests of milliseconds, and their one-box run is well under
  3 minutes. The one suite I expect to pass is game-sim (gamesim
  crates), whose tests compile and run wasm under wasmtime (the workspace
  comment says 20 s per test process unoptimised). With 10 times gate A's
  placed-rustc median (about 0.6 to 1 s) as the cut-off, I expect 60% or
  more of its test time in long tests. I put 55% on it passing B.
- **Ceiling.** Home's 12 threads at 1/1.2 speed add 10 workstation-c-equivalent
  threads to workstation-c's 32, so even a perfectly divisible suite gives a
  ceiling of 32/42 = 0.76. I expect a measured ceiling of 0.78 to 0.85 if
  game-sim has several hundred long tests, and 1.0 if a few tests
  of tens of seconds set the makespan. Verdict I expect: No-go on a
  ceiling above 0.87 for every suite, 60%.

## Setup (read from the runs, 2026-11-15)

- Archives built on workstation-b (`cargo nextest archive`, nice 10, toolchain stable
  = rustc 1.99.1, same as workstation-a), one commit per suite: jobsched b1ebb40,
  tracker 88a413b, jobrunner ada0c02, deployer 1852a73, game-sim c13d373
  (gamesim crates: protocol, relay, words, sdk, sim, swarm, harness, content,
  blocks, wordmatch). Copied to workstation-c with the source trees (no `.git`) at the
  same absolute paths, `/work/m9/{archives,src,target}`.
- The binaries link only glibc 2.42 and libgcc_s from `/nix/store`; all five
  store paths exist on workstation-c (`ls` over ssh). Same arch (x86_64).
- Gate B ran on workstation-c alone: load average 0.04 before, 32 threads, no other
  job (M7 ended 01:32Z). Gate A ran from workstation-a, 01:33 to 01:35Z, over a
  fresh ssh master to workstation-c.
- Two harness faults cost one wasted run each, then fixed in
  `bench/m9_gate_b_run.sh`: the extract directory must exist, and
  nextest extracts the target dir to `EXTRACT_TO/target` while tests that
  read `env!("CARGO_BIN_EXE_*")` have `TARGET_DIR/debug` baked in (57
  jobsched tests, many jobrunner and gamesim CLI tests failed with ENOENT), so the
  runner links `debug` to `target/debug`. The numbers below are from the
  third run, where every test of every suite passed.
- game-sim' tests call `cargo build` for wasm32 at test time through the
  baked `CARGO` path. workstation-c had no wasm32 target, so I ran
  `rustup target add wasm32-unknown-unknown` for workstation-c's `stable` (own
  account) and ran that suite with `RUSTUP_TOOLCHAIN=stable` (rustc 1.100 on
  workstation-c, not 1.99.1).

## Gate A, placement cost

200 samples each, from workstation-a (`bench/m9_gate_a.sh`, `bench/data/m9/gate_a.json`):

| Series | Median | p90 |
|---|---|---|
| `xcom run --workers workstation-c -- true`, whole run | 407.1 ms | 667.4 ms |
| one placed trivial rustc inside a run, wall per call | 22.8 ms | 29.1 ms |
| xcom's own `start_us` for those 200 placed calls (all 200 logged `remote`) | 5.1 ms | 7.0 ms |
| `ssh -O ControlPath ... workstation-c true`, floor | 18.6 ms | 32.1 ms |

`xcom run -- true` places nothing: its log holds no placed process, as
`src/eligibility.rs` predicts (only rustc is eligible). The 407 ms is
session cost. The cost of placing one process in a running session is 22.8 ms,
about one ssh round trip. Against the prediction: session cost was a little
above my range (150 to 400 ms), and the placed-process cost was well
below it (I said 50 to 90 ms; M3's 50 ms limit came from an older build).
The cut-off for "long" tests is 10 times a median: 228 ms with the
placed-process median, 4.07 s with the session median. I give both.

Finding for the arms, whatever the verdict: nextest's test processes do not
go through `RUSTC_WRAPPER`, and xcom would refuse them as `NotRustc`. A pool
arm that wraps `nextest run` would place nothing today.

## Gate B, per suite on workstation-c alone

`run_s` is nextest's own run time (extraction excluded). The share columns
use the cut-off in the heading.

| Suite | Tests | Test time | run_s | Longest | Share in tests over 228 ms | Share over 4.07 s | Passes B (needs 60% and 180 s) |
|---|---|---|---|---|---|---|---|
| jobsched | 434 | 72.3 s | 6.9 s | 6.1 s | 92.4% | 38.7% | No |
| tracker | 1708 | 361.6 s | 33.7 s | 24.6 s | 45.6% | 19.0% | No |
| jobrunner | 1393 | 809.6 s | 39.5 s | 30.2 s | 94.8% | 35.9% | No |
| deployer | 689 | 1307.3 s | 63.9 s | 62.5 s | 99.2% | 63.5% | No |
| game-sim (gamesim) | 305 | 56.0 s | 5.6 s | 5.6 s | 95.8% | 18.1% | No |

Every suite fails the one-box run of 3 minutes; the longest takes 64 s.
Per-test durations are `exec_time` from `--message-format libtest-json`
(`bench/data/m9/*.libtest.jsonl`). Test time exceeds run_s several times
over because 32 tests run at once.

## Ceiling

List-scheduling replay in event order, 12 home threads at 1.2 times the
worker's duration plus 32 workstation-c threads, no placement cost
(`bench/m9_gate_b.py`; the math is checked by `bench/m9_gate_b_test.py`,
9 tests, hand-worked cases):

| Suite | One home | One workstation-c | Pool | Ceiling (pool / best one box) |
|---|---|---|---|---|
| jobsched | 11.3 s | 6.9 s | 6.7 s | 0.963 |
| tracker | 60.5 s | 33.7 s | 31.4 s | 0.933 |
| jobrunner | 107.5 s | 51.2 s | 46.2 s | 0.903 |
| deployer | 192.6 s | 91.9 s | 84.3 s | 0.917 |
| game-sim | 10.2 s | 5.7 s | 5.7 s | 0.999 |

Every ceiling is above 0.87. Caveat on the replay: it uses durations
measured with 32 tests running together, so one-workstation-c replays longer than the
measured run_s (deployer 91.9 s against 63.9 s); event order is completion
order, not start order. Both errors lean the same way for all five suites,
and no plausible correction takes 0.90 to 0.87 or crosses the 180 s line.
The cause of the high ceilings is the same in each: one test is a large part
of the makespan (deployer's 62.5 s test is 98% of its run), and workstation-c
alone has 32 threads against home's 10 equivalent.

## Verdict

**M9 is No-go; no arms run.** No suite passes gate B (all fail the 3 minute
floor, the longest suite takes 64 s), and every ceiling is above 0.87
(0.90 to 1.00). Either reason alone ends M9 under the plan.

Against the prediction: I expected game-sim to pass B and was wrong,
because its gamesim tests run in 5.6 s on a quiet workstation-c (35 s on busy workstation-b,
which is where my belief of slow tests came from). I expected a ceiling above
0.87 and got it. The suites' tests are short and the largest ones set the
makespan, so there is no flat mass of long tests for pooling to balance.

## Left undone

- No arms (plan: none after a No-go).
- Gate A ran once; I did not check workstation-a's load during it.
