//! `cancel`: record the request, then signal the run. It reports what it
//! did and never that the run stopped: only `summary.json` says that.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use serde_json::{json, Value};

use super::error::ToolError;
use super::store::Run;
use super::tools::RunArgument;
use crate::live::detach::RUN_ENV;
use crate::live::hub::now_ms;
use crate::live::rundir::process_start_ticks;

enum Process {
    /// The pid file names a live process that is this run's xcom.
    TheRun(u32),
    /// The process is gone, or the pid now belongs to something else.
    Gone,
    /// The pid is a process named like xcom that did not start when the run
    /// did: the pid was reused.
    Reused,
    /// The run did not record when its process started, so its pid cannot
    /// be told from a reused one.
    Unconfirmable,
    /// The run has not written its pid yet.
    NotRecorded,
}

pub fn request(argument: RunArgument) -> Result<Value, ToolError> {
    let run = super::store::Store::open()?.run(&argument.run_id)?;
    if run.is_ended() {
        return Ok(ended(&run));
    }
    match identify(&run) {
        Process::NotRecorded => Err(ToolError::failed(format!(
            "run {} has not recorded its process yet, so nothing was signalled. Call `cancel` \
             again in a moment, or check `status`.",
            run.id()
        ))),
        Process::Gone => Ok(report(&run, ("died", false), "The run's process is gone and it wrote no summary, so \
             there is nothing to signal. Its command may still be running: look for it on this machine.")),
        Process::Reused => Ok(report(
            &run,
            ("died", false),
            "The run's process is gone and its pid now belongs to another process, one that \
             did not start at the run's start time, so nothing was signalled. Its command may \
             still be running: look for it on this machine.",
        )),
        Process::Unconfirmable => Err(ToolError::failed(format!(
            "run {} did not record its process's start time (an older xcom made it), so xcom \
             cannot tell its process from another that reused the pid, and nothing was \
             signalled. Stop it by hand: kill the process that `status` gives as `pid`.",
            run.id()
        ))),
        Process::TheRun(pid) => signal(&run, pid),
    }
}

fn signal(run: &Run, pid: u32) -> Result<Value, ToolError> {
    record_request(run)?;
    match crate::signals::send(pid, libc::SIGTERM) {
        Ok(()) => Ok(report(run, ("cancel-requested", true), "SIGTERM was sent. xcom forwards it to the command and ends \
             the run in order; a command that ignores it goes on. Poll `status` until `status` is `ended`.")),
        Err(_) => Ok(report(run, ("died", false), "The run's process ended before the signal arrived. Check `status`.")),
    }
}

/// `cancel.json`, made once: a repeat keeps the first time.
fn record_request(run: &Run) -> Result<(), ToolError> {
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(run.path().join("cancel.json"));
    match opened {
        Ok(mut file) => {
            let text = json!({"v": 1, "requested_unix_ms": now_ms()}).to_string() + "\n";
            file.write_all(text.as_bytes()).map_err(write_failed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(write_failed(e)),
    }
}

fn write_failed(e: std::io::Error) -> ToolError {
    ToolError::failed(format!(
        "cannot record the cancel request in the run directory: {e}. Nothing was signalled."
    ))
}

fn report(run: &Run, (outcome, sent): (&str, bool), message: &str) -> Value {
    let summary = run.json("summary.json").unwrap_or(Value::Null);
    json!({
        "run_id": run.id(),
        "outcome": outcome,
        "signal_sent": sent,
        "message": message,
        "exit": summary["exit"],
        "xcom_exit": summary["xcom_exit"],
        "signal": summary["signal"],
    })
}

fn ended(run: &Run) -> Value {
    report(
        run,
        ("ended", false),
        "The run had already ended; its summary is in `status`. Nothing was signalled.",
    )
}

/// The pid of the run, when it is still the run. A pid is only a number: one
/// that was reused by another program must not get a signal.
fn identify(run: &Run) -> Process {
    let Some(pid) = run.pid() else {
        return Process::NotRecorded;
    };
    if !named_xcom(pid) {
        return Process::Gone;
    }
    let start = run.json("start.json");
    let detached = start.as_ref().is_some_and(|s| s["detached"] == true);
    if detached && !carries_run_id(pid, run.id()) {
        return Process::Gone;
    }
    let recorded = start.and_then(|s| s["pid_start_ticks"].as_u64());
    match (recorded, process_start_ticks(pid)) {
        (None, _) => Process::Unconfirmable,
        (Some(then), Some(now)) if then == now => Process::TheRun(pid),
        (Some(_), _) => Process::Reused,
    }
}

fn named_xcom(pid: u32) -> bool {
    read_proc(pid, "comm").is_some_and(|comm| Some(comm) == own_name())
}

fn own_name() -> Option<Vec<u8>> {
    std::fs::read("/proc/self/comm").ok()
}

fn read_proc(pid: u32, file: &str) -> Option<Vec<u8>> {
    std::fs::read(format!("/proc/{pid}/{file}")).ok()
}

/// A detached run's environment names its run directory (`RUN_ENV`).
fn carries_run_id(pid: u32, id: &str) -> bool {
    let wanted = format!("{RUN_ENV}={id}");
    read_proc(pid, "environ").is_some_and(|env| {
        env.split(|b| *b == 0)
            .any(|entry| entry == wanted.as_bytes())
    })
}
