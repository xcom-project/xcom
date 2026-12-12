# M9 plan: pooling test binaries

M9 answers open question 7 of the design: does pooling pay for many flat,
independent processes that one job cannot divide? The test workload is
`cargo nextest run`. M7 settled builds (pool lost to a split, 1.214), so M9
times only test execution. Every arm uses binaries that are already built.

This rerun was requested on 2026-11-15, with workstation-c onboarded as an xcom
worker and reserved through a job scheduler.

## Why it could pay where builds did not

Builds lost because a thin-LTO link is a short, wide burst, and placing a
whole process cannot follow it. nextest runs one process per test. Each
process is flat and independent, so whole-process placement is the natural
unit. The risk moves elsewhere: xcom's fixed cost per placed process
(agent spawn, FUSE opens of the test binary and fixtures, about 21 home
round trips at 0.36 ms) is paid once per test. Many tests run for a few
milliseconds.

## Gates before any arm runs

Each gate is cheap and can end M9 with a No-go and a number.

| Gate | Measures | Where | Passes when |
|---|---|---|---|
| A, placement cost | Median and p90 wall time of `xcom run` placing `true` on workstation-c, 200 times | home, with workstation-c as the worker | Measured; it is the input to B |
| B, workload ceiling | For each candidate suite: the test count, each test's wall time on a quiet box (`--message-format libtest-json`), and the share of total test time held by tests longer than 10× A's median | workstation-c, alone and quiet | A suite has at least 60% of its test time in such tests, and a one-box run of 3 min or more |

B also gives a ceiling: the best pooled makespan if placement were free,
from a list-scheduling replay of the measured durations over home and
workstation-c threads. If the ceiling against the best one box is above 0.87 (M7's
Go line), the arms cannot reach Go. M9 then reports a No-go with the
ceiling and runs no arms.

Candidate suites are cluster repos that build on Linux x86_64 and whose tests
need no network, display or fixed ports: jobsched, tracker, jobrunner, deployer,
game-sim (gamesim crates only). The first pick is the suite with the
most test time in long tests.

## Arms

Each round runs every arm once, in rotated order, on the chosen suite at
one commit, with binaries archived once (`cargo nextest archive`) and
extracted at the same absolute path on every box.

| Arm | What runs |
|---|---|
| one-home | `nextest run` on home alone |
| one-workstation-c | `nextest run` on workstation-c alone (the best one box may be workstation-c: 32 threads to workstation-a's 12) |
| shard | `--partition count:1/2` on home and `2/2` on workstation-c, makespan is the later end. This is nextest's own way to split a run across machines, and it is the job-split precedent |
| pool | `xcom run --workers workstation-c` wrapping `nextest run` at home, test threads set to home's plus workstation-c's slots |

Every arm must give the same set of passed and failed tests. A round
with a mismatch is invalid and reported.

## Verdict

- **ratio_pool** = pool makespan over the better of one-home and
  one-workstation-c. Go at a median of 0.87 or below over 9 rounds, with the
  sign test as M7 had it.
- **ratio_shard** = pool over shard. It says whether xcom beats the plain
  job split. Below 1.0 means pooling pays beyond what jobsched's job
  placement already gives.

## Prediction, written before any number

Pool beats one-home: workstation-c adds 32 quiet threads to 12 loaded ones, and
test processes do not burst. Pool against one-workstation-c and against shard
turns on gate A. With a placement cost near 50 ms and a suite of
millisecond tests, the pool loses to both, and the reason is per-process
cost, not bursts. If the suite's time is in tests of seconds, pool beats
shard by balancing the tail that a static partition leaves.
