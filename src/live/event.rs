//! The events of a run, as `docs/spec/events.md` documents them.

use serde::{Deserialize, Serialize};

use super::state::MachineRow;

/// The `v` of every event; `docs/spec/events.md` says what a change means.
pub const EVENT_VERSION: u32 = 1;

/// One line of `events.ndjson`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// First on every line, so a reader checks it before it reads the rest.
    pub v: u32,
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub body: Body,
}

/// What happened to a worker, as a `machine` event says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkState {
    Connected,
    Refused,
    LeftOut,
    Lost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub machines: Vec<MachineRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Body {
    RunStarted {
        run_id: String,
        pid: u32,
        argv0: String,
        home_slots: u32,
        workers: String,
        strict: bool,
        fallback_home: bool,
    },
    Machine {
        machine: String,
        state: LinkState,
        transport: Option<String>,
        slots: Option<u32>,
        reason: String,
        why: Option<String>,
        fix: Option<String>,
    },
    CommandStarted {
        command_pid: u32,
    },
    ProcessQueued {
        id: u64,
        argv0: String,
        #[serde(rename = "crate")]
        crate_name: Option<String>,
        unit: Option<String>,
    },
    ProcessPlaced {
        id: u64,
        placement: String,
        worker: Option<String>,
        reason: String,
    },
    ProcessStarted {
        id: u64,
        placement: String,
        worker: Option<String>,
    },
    ProcessRerun {
        id: u64,
        worker: String,
        rerun_reason: String,
    },
    ProcessExited {
        id: u64,
        placement: String,
        worker: Option<String>,
        exit: Option<i32>,
        signal: Option<i32>,
        rerun: bool,
        rerun_reason: Option<String>,
        queue_ms: u64,
        wall_ms: u64,
    },
    RunEnded {
        ran: bool,
        exit: Option<i32>,
        signal: Option<i32>,
        xcom_exit: i32,
        elapsed_ms: u64,
        problems: u32,
        summary: Summary,
    },
}

/// Every kind of event, in the order the spec lists them.
pub const KINDS: &[&str] = &[
    "run_started",
    "machine",
    "command_started",
    "process_queued",
    "process_placed",
    "process_started",
    "process_rerun",
    "process_exited",
    "run_ended",
];

impl Body {
    /// The `event` key of this body. The match has no wildcard, so a new
    /// variant does not compile until it is named here, and the test below
    /// then asks for its place in `KINDS` and in the spec.
    pub fn kind(&self) -> &'static str {
        match self {
            Body::RunStarted { .. } => "run_started",
            Body::Machine { .. } => "machine",
            Body::CommandStarted { .. } => "command_started",
            Body::ProcessQueued { .. } => "process_queued",
            Body::ProcessPlaced { .. } => "process_placed",
            Body::ProcessStarted { .. } => "process_started",
            Body::ProcessRerun { .. } => "process_rerun",
            Body::ProcessExited { .. } => "process_exited",
            Body::RunEnded { .. } => "run_ended",
        }
    }
}

/// The codes of a `machine` event's `reason` that xcom gives outside a loss.
pub const MACHINE_REASONS: &[&str] = &[
    "started",
    "refused",
    "mismatch",
    "not_admitted",
    "not_found",
    "other_arch",
    "start_failed",
];

/// The reason of a worker that did not end within the time it had at the end
/// of the run. It is reported, and `--strict` does not count it.
pub const SHUTDOWN_TIMEOUT: &str = "shutdown_timeout";

/// Reads one line of an events file. A line of another version, or of a
/// kind this xcom does not know, is `None`: a reader ignores it.
pub fn parse_line(line: &str) -> Option<Event> {
    let event: Event = serde_json::from_str(line).ok()?;
    (event.v == EVENT_VERSION).then_some(event)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;
    use crate::live::state::{Job, MachineRow, RowState, Snapshot, Status};

    const SPEC: &str = include_str!("../../docs/spec/events.md");

    /// One event of each kind with every optional key present.
    fn samples() -> Vec<Body> {
        let row = MachineRow {
            name: "lab-1".into(),
            kind: "worker".into(),
            state: RowState::Busy,
            transport: Some("tls".into()),
            slots: Some(8),
            running: 1,
            placed: 1,
            done: 0,
            failed: 0,
            reran: 0,
            rerun_in: 0,
            peak: 1,
            busy_ms: 0,
            work_ms: 0,
            per_s: 0.0,
            reason: Some("started".into()),
            why: Some("w".into()),
            fix: Some("f".into()),
            unused: Some("u".into()),
        };
        vec![
            Body::RunStarted {
                run_id: "20261117T142530-4f2a".into(),
                pid: 1,
                argv0: "cargo".into(),
                home_slots: 7,
                workers: "named".into(),
                strict: false,
                fallback_home: false,
            },
            Body::Machine {
                machine: "lab-1".into(),
                state: LinkState::Connected,
                transport: Some("tls".into()),
                slots: Some(8),
                reason: "started".into(),
                why: Some("w".into()),
                fix: Some("f".into()),
            },
            Body::CommandStarted { command_pid: 2 },
            Body::ProcessQueued {
                id: 1,
                argv0: "rustc".into(),
                crate_name: Some("a".into()),
                unit: Some("a;lib;".into()),
            },
            Body::ProcessPlaced {
                id: 1,
                placement: "remote".into(),
                worker: Some("lab-1".into()),
                reason: "highest_rate".into(),
            },
            Body::ProcessStarted {
                id: 1,
                placement: "remote".into(),
                worker: Some("lab-1".into()),
            },
            Body::ProcessRerun {
                id: 1,
                worker: "lab-1".into(),
                rerun_reason: "agent_exit".into(),
            },
            Body::ProcessExited {
                id: 1,
                placement: "remote".into(),
                worker: Some("lab-1".into()),
                exit: Some(0),
                signal: Some(9),
                rerun: true,
                rerun_reason: Some("agent_exit".into()),
                queue_ms: 1,
                wall_ms: 2,
            },
            Body::RunEnded {
                ran: true,
                exit: Some(0),
                signal: Some(9),
                xcom_exit: 0,
                elapsed_ms: 3,
                problems: 0,
                summary: Summary {
                    machines: vec![row],
                },
            },
        ]
    }

    fn json(body: Body) -> Value {
        let event = Event {
            v: EVENT_VERSION,
            seq: 1,
            ts_ms: 2,
            body,
        };
        serde_json::to_value(event).unwrap()
    }

    fn keys(value: &Value) -> BTreeSet<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    /// The first cell of each table row in the spec section `heading`, as
    /// the name inside its backticks.
    fn documented(heading: &str) -> BTreeSet<String> {
        let start = SPEC
            .find(&format!("\n## {heading}\n"))
            .unwrap_or_else(|| panic!("events.md has no section '{heading}'"));
        let body = &SPEC[start + 1..];
        let body = &body[body.find('\n').unwrap()..];
        let body = body.split("\n## ").next().unwrap();
        body.lines()
            .filter_map(|l| l.strip_prefix("| `"))
            .filter_map(|l| l.split('`').next())
            .map(str::to_string)
            .collect()
    }

    fn strings(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn every_kind_has_a_sample_and_a_place_in_the_list() {
        let samples = samples();
        let kinds: Vec<&str> = samples.iter().map(Body::kind).collect();
        assert_eq!(kinds, KINDS, "KINDS and samples() must list every variant");
    }

    #[test]
    fn every_kind_of_event_is_documented() {
        assert_eq!(documented("Events"), strings(KINDS));
    }

    #[test]
    fn every_key_of_every_event_is_documented_and_no_other() {
        let common = documented("Common fields");
        assert_eq!(common, strings(&["v", "seq", "ts_ms", "event"]));
        for body in samples() {
            let kind = body.kind();
            let value = json(body);
            let own: BTreeSet<String> = keys(&value).difference(&common).cloned().collect();
            assert_eq!(own, documented(kind), "keys of '{kind}' against events.md");
            assert_eq!(value["event"], kind);
        }
    }

    #[test]
    fn every_line_opens_with_the_version_then_seq_and_time() {
        let text = serde_json::to_string(&Event {
            v: EVENT_VERSION,
            seq: 1,
            ts_ms: 2,
            body: Body::CommandStarted { command_pid: 3 },
        })
        .unwrap();
        assert!(
            text.starts_with("{\"v\":1,\"seq\":1,\"ts_ms\":2,\"event\":\"command_started\""),
            "{text}"
        );
        assert!(SPEC.contains("`v` is 1"), "events.md does not say `v` is 1");
    }

    #[test]
    fn a_line_round_trips_and_a_foreign_one_is_ignored() {
        for body in samples() {
            let event = Event {
                v: EVENT_VERSION,
                seq: 9,
                ts_ms: 10,
                body,
            };
            let line = serde_json::to_string(&event).unwrap();
            assert_eq!(parse_line(&line), Some(event));
        }
        assert_eq!(
            parse_line("{\"v\":2,\"seq\":1,\"ts_ms\":1,\"event\":\"machine\"}"),
            None
        );
        assert_eq!(
            parse_line("{\"v\":1,\"seq\":1,\"ts_ms\":1,\"event\":\"from_the_future\"}"),
            None
        );
        assert_eq!(parse_line("not json"), None);
    }

    #[test]
    fn the_machine_row_and_the_snapshot_are_documented_key_for_key() {
        let Body::RunEnded { summary, .. } = samples().pop().unwrap() else {
            unreachable!()
        };
        let row = serde_json::to_value(&summary.machines[0]).unwrap();
        assert_eq!(keys(&row), documented("Machine row"));
        let snapshot = Snapshot {
            v: EVENT_VERSION,
            run_id: "r".into(),
            status: Status::Running,
            pid: 1,
            command: "c".into(),
            started_unix_ms: 0,
            elapsed_ms: 0,
            job: Job::default(),
            machines: vec![],
            problems: 0,
            exit: None,
            xcom_exit: None,
        };
        let value = serde_json::to_value(snapshot).unwrap();
        assert_eq!(keys(&value), documented("Snapshot"));
        assert_eq!(keys(&value["job"]), documented("Snapshot job"));
    }

    #[test]
    fn every_machine_reason_xcom_gives_is_documented() {
        for reason in MACHINE_REASONS {
            assert!(
                SPEC.contains(&format!("| `{reason}` |")),
                "events.md does not list the reason '{reason}'"
            );
        }
    }

    #[test]
    fn every_file_of_a_run_directory_is_documented() {
        for file in crate::live::rundir::FILES {
            assert!(
                SPEC.contains(&format!("`{file}`")),
                "events.md does not name the file '{file}'"
            );
        }
    }
}
