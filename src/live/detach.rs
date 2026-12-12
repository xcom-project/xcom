//! `xcom run --detach`: the run goes on in its own session, and the caller
//! gets its id once the command has started (`docs/live-view.md`, "Detached
//! runs").

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::hub::now_ms;
use super::rundir::RunDir;
use crate::stub::XCOM_FAILED;

/// Set in the environment of the run that `--detach` starts, to the id of
/// the directory made for it. A run that finds it is that run.
pub const RUN_ENV: &str = "XCOM_DETACHED_RUN";

/// How long the caller waits for the command to start.
const START_WAIT: Duration = Duration::from_secs(60);

fn log_file(dir: &Path, name: &str) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join(name))
        .with_context(|| format!("cannot open {name} in {}", dir.display()))
}

/// Starts this xcom again as the run, and returns the exit status of the
/// caller: 0 once the command has started, else the status the run ended
/// with.
pub fn start(root: &Path, args: Vec<OsString>) -> Result<i32> {
    let run = RunDir::create(root, now_ms())?;
    let exe = std::env::current_exe().context("cannot find xcom's own executable")?;
    let mut command = Command::new(exe);
    command
        .args(args)
        .env(RUN_ENV, run.id())
        .stdin(Stdio::null())
        .stdout(log_file(run.path(), "stdout.log")?)
        .stderr(log_file(run.path(), "stderr.log")?);
    // SAFETY: setsid(2) is async-signal-safe and touches no memory; it gives
    // the run a session of its own, so a closed terminal does not end it.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().context("cannot start the run")?;
    let until = Instant::now() + START_WAIT;
    loop {
        if run.fold().has_command_started() {
            println!("{}", run.id());
            return Ok(0);
        }
        let exited = child.try_wait()?.map(|s| s.code().unwrap_or(XCOM_FAILED));
        if run.has_ended() || exited.is_some() {
            return Ok(report_failure(&run, exited));
        }
        if Instant::now() >= until {
            eprintln!(
                "xcom: the command has not started after {} s; the run goes on. \
                 Follow it with: xcom top {}",
                START_WAIT.as_secs(),
                run.id()
            );
            println!("{}", run.id());
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The run ended, or died, before its command started: what it said on
/// standard error is the caller's error, and its status the caller's status.
fn report_failure(run: &RunDir, exited: Option<i32>) -> i32 {
    let said = std::fs::read_to_string(run.path().join("stderr.log")).unwrap_or_default();
    eprint!("{said}");
    let from_summary = std::fs::read_to_string(run.summary_path())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|v| v["xcom_exit"].as_i64())
        .map(|code| code as i32);
    let code = from_summary.or(exited).unwrap_or(XCOM_FAILED);
    eprintln!(
        "xcom: the run {} did not start its command (exit {code}); its files are in {}",
        run.id(),
        run.path().display()
    );
    code
}
