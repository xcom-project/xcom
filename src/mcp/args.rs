//! The arguments of the run tools, checked the same way on every platform:
//! a malformed call is -32602 before any work, and off Linux before the
//! answer that the run tools need Linux. Off Linux nothing reads them
//! after the check.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::error::ToolError;
use crate::run_id;

/// A run id with 128 random bits. A program outside xcom is given no other
/// kind, and no prefix of one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct RunId(String);

impl TryFrom<String> for RunId {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        match run_id::is_unguessable_id(&text) {
            true => Ok(RunId(text)),
            false => Err(format!(
                "{text:?} is not a run id: expected YYYYMMDDTHHMMSS- and 32 lower-case hex digits, \
                 as `run` and `runs` give it"
            )),
        }
    }
}

impl RunId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn file(self) -> &'static str {
        match self {
            Stream::Stdout => "stdout.log",
            Stream::Stderr => "stderr.log",
        }
    }
}

/// Which events a caller wants.
pub struct EventsAfter {
    pub after: u64,
    pub limit: usize,
}

/// Which bytes of a log a caller wants.
pub struct LogSpan {
    pub stream: Stream,
    pub offset: u64,
    pub limit: usize,
}

/// A run tool's call, its arguments checked.
pub enum RunCall {
    Run(Request),
    Status(RunId),
    Events(RunId, EventsAfter),
    Output(RunId, LogSpan),
    Cancel(RunId),
    Runs(usize),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArgument {
    run_id: RunId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsArguments {
    run_id: RunId,
    after: Option<u64>,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputArguments {
    run_id: RunId,
    stream: Option<Stream>,
    offset: Option<u64>,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunsArguments {
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArguments {
    argv: Vec<String>,
    cwd: Option<String>,
    workers: Option<String>,
    programs: Option<Vec<String>>,
}

pub struct Request {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub workers: String,
    pub programs: Vec<String>,
}

impl RunArgument {
    pub fn status(self) -> RunCall {
        RunCall::Status(self.run_id)
    }

    pub fn cancel(self) -> RunCall {
        RunCall::Cancel(self.run_id)
    }
}

impl EventsArguments {
    pub fn checked(self) -> Result<RunCall, ToolError> {
        let want = EventsAfter {
            after: self.after.unwrap_or(0),
            limit: limit_within(self.limit, (200, 1000))?,
        };
        Ok(RunCall::Events(self.run_id, want))
    }
}

impl OutputArguments {
    pub fn checked(self) -> Result<RunCall, ToolError> {
        let span = LogSpan {
            stream: self.stream.unwrap_or(Stream::Stdout),
            offset: self.offset.unwrap_or(0),
            limit: limit_within(self.limit, (8192, 65536))?,
        };
        Ok(RunCall::Output(self.run_id, span))
    }
}

impl RunsArguments {
    pub fn checked(self) -> Result<RunCall, ToolError> {
        Ok(RunCall::Runs(limit_within(self.limit, (20, 50))?))
    }
}

impl RunArguments {
    /// The arguments the schema cannot say: no NUL byte anywhere, absolute
    /// paths, and no worker that ssh would read as an option.
    pub fn checked(self) -> Result<RunCall, ToolError> {
        let workers = self.workers.unwrap_or_else(|| "auto".to_string());
        let programs = self.programs.unwrap_or_default();
        if self.argv.is_empty() {
            return Err(ToolError::invalid_params(
                "`argv` needs at least the program to run",
            ));
        }
        let every = self
            .argv
            .iter()
            .chain(programs.iter())
            .chain(self.cwd.iter())
            .chain(std::iter::once(&workers));
        if every.into_iter().any(|text| text.contains('\0')) {
            return Err(ToolError::invalid_params(
                "no argument has a NUL byte in it",
            ));
        }
        for path in programs.iter().chain(self.cwd.iter()) {
            if !path.starts_with('/') {
                return Err(ToolError::invalid_params(format!(
                    "{path:?} is not an absolute path; give its full path"
                )));
            }
        }
        if let Some(bad) = workers
            .split(',')
            .find(|w| w.is_empty() || w.starts_with('-'))
        {
            return Err(ToolError::invalid_params(format!(
                "workers item {bad:?} is empty or starts with `-`; give `auto`, `loopback`, `tls:HOST[:PORT]` or a host name"
            )));
        }
        Ok(RunCall::Run(Request {
            argv: self.argv,
            cwd: self.cwd.map(PathBuf::from),
            workers,
            programs,
        }))
    }
}

/// `limit` inside `1..=most`, or -32602 saying what is allowed.
fn limit_within(limit: Option<u64>, (default, most): (u64, u64)) -> Result<usize, ToolError> {
    let limit = limit.unwrap_or(default);
    match (1..=most).contains(&limit) {
        true => Ok(limit as usize),
        false => Err(ToolError::invalid_params(format!(
            "`limit` is from 1 to {most}, not {limit}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_id_is_the_long_form_only() {
        let long = "20261117T142530-0123456789abcdef0123456789abcdef";
        assert!(RunId::try_from(long.to_string()).is_ok());
        for bad in [
            "20261117T142530-4f2a",
            "../x",
            "",
            &long[..20],
            &long.to_uppercase(),
        ] {
            assert!(RunId::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }
}
