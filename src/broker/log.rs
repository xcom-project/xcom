//! `--log FILE`: one JSON line per process.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;

use serde::Serialize;

/// The `v` of every line; `docs/spec/run-log.md` says what a change of it
/// means.
pub const LOG_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub struct LogLine {
    /// First on every line, so a reader checks it before it reads the rest.
    pub v: u32,
    pub id: u64,
    pub argv0: String,
    #[serde(rename = "crate")]
    pub crate_name: Option<String>,
    /// The unit's key: crate name, crate types and `-C` flags, joined by `;`.
    pub unit: Option<String>,
    /// `home` or `remote`.
    pub placement: &'static str,
    pub worker: Option<String>,
    pub reason: String,
    /// Home's capacity O in thread-equivalents and the processes it ran,
    /// this one not counted, when placement decided (rule 5).
    pub home_capacity: f64,
    pub home_running: u32,
    /// The same for the chosen worker, and its speed against home's.
    pub worker_capacity: Option<f64>,
    pub worker_running: Option<u32>,
    pub worker_speed: Option<f64>,
    /// Every live worker as placement saw it, whichever box won, so a home
    /// placement still shows what the workers offered.
    pub workers: Vec<WorkerSeen>,
    /// From the stub's request to the process starting: waiting for a free
    /// slot, the first probe, and the start itself.
    pub queue_ms: u64,
    pub wall_ms: u64,
    /// When the process ended, in milliseconds since the Unix epoch; it began
    /// this much less `wall_ms` earlier. Puts every process on home's clock.
    pub ended_unix_ms: u64,
    /// Remote only: spawn frame sent to the program exec'd on the worker,
    /// less the wait for a worker token, as home measures it (one round trip).
    pub start_us: Option<u64>,
    /// Remote only: token to exec, on the worker's clock.
    pub agent_start_us: Option<u64>,
    /// Remote only: the wait for a worker token, on the worker's clock.
    pub token_wait_us: Option<u64>,
    /// Remote only: what serving the process's files cost, as the worker
    /// counted it (put bytes and time, home requests, cold misses).
    #[serde(flatten)]
    pub files: Option<crate::protocol::FileStats>,
    /// Remote only: exec to exit of the process, on the worker's clock.
    pub worker_run_us: Option<u64>,
    /// Remote only: exit to the exit frame leaving the worker.
    pub exit_flush_us: Option<u64>,
    /// Remote only: exit on the worker to the exit frame at home
    /// (`exit_to_home_us` in `core`).
    pub exit_to_home_us: Option<u64>,
    /// Unknown for a home process: the stub became it and nobody waits on it.
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub rerun: bool,
    /// Why the process ran again at home: the worker's loss (agent_exit,
    /// heartbeat_timeout, decode_error, ssh_dead, link_dead, put_failed or
    /// protocol_violation), spawn_error
    /// when a live worker could not run it, `unexported_path` when home
    /// withheld a path while it was live on its worker, or forced under the
    /// fault `rerun-placed`.
    pub rerun_reason: Option<&'static str>,
    /// For `unexported_path`, the first path withheld while it was live.
    pub rerun_path: Option<String>,
    /// Rule 6: entries home removed of a lost process before its rerun
    /// (made after its last forwarded frame), and after the rerun (made
    /// earlier, and not rewritten by the rerun).
    pub removed_before_rerun: usize,
    pub removed_after_rerun: usize,
}

/// One worker's capacity O, processes running k (this one not counted) and
/// speed against home's, when placement decided.
#[derive(Debug, Serialize)]
pub struct WorkerSeen {
    pub name: String,
    pub capacity: f64,
    pub running: u32,
    pub speed: f64,
}

pub struct ProcessLog {
    file: Mutex<File>,
}

impl ProcessLog {
    pub fn create(path: &Path) -> io::Result<Self> {
        Ok(ProcessLog {
            file: Mutex::new(File::create(path)?),
        })
    }

    pub fn write(&self, line: &LogLine) {
        let mut text =
            serde_json::to_string(line).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"));
        text.push('\n');
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = file.write_all(text.as_bytes()) {
            eprintln!("xcom: cannot write the process log: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;
    use crate::broker::workers::LossReason;
    use crate::protocol::FileStats;

    const SPEC: &str = include_str!("../../docs/spec/run-log.md");

    /// A remote line, so that every optional field and the flattened file
    /// counters are present.
    fn remote_line() -> LogLine {
        LogLine {
            v: LOG_VERSION,
            id: 1,
            argv0: "rustc".into(),
            crate_name: Some("a".into()),
            unit: Some("a;lib;".into()),
            placement: "remote",
            worker: Some("worker".into()),
            reason: "highest_rate".into(),
            home_capacity: 1.0,
            home_running: 0,
            worker_capacity: Some(1.0),
            worker_running: Some(0),
            worker_speed: Some(1.0),
            workers: vec![WorkerSeen {
                name: "worker".into(),
                capacity: 1.0,
                running: 0,
                speed: 1.0,
            }],
            queue_ms: 0,
            wall_ms: 0,
            ended_unix_ms: 0,
            start_us: Some(0),
            agent_start_us: Some(0),
            token_wait_us: Some(0),
            files: Some(FileStats::default()),
            worker_run_us: Some(0),
            exit_flush_us: Some(0),
            exit_to_home_us: Some(0),
            exit: Some(0),
            signal: None,
            rerun: true,
            rerun_reason: Some("agent_exit"),
            rerun_path: Some("/p".into()),
            removed_before_rerun: 0,
            removed_after_rerun: 0,
        }
    }

    fn keys(value: &Value) -> BTreeSet<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    /// The first cell of each table row in the spec section `heading`, as
    /// the name inside its backticks.
    fn documented(heading: &str) -> BTreeSet<String> {
        let start = SPEC
            .find(&format!("\n## {heading}\n"))
            .unwrap_or_else(|| panic!("run-log.md has no section '{heading}'"));
        let body = &SPEC[start + 1..];
        let body = &body[body.find('\n').unwrap()..];
        let body = body.split("\n## ").next().unwrap();
        body.lines()
            .filter_map(|l| l.strip_prefix("| `"))
            .filter_map(|l| l.split('`').next())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_field_a_line_can_carry_is_documented() {
        let line = serde_json::to_value(remote_line()).unwrap();
        let missing: Vec<_> = keys(&line)
            .difference(&documented("Fields"))
            .cloned()
            .collect();
        assert!(
            missing.is_empty(),
            "undocumented in run-log.md: {missing:?}"
        );
    }

    #[test]
    fn no_documented_field_is_one_a_line_cannot_carry() {
        let line = serde_json::to_value(remote_line()).unwrap();
        let extra: Vec<_> = documented("Fields")
            .difference(&keys(&line))
            .cloned()
            .collect();
        assert!(extra.is_empty(), "documented but never written: {extra:?}");
    }

    #[test]
    fn every_field_of_a_workers_entry_is_documented() {
        let line = serde_json::to_value(remote_line()).unwrap();
        let entry = &line["workers"][0];
        assert_eq!(keys(entry), documented("Worker entries"));
    }

    #[test]
    fn every_line_opens_with_the_documented_version() {
        let text = serde_json::to_string(&remote_line()).unwrap();
        assert!(text.starts_with("{\"v\":1,"), "{text}");
        assert!(
            SPEC.contains("`v` is 1"),
            "run-log.md does not say `v` is 1"
        );
    }

    #[test]
    fn every_rerun_reason_the_broker_gives_is_documented() {
        let given = [
            LossReason::AgentExit,
            LossReason::HeartbeatTimeout,
            LossReason::DecodeError,
            LossReason::SshDead,
            LossReason::LinkDead,
            LossReason::PutFailed,
        ]
        .map(|r| r.as_str().to_string())
        .into_iter()
        .chain(
            [
                "unexported_path",
                "forced",
                "spawn_error",
                "protocol_violation",
            ]
            .map(String::from),
        )
        .collect::<BTreeSet<_>>();
        assert_eq!(given, documented("Rerun reasons"));
    }
}
