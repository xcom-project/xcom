//! The reference compile: one small crate compiled on home and on the
//! worker. The ratio of their CPU seconds is the worker's thread speed
//! against home's, relative to this home, which is why it is kept with the
//! admission and not in the registry.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

/// The crate, embedded so that home and worker compile the same bytes.
const SOURCE: &str = include_str!("reference/lib.rs");

const RUNS: usize = 3;

/// Compiles the crate `RUNS` times and prints each run's CPU seconds of
/// children on its own line, from the POSIX `times` of a fresh shell. A
/// failed compile fails the script with rustc's messages on stderr. The
/// text is the same on any box with a POSIX shell, so one parser reads
/// both sides.
pub fn script() -> String {
    let runs: Vec<String> = (1..=RUNS).map(|i| i.to_string()).collect();
    format!(
        "set -e; d=$(mktemp -d \"${{TMPDIR:-/tmp}}/xcom-ref.XXXXXX\"); trap 'rm -rf \"$d\"' EXIT\n\
         cat >\"$d/lib.rs\" <<'XCOM_REFERENCE_SOURCE'\n{SOURCE}XCOM_REFERENCE_SOURCE\n\
         for i in {}; do\n\
         sh -c 'rustc --edition 2021 --crate-type rlib --crate-name xcom_reference \
         -C opt-level=2 -C codegen-units=1 -C debuginfo=0 --out-dir \"$1\" \"$2\" >&2 && times' \
         sh \"$d/out$i\" \"$d/lib.rs\" >\"$d/times$i\"\n\
         tail -n 1 \"$d/times$i\"\n\
         done",
        runs.join(" ")
    )
}

/// Seconds of user plus system time in one `times` line such as
/// `0m1.022s 0m0.074s`.
fn cpu_seconds(line: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut words = 0;
    for word in line.split_whitespace() {
        let (minutes, seconds) = word.strip_suffix('s')?.split_once('m')?;
        total += minutes.parse::<f64>().ok()? * 60.0 + seconds.parse::<f64>().ok()?;
        words += 1;
    }
    (words == 2).then_some(total)
}

/// The lowest CPU seconds among the runs in the script's output: the least
/// disturbed run is the nearest to the box's own speed.
pub fn best_cpu_seconds(output: &str) -> Result<f64> {
    let runs: Vec<f64> = output.lines().filter_map(cpu_seconds).collect();
    if runs.len() != RUNS {
        bail!(
            "expected {RUNS} timings, found {}: {}",
            runs.len(),
            output.trim()
        );
    }
    let best = runs.iter().copied().fold(f64::INFINITY, f64::min);
    match best > 0.0 {
        true => Ok(best),
        false => bail!("the compile took no measurable CPU time"),
    }
}

/// A worker's thread speed: home's CPU seconds over the worker's.
pub fn speed_ratio(home_cpu: f64, worker_cpu: f64) -> f64 {
    home_cpu / worker_cpu
}

/// Home's time, measured once per process.
pub fn home_cpu_seconds() -> Result<f64, String> {
    static HOME: OnceLock<Result<f64, String>> = OnceLock::new();
    HOME.get_or_init(|| run_here().map_err(|e| format!("{e:#}")))
        .clone()
}

fn run_here() -> Result<f64> {
    let out = Command::new("sh")
        .args(["-c", &script()])
        .stdin(Stdio::null())
        .output()
        .context("cannot run sh")?;
    if !out.status.success() {
        bail!(
            "the reference compile failed on home: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    best_cpu_seconds(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_times_line_is_user_plus_system() {
        let near = |line, want: f64| cpu_seconds(line).is_some_and(|t| (t - want).abs() < 1e-9);
        assert!(near("0m1.022s 0m0.078s", 1.1));
        assert!(near("2m0.5s 0m0.5s", 121.0));
        for bad in ["", "1.0 2.0", "0m1.0s", "0m1.0s 0m1.0s 0m1.0s", "x"] {
            assert_eq!(cpu_seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_least_disturbed_run_counts() {
        let out = "0m1.20s 0m0.10s\n0m1.00s 0m0.05s\n0m1.10s 0m0.10s\n";
        assert!((best_cpu_seconds(out).unwrap() - 1.05).abs() < 1e-9);
    }

    #[test]
    fn fewer_than_three_timings_is_an_error() {
        assert!(best_cpu_seconds("0m1.0s 0m0.0s\n").is_err());
        assert!(best_cpu_seconds("0m0.0s 0m0.0s\n".repeat(3).as_str()).is_err());
    }

    #[test]
    fn a_slower_worker_has_a_ratio_below_one() {
        assert!((speed_ratio(1.0, 1.25) - 0.8).abs() < 1e-9);
    }

    #[test]
    fn the_script_embeds_the_crate_whole() {
        let text = script();
        assert!(text.contains("pub fn everything"));
        assert!(!SOURCE.contains("XCOM_REFERENCE_SOURCE"));
    }
}
