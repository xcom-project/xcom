# Benchmarks and research reports

The reports here record what xcom did on real machines. Each names the
machines by the profile below and never by hostname.

## Machines

| Name in the reports | Hardware | OS | Role |
|---|---|---|---|
| workstation-a | x86-64 desktop, 6 cores and 12 threads, 32 GB | Linux | home in most runs; shared with other work |
| workstation-b | x86-64 tower, 16 threads, 32 GB | Linux | worker |
| workstation-c | x86-64 desktop, 16 cores and 32 threads, 64 GB | Linux | worker in the later M7 rerun and the M10 window |
| laptop-d | x86-64 laptop, 8 threads, 16 GB | Linux | measured alone; could not be a worker (no `bwrap`) |
| laptop-e | x86-64 laptop, 4 threads | Linux | a small worker in the M10 runs under `data/m10/` |
| mac-laptop | laptop | macOS | drives the runs from outside the pool; macOS cannot run work |

The machines were in daily use by other jobs during every run. Each report states the foreign load it measured and what it did
about it. Thread counts come from the reports; memory, architecture and OS
come from the machines' own descriptions.

## Reports

| File | Question | Verdict |
|---|---|---|
| `m7-report.md` | Does pooling two machines speed up three cargo builds? | Go against one machine; whole-job placement beats the pool |
| `m7-workstation-c-report.md` | The same with a 32-thread worker | No: the pool lost to whole-job placement in 6 of 6 rounds, and the pool was slower than one machine (the report calls it Marginal, a count of valid rounds, and reads it as a No-go) |
| `m9-report.md` | Does pooling pay for the test binaries of Rust suites? | No-go |
| `m10-report.md` | Does pooling pay for independent CPU-bound processes of 2 to 4 s? | Go |

These inputs are not published, so the scripts that read them cannot run here:

| Not published | Why | Needed by |
|---|---|---|
| `baseline.md` and `data/m0-*` | the M0 working log: network probes and setup of a private LAN | `m0_baseline.sh` |
| `workstation-a-cargo-timing.html`, `workstation-b-cargo-timing.html` | cargo timing of a private workspace | `m0_baseline.sh`, `m7b_work.py` |
| `data/workspacex-rustc-invocations.jsonl` (named `workspacex` in the scripts) | records of a private workspace | `m0_baseline.sh`, `m5_cargo.sh` |
| `m8_discover.sh` | reads a private host registry | none of the reports |
| `m10_window.sh` | orchestrates holds, pushes and branches on private machines | `m10_window_plan_test.py` (the `DryRun` class skips itself) |
| `m10_gamesim_unit.sh` and the game-sim workload | a private project | `m10_unit.sh`, `m10_install.sh`, `m10_seed.sh` |
| the logs of private projects under `data/m7/` (`tracker-*`), `data/m9/` and `data/workloads/`, and `data/m10/workers*` | private code, addresses and logins | the reports' raw-data links |
| the `offer` module of an earlier design | no longer in this tree; `m7_arms.sh` and `m7_m5_offer.py` cite it for the offer formula | read only |

 `m9-plan.md` and `m10-plan.md` hold the plans the reports refer to. Raw data
is under `data/`. Some workloads were private projects and appear under
neutral names (`tracker`, `gamesim`, `workspacex`); their raw logs are not published.

## Scripts

The `m*.sh` and `m*.py` files are the harnesses behind the reports. They call
tools of the machines they ran on (a job scheduler, a job runner, an ssh
control master) and are published to show the method; they will not run
elsewhere without changes. The Python tests (`*_test.py`) run anywhere with
`python3 -I FILE`.
