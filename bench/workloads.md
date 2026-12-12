# Candidate workloads for the ceiling

Measured 2026-11-13 on workstation-a (12 threads, rustc 1.99.1 unless noted),
`nice -n 10`, cold `cargo build --release --locked --offline --timings` after
`cargo fetch --locked`, one build per project, `CARGO_TARGET_DIR` and
`CARGO_BUILD_BUILD_DIR` both `~/xcom-bench/target-<name>`. Logs are
`~/xcom-bench/wl-<name>.log` on workstation-a; the driver is `~/xcom-bench/wl.sh`.
The timings HTML for each build is under `bench/data/workloads/` (gzip). Rerun
the numbers with:

```
zcat bench/data/workloads/NAME-timings.html.gz > /tmp/NAME.html
python3 -I bench/m0_ceiling.py /tmp/NAME.html --t-single T
```

`m0_ceiling.py` reads cargo 1.99 timings only. Helix ran under its pinned
rustc 1.90.0 (rustup `rust-toolchain.toml`), whose HTML names two fields
differently (`unlocked_units`, `rmeta_time`); I mapped them to the 1.99 names
before running the same functions.

## Results

Old ceiling = `T / max(CP, work / 28)`. New ceiling = `min(T / CP, 1 + sigma / tau)`
with sigma 0.75 (not measured per candidate) and tau 1.18, so the second term is
1.636. In every row `work / 28` is below CP, so `T / CP` binds and the two
formulas give the same number. `T` is the wall time of the timings build, which
is the only `T_single` measured for these projects.

| Project | Tag / commit | Units | T_single s | Critical path s | Total work s | Ceiling old | Ceiling new | Eligible share | Load before (1 min) | Notes |
|---|---|---|---|---|---|---|---|---|---|---|
| nushell | 0.117.0 a481925, run 1 | 899 | 405.3 | 332.2 | 2412 | 1.22 | 1.22 | 0.831 | 49.8 | Path: libgit2-sys build script, git2, fff-search, `nu` bin (130.6 s) |
| nushell | same, run 2 | 899 | 420.4 | 329.3 | 2600 | 1.28 | 1.28 | 0.844 | 16.8 | Same path; `nu` bin 112.7 s, libgit2-sys script 110.5 s |
| helix | master a714a81 | 378 | 295.4 | 245.7 | 1024 | 1.20 | 1.20 | 0.748 | 69.9 | rustc 1.90.0. `helix-term` build script plus bin (65 s) |
| tracker | 3ea4fd3 | 296 | 153.5 | 136.5 | 550 | 1.12 | 1.12 | 0.742 | 41.1 | rusqlite chain, `tracker` bin 41 s. T under 2 min is borderline |
| rust-analyzer | 2026-11-09 e5e7830 | 326 | 234.2 | 219.6 | 1179 | 1.07 | 1.07 | 0.952 | 77.7 | 25-unit chain of lib layers; bin only 2.7 s |
| nextest | cargo-nextest-0.9.151 6b3f994 | 506 | 179.7 | 177.8 | 1224 | 1.01 | 1.01 | 0.823 | 56.8 | aws-lc-sys build script 105 s on path |
| jobrunner | f1637d1 | 168 | 167.0 | 162.0 | 380 | 1.03 | 1.03 | 0.645 | 56.5 | rusqlite chain, bin 58 s |
| game-sim | 72ca438 | 287 | 151.8 | 149.3 | 1123 | 1.02 | 1.02 | 0.918 | 41.6 | wasmtime chain; T under 2.5 min |
| oxc | master f9ed53b1 | 505 | 496.5 | 490.3 | 3029 | 1.01 | 1.01 | 0.644 | 33.5 | 22-unit chain, `website_linter` bin 150 s. Needed `cmake` from nix |
| uv | 0.13.8 3d97a6a | 706 | 944.1 | 918.6 | 3989 | 1.03 | 1.03 | 0.735 | 64.8 | `uv` bin 553 s; T over 12 min |
| zellij | v0.46.0 aedee21 | 563 | 937.6 | 934.2 | 2380 | 1.00 | 1.00 | 0.582 | 75.5 | openssl-sys script 153 s, `zellij` bin 526 s; T over 12 min |
| datafusion | master b5bcea8 | 664 | 1571.9 | 1513.5 | 10254 | 1.04 | 1.04 | 0.438 | 45.0 | T over 12 min; build exited with an error at `datafusion-cli` (cause not read), so numbers cover the finished part. Needed `protoc` from nix |

Eligible share is the sum of durations of units with an empty target suffix
(lib, rlib and proc-macro rustc units) over the sum of all unit durations. The
rest is build-script compiles and runs and bins, which stay home. It bounds the
gain from placing units.

## Reading

No candidate reaches 1.5. The best is nushell at 1.22 and 1.28, then helix at
1.20. Both are inside the 2-12 minute window, build with `--locked` offline, and
are mostly eligible work (83-84 % and 75 %).

The graph term binds everywhere, and the same pattern sets it. The longest path
runs through units that stay home: a C build script (libgit2-sys 110 s,
aws-lc-sys 105 s, openssl-sys 153 s) and the final bin (nushell 113-131 s, uv
553 s, zellij 526 s). The lib chain is short beside them in the projects with
the best ceilings. rust-analyzer has the cheapest bin (2.7 s) but a 25-unit
chain of layered lib crates, so its path is still about 94 % of `T`.

Load does not explain the result. Nushell's two builds ran at 1-minute load 50
and 17 and gave 1.22 and 1.28. Unit durations in the timings include time spent
waiting for CPU, so a loaded box stretches CP and `T` together.

Not measured, and the likeliest way to a 1.5 workload: a build that leaves out
the final bin and the heavy C build scripts, for example nushell as
`cargo build --release --workspace --exclude nu` or a library-only target set.
It changes what "the workload" means, so the design owner should choose it.
The aws-sdk-rust workspace is wide and nearly all lib crates, but it ships no
`Cargo.lock`, so it fails the `--locked` criterion.

## Setup facts

- `rust-toolchain.toml` pins rustc 1.99.1 in datafusion and oxc, and that
  toolchain is not installed on workstation-a. I set `RUSTUP_TOOLCHAIN=stable`
  (1.99.1) for those two to avoid a toolchain download. uv pins 1.99.0, which
  is installed, and ran under it.
- `nix shell nixpkgs#protobuf` (datafusion) and `nixpkgs#cmake` (oxc) supplied
  build tools. The first oxc attempt failed without cmake and its log is
  `wl-oxc-nocmake.log`; the table row is the rerun.
- Nothing was installed system-wide. Target dirs are cleaned with
  `CARGO_TARGET_DIR=... cargo clean` after measuring.
