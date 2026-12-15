//! `run`: `xcom run --detach`, in this server's own binary. It returns the
//! id once the run directory is written.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::args::{Request, RunId};
use super::error::ToolError;
use super::store::Store;
use crate::live::detach::RUN_ENV;

/// How long to wait for `start.json` after `--detach` gave up waiting for
/// the command: the run writes it before its first event.
const RECORD_WAIT: Duration = Duration::from_secs(5);

/// What xcom said on standard error, at most, in a failure.
const SAID_AT_MOST: usize = 4000;

pub fn run(request: Request) -> Result<Value, ToolError> {
    if !request.cwd.as_ref().is_none_or(|cwd| cwd.is_dir()) {
        return Err(ToolError::failed(format!(
            "cwd {} is not a directory on this machine. Give a directory that exists.",
            request.cwd.unwrap_or_default().display()
        )));
    }
    let id = detach(&request)?;
    let store = Store::open()?;
    let run = store.run(&id)?;
    wait_for_record(run.path())?;
    Ok(json!({
        "run_id": run.id(),
        "run_dir": run.path(),
        "command_started": run.command_started(),
    }))
}

/// Runs `xcom run --detach` and returns the id it printed.
fn detach(request: &Request) -> Result<RunId, ToolError> {
    let exe = std::env::current_exe()
        .map_err(|e| ToolError::failed(format!("cannot find xcom's own executable: {e}")))?;
    let mut command = Command::new(exe);
    command.args(["run", "--detach"]);
    command.arg(format!("--workers={}", request.workers));
    for program in &request.programs {
        command.arg(format!("--program={program}"));
    }
    command.arg("--").args(&request.argv);
    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }
    let output = command
        .env_remove(RUN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| ToolError::failed(format!("cannot start xcom: {e}")))?;
    if !output.status.success() {
        return Err(start_failure(output.status.code(), &output.stderr));
    }
    let printed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    RunId::try_from(printed.clone()).map_err(|_| {
        ToolError::failed(format!(
            "xcom run --detach printed {printed:?}, which is not a run id. Check `runs` for the run."
        ))
    })
}

fn start_failure(code: Option<i32>, stderr: &[u8]) -> ToolError {
    let said = String::from_utf8_lossy(stderr);
    let said = said.trim();
    let from = said.len().saturating_sub(SAID_AT_MOST);
    let said = said.get(from..).unwrap_or(said);
    let next = match code {
        Some(69) => {
            "A worker named in `workers` cannot be used. Fix it as the message says \
                     (`xcom doctor HOST` on this machine shows the cause), or use workers `auto`."
        }
        Some(125) => "xcom refused the request. Fix the argument the message names.",
        Some(126 | 127) => "The command could not be run. Check argv[0] and cwd.",
        _ => "Read the message above, fix the cause and call `run` again.",
    };
    let code = code.map_or("a signal".to_string(), |c| c.to_string());
    ToolError::failed(format!(
        "The run did not start (xcom exit {code}); no run id was made.\n{said}\nNext: {next}"
    ))
}

fn wait_for_record(dir: &Path) -> Result<(), ToolError> {
    let until = Instant::now() + RECORD_WAIT;
    while !dir.join("start.json").is_file() {
        if Instant::now() >= until {
            return Err(ToolError::failed(format!(
                "the run directory {} has no start.json after {} s. Check `runs` and `status` for it.",
                dir.display(),
                RECORD_WAIT.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
