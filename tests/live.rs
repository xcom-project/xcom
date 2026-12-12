#![cfg(target_os = "linux")]
//! Fail loudly, the live view and the event stream, through the real binary
//! (`docs/live-view.md`, `docs/spec/events.md`).

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{Scratch, XCOM};
use serde_json::Value;

const SPEC: &str = include_str!("../docs/spec/events.md");

/// A fake rustc: `lose` kills its own agent, `slow` takes half a second.
const FAKE_RUSTC: &str = r#"
on_worker() { tr '\0' ' ' </proc/$PPID/cmdline | grep -q ' worker --stdio'; }
case "$FAKE_RUSTC" in
  lose) on_worker && { sleep 0.5; kill -KILL $PPID; while :; do sleep 0.1; done; } ;;
  slow) sleep 0.5 ;;
esac
exit 0
"#;

/// A home with its own state directory.
struct Home {
    dir: Scratch,
}

impl Home {
    fn new(name: &str) -> Home {
        let home = Home {
            dir: Scratch::new(name),
        };
        std::fs::create_dir_all(home.work()).unwrap();
        std::fs::create_dir_all(home.dir.path().join("home")).unwrap();
        home
    }

    /// The directory the runs start in: not the home directory, and not above it.
    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.work().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        path
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn xcom(&self, args: &[&str]) -> Command {
        let mut command = Command::new(XCOM);
        command
            .args(args)
            .current_dir(self.work())
            .env("XCOM_STATE_DIR", self.state())
            .env("HOME", self.dir.path().join("home"))
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XCOM_WORKER_SOURCE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("NO_COLOR")
            .env_remove("XCOM_DETACHED_RUN");
        command
    }

    fn id(&self) -> String {
        let out = self.xcom(&["id"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn trust(&self, id: &str, name: &str, role: &str) {
        let status = self
            .xcom(&["trust", "add", id, "--name", name, "--role", role])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Run directories, oldest first.
    fn runs(&self) -> Vec<PathBuf> {
        let mut runs: Vec<PathBuf> = std::fs::read_dir(self.state().join("runs"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        runs.sort();
        runs
    }

    fn newest_events(&self) -> Vec<Value> {
        let run = self.runs().pop().expect("no run directory");
        events_in(&run)
    }
}

fn events_in(run: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(run.join("events.ndjson")).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// A real `xcom serve` on loopback, with its own state.
struct Worker {
    _home: Home,
    child: Child,
    port: u16,
}

impl Worker {
    /// A worker that trusts `home`, or one that trusts nobody.
    fn start(name: &str, trusts: Option<&Home>) -> Worker {
        let worker = Home::new(name);
        if let Some(home) = trusts {
            worker.trust(&home.id(), "home", "home");
        }
        let mut child = worker
            .xcom(&["serve", "--listen", "127.0.0.1:0", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let listening: Value = serde_json::from_str(&line).unwrap();
        let port = listening["listening"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        Worker {
            _home: worker,
            child,
            port,
        }
    }

    fn id(&self) -> String {
        self._home.id()
    }

    fn spec(&self) -> String {
        format!("tls:127.0.0.1:{}", self.port)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A home that has paired a worker, and the worker, which has not paired
/// the home: the worker refuses it.
fn refusing_worker(name: &str) -> (Home, Worker) {
    let home = Home::new(name);
    let worker = Worker::start(&format!("{name}-worker"), None);
    home.trust(&worker.id(), "lab-2", "worker");
    (home, worker)
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

// ---------- fail loudly ----------

#[test]
fn a_named_worker_that_refused_this_machine_fails_the_run_before_it_starts() {
    let (home, worker) = refusing_worker("refused");
    let marker = home.work().join("ran");
    let command = format!("touch {}", marker.display());
    let out = home
        .xcom(&[
            "run",
            "--workers",
            &worker.spec(),
            "--",
            "sh",
            "-c",
            &command,
        ])
        .output()
        .unwrap();
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(69), "{stderr}");
    assert!(!marker.exists(), "the command ran: {stderr}");
    assert!(stderr.contains("cannot be used"), "{stderr}");
    assert!(stderr.contains("refused this machine"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "xcom trust add {} --name NAME --role home",
            home.id()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("--fallback-home"), "{stderr}");
    let events = home.newest_events();
    let machine = events.iter().find(|e| e["event"] == "machine").unwrap();
    assert_eq!(machine["state"], "refused");
    assert_eq!(machine["reason"], "refused");
    let last = events.last().unwrap();
    assert_eq!(
        (
            last["event"].as_str(),
            last["ran"].clone(),
            last["xcom_exit"].clone()
        ),
        (Some("run_ended"), false.into(), 69.into())
    );
    assert!(home.runs().pop().unwrap().join("summary.json").exists());
}

#[test]
fn fallback_home_runs_the_command_at_home_and_the_summary_says_the_worker_was_refused() {
    let (home, worker) = refusing_worker("fallback");
    let marker = home.work().join("ran");
    let command = format!("touch {}", marker.display());
    let out = home
        .xcom(&[
            "run",
            "--workers",
            &worker.spec(),
            "--fallback-home",
            "--",
            "sh",
            "-c",
            &command,
        ])
        .output()
        .unwrap();
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(marker.exists(), "{stderr}");
    assert!(stderr.contains("REFUSED"), "{stderr}");
    assert!(
        stderr.contains("  to fix it: On the worker run: xcom trust add"),
        "{stderr}"
    );
    assert!(
        stderr.contains("1 worker problem. Add --strict"),
        "{stderr}"
    );
}

#[test]
fn strict_makes_a_successful_run_with_a_worker_problem_exit_69_and_leaves_a_failed_command_alone() {
    let (home, worker) = refusing_worker("strict");
    let spec = worker.spec();
    let args = [
        "run",
        "--workers",
        &spec,
        "--fallback-home",
        "--strict",
        "--",
    ];
    let ok = home.xcom(&args).args(["true"]).output().unwrap();
    assert_eq!(ok.status.code(), Some(69), "{}", stderr_of(&ok));
    assert!(
        stderr_of(&ok).contains("--strict made this run exit 69"),
        "{}",
        stderr_of(&ok)
    );
    let failed = home
        .xcom(&args)
        .args(["sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(7), "{}", stderr_of(&failed));
}

#[test]
fn a_clean_run_says_nothing_extra_on_standard_error() {
    let home = Home::new("clean");
    let out = home
        .xcom(&[
            "run",
            "--workers",
            "loopback",
            "--",
            "sh",
            "-c",
            "echo hi >&2",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stderr_of(&out), "hi\n");
}

fn losing_command(home: &Home) -> Vec<String> {
    let rustc = home.script("rustc", FAKE_RUSTC);
    [
        "run",
        "--workers",
        "loopback:lab-2",
        "--place",
        "remote",
        "--",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(
        [
            XCOM,
            "exec",
            "--",
            rustc.to_str().unwrap(),
            "--crate-type",
            "lib",
        ]
        .map(String::from),
    )
    .collect()
}

#[test]
fn a_worker_lost_mid_run_is_said_at_once_and_has_a_summary_row_with_its_reruns() {
    let home = Home::new("lost");
    let args = losing_command(&home);
    let out = home
        .xcom(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .env("FAKE_RUSTC", "lose")
        .output()
        .unwrap();
    let stderr = stderr_of(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let loud = "xcom: worker lab-2 LOST (agent_exit); 1 process there runs again at home.";
    let at = stderr
        .find(loud)
        .unwrap_or_else(|| panic!("no loud line in: {stderr}"));
    let summary_at = stderr.find("ended in").expect("no summary");
    assert!(
        at < summary_at,
        "the loud line comes when it happens, before the summary: {stderr}"
    );
    let row = stderr.lines().find(|l| l.starts_with("  lab-2")).unwrap();
    assert!(row.contains("LOST"), "{row}");
    assert!(row.contains("lost (agent_exit)"), "{row}");
    assert!(
        stderr.contains("xcom: 1 worker problem. Add --strict to make a run like this exit 69."),
        "{stderr}"
    );

    let events = home.newest_events();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    for kind in ["machine", "process_rerun", "process_exited", "run_ended"] {
        assert!(kinds.contains(&kind), "{kind} missing in {kinds:?}");
    }
    let rerun = events
        .iter()
        .find(|e| e["event"] == "process_rerun")
        .unwrap();
    assert_eq!(
        (rerun["worker"].as_str(), rerun["rerun_reason"].as_str()),
        (Some("lab-2"), Some("agent_exit"))
    );
    let end = events.last().unwrap();
    assert_eq!(end["problems"], 1);
    let lab = end["summary"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "lab-2")
        .unwrap();
    assert_eq!(
        (lab["state"].as_str(), lab["reran"].clone()),
        (Some("lost"), 1.into())
    );
}

#[test]
fn the_machine_event_of_a_lost_worker_names_its_transport_and_slots() {
    let home = Home::new("lost-event");
    let args = losing_command(&home);
    home.xcom(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .env("FAKE_RUSTC", "lose")
        .stderr(Stdio::null())
        .status()
        .unwrap();
    let events = home.newest_events();
    let lost = events
        .iter()
        .find(|e| e["event"] == "machine" && e["state"] == "lost")
        .expect("a machine event for the loss");
    assert_eq!(lost["transport"], "loopback");
    assert!(lost["slots"].as_u64().is_some_and(|n| n > 0), "{lost}");
}

#[test]
fn strict_fails_a_run_whose_worker_was_lost_and_the_default_does_not() {
    let home = Home::new("lost-strict");
    let args = losing_command(&home);
    let mut with_strict = args.clone();
    with_strict.insert(1, "--strict".into());
    let out = home
        .xcom(&with_strict.iter().map(String::as_str).collect::<Vec<_>>())
        .env("FAKE_RUSTC", "lose")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(69), "{}", stderr_of(&out));
}

/// The command stops its own run's agent and ends, so the run is left
/// waiting for an agent that cannot exit. It writes `ready` when it is done.
const STOP_AGENT: &str = r#"
kill -STOP $(pgrep -P $PPID -f 'worker --stdi[o]')
: > ready
exit 0
"#;

/// Waits for `child` for at most `limit`; kills it and says so if it is
/// still running.
fn wait_within(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// The run's summary, which says the run is over.
fn newest_summary(home: &Home) -> Value {
    let run = home.runs().pop().expect("no run directory");
    let text = std::fs::read_to_string(run.join("summary.json"))
        .unwrap_or_else(|e| panic!("no summary.json: {e}"));
    serde_json::from_str(&text).unwrap()
}

fn start_run_with_stopped_agent(home: &Home) -> Child {
    start_run_with_stopped_agent_and(home, &[], Stdio::null())
}

fn start_run_with_stopped_agent_and(home: &Home, flags: &[&str], stderr: Stdio) -> Child {
    let stop = home.script("stop-agent", STOP_AGENT);
    let mut args = vec!["run", "--workers", "loopback:stuck", "--place", "remote"];
    args.extend(flags);
    args.extend(["--", stop.to_str().unwrap()]);
    home.xcom(&args)
        .stdout(Stdio::null())
        .stderr(stderr)
        .spawn()
        .unwrap()
}

#[test]
fn an_agent_that_does_not_exit_cannot_hold_the_end_of_the_run() {
    let home = Home::new("stuck-agent");
    let mut run = start_run_with_stopped_agent(&home);
    let status = wait_within(&mut run, Duration::from_secs(30))
        .expect("xcom run was still alive 30 s after its command ended");
    assert_eq!(status.code(), Some(0));
    let summary = newest_summary(&home);
    let stuck = summary["summary"]["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "stuck")
        .unwrap();
    assert_eq!(
        (stuck["state"].as_str(), stuck["reason"].as_str()),
        (Some("lost"), Some("shutdown_timeout"))
    );
    assert_eq!(summary["problems"], 1);
}

#[test]
fn strict_does_not_fail_a_run_for_an_agent_that_only_failed_to_end_in_time() {
    let home = Home::new("stuck-agent-strict");
    let mut run = start_run_with_stopped_agent_and(&home, &["--strict"], Stdio::piped());
    let status = wait_within(&mut run, Duration::from_secs(30))
        .expect("xcom run was still alive 30 s after its command ended");
    assert_eq!(status.code(), Some(0), "every process finished correctly");
    let summary = newest_summary(&home);
    assert_eq!(summary["problems"], 1, "the stuck agent is still reported");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut run.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(
        stderr.contains("1 worker problem; a worker that only failed to end in time"),
        "{stderr}"
    );
}

#[test]
fn a_signal_after_the_command_ended_ends_the_run_at_once() {
    let home = Home::new("stuck-agent-signal");
    let mut run = start_run_with_stopped_agent(&home);
    let ready = home.work().join("ready");
    let until = Instant::now() + Duration::from_secs(20);
    while !ready.exists() {
        assert!(
            Instant::now() < until,
            "the command never stopped the agent"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(500));
    let signalled = Instant::now();
    xcom::signals::send(run.id(), libc::SIGTERM).unwrap();
    let ended = wait_within(&mut run, Duration::from_secs(5));
    assert!(
        ended.is_some(),
        "SIGTERM did not end the run within 5 s ({:?})",
        signalled.elapsed()
    );
    newest_summary(&home);
}

/// A fake rustc that outlives the command: `lose` kills its own agent first,
/// so its stub reruns it at home.
const LINGERING_RUSTC: &str = r#"
on_worker() { tr '\0' ' ' </proc/$PPID/cmdline | grep -q ' worker --stdio'; }
[ "$FAKE_RUSTC" = lose ] && on_worker && { sleep 0.5; kill -KILL $PPID; while :; do sleep 0.1; done; }
sleep 5
exit 0
"#;

/// Runs a command that starts one process through xcom and ends while the
/// process still runs. Returns the run's events and what `xcom top --json`
/// says of the run afterwards.
fn run_that_leaves_a_process_running(home: &Home, place: &str, fake: &str) -> (Vec<Value>, Value) {
    let rustc = home.script("rustc", LINGERING_RUSTC);
    let drive = home.script(
        "drive",
        &format!(
            "{XCOM} exec -- {} --crate-type lib &\nsleep 2\nexit 3\n",
            rustc.display()
        ),
    );
    let log = home.work().join("xcom.jsonl");
    let status = home
        .xcom(&[
            "run",
            "--workers",
            "loopback:lab-1",
            "--place",
            place,
            "--log",
            log.to_str().unwrap(),
            "--",
            drive.to_str().unwrap(),
        ])
        .env("FAKE_RUSTC", fake)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(3));
    let lines = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        lines.lines().count(),
        1,
        "one log line for the process: {lines}"
    );
    let events = home.newest_events();
    let run = home.runs().pop().unwrap();
    let run_id = run.file_name().unwrap().to_str().unwrap().to_string();
    let top = top_json(home, Some(&run_id)).expect("xcom top answers for the ended run");
    (events, top)
}

/// Every process the run queued has `process_exited` before `run_ended`, and
/// the run's snapshot has none running.
fn assert_nothing_left_running(events: &[Value], top: &Value) {
    let position = |kind: &str, id: &Value| {
        events
            .iter()
            .position(|e| e["event"] == kind && (e["id"] == *id || kind == "run_ended"))
    };
    let queued: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"] == "process_queued")
        .map(|e| &e["id"])
        .collect();
    assert!(!queued.is_empty(), "no process was queued");
    let ended = position("run_ended", &Value::Null).unwrap();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    for id in queued {
        let exited = position("process_exited", id);
        assert!(
            exited.is_some_and(|at| at < ended),
            "process {id} has no process_exited before run_ended: {kinds:?}"
        );
    }
    assert_eq!(top["status"], "ended");
    assert_eq!(top["job"]["running"], 0, "{top}");
}

#[test]
fn a_process_still_placed_on_a_worker_at_the_end_of_the_run_is_said_to_have_exited() {
    let home = Home::new("left-remote");
    let (events, top) = run_that_leaves_a_process_running(&home, "remote", "");
    assert_nothing_left_running(&events, &top);
}

#[test]
fn a_process_still_running_at_home_at_the_end_of_the_run_is_said_to_have_exited() {
    let home = Home::new("left-home");
    let (events, top) = run_that_leaves_a_process_running(&home, "home", "");
    assert_nothing_left_running(&events, &top);
}

#[test]
fn a_rerun_still_running_at_the_end_of_the_run_is_said_to_have_exited() {
    let home = Home::new("left-rerun");
    let (events, top) = run_that_leaves_a_process_running(&home, "remote", "lose");
    assert!(events.iter().any(|e| e["event"] == "process_rerun"));
    assert_nothing_left_running(&events, &top);
}

// ---------- the event stream ----------

/// The first cell of each table row in the spec section `heading`.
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

fn run_two_workers(home: &Home, extra: &[&str]) -> Output {
    let rustc = home.script("rustc", FAKE_RUSTC);
    let unit = format!(
        "{x} exec -- {r} --crate-name a --crate-type lib & \
         {x} exec -- {r} --crate-name b --crate-type lib & \
         {x} exec -- {r} --crate-name c --crate-type lib & \
         {x} exec -- {r} --crate-name d --crate-type lib & wait",
        x = XCOM,
        r = rustc.display()
    );
    let mut args = vec![
        "run",
        "--workers",
        "loopback:lab-1,loopback:lab-2",
        "--place",
        "remote",
    ];
    args.extend_from_slice(extra);
    args.extend(["--", "sh", "-c", &unit]);
    home.xcom(&args).env("FAKE_RUSTC", "slow").output().unwrap()
}

#[test]
fn the_events_of_a_two_worker_run_are_valid_ordered_and_complete() {
    let home = Home::new("two");
    let out = run_two_workers(&home, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let events = home.newest_events();

    // Every line: the version first, then a number with no gaps.
    let text = std::fs::read_to_string(home.runs().pop().unwrap().join("events.ndjson")).unwrap();
    assert!(
        text.lines().all(|l| l.starts_with("{\"v\":1,\"seq\":")),
        "{text}"
    );
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());

    // Every kind and key is in the spec.
    let kinds = documented("Events");
    let common = documented("Common fields");
    for event in &events {
        let kind = event["event"].as_str().unwrap();
        assert!(kinds.contains(kind), "undocumented event '{kind}'");
        let keys: BTreeSet<String> = event.as_object().unwrap().keys().cloned().collect();
        let own: BTreeSet<String> = keys.difference(&common).cloned().collect();
        assert_eq!(own, documented(kind), "keys of '{kind}'");
    }

    // The run is framed, and each of the 4 processes has its whole life.
    assert_eq!(events[0]["event"], "run_started");
    assert_eq!(events.last().unwrap()["event"], "run_ended");
    assert!(events.iter().any(|e| e["event"] == "command_started"));
    let connected: BTreeSet<&str> = events
        .iter()
        .filter(|e| e["event"] == "machine" && e["state"] == "connected")
        .map(|e| e["machine"].as_str().unwrap())
        .collect();
    assert_eq!(connected, BTreeSet::from(["lab-1", "lab-2"]));
    for id in 1..=4u64 {
        let life: Vec<&str> = events
            .iter()
            .filter(|e| e["id"] == id)
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            life.first(),
            Some(&"process_queued"),
            "process {id}: {life:?}"
        );
        assert_eq!(
            life.last(),
            Some(&"process_exited"),
            "process {id}: {life:?}"
        );
        assert!(
            life.contains(&"process_placed") && life.contains(&"process_started"),
            "{life:?}"
        );
    }

    // Work went to a worker, and the end names both. Placement may give all
    // four to one of them, so which one is not asserted.
    let used: BTreeSet<&str> = events
        .iter()
        .filter(|e| e["event"] == "process_placed")
        .filter_map(|e| e["worker"].as_str())
        .collect();
    assert!(
        !used.is_empty() && used.is_subset(&connected),
        "{used:?} in {events:#?}"
    );
    let end = events.last().unwrap();
    assert_eq!(
        (
            end["ran"].clone(),
            end["exit"].clone(),
            end["problems"].clone()
        ),
        (true.into(), 0.into(), 0.into())
    );
    let rows = end["summary"]["machines"].as_array().unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["home", "lab-1", "lab-2"]);
    let placed: u64 = rows.iter().map(|r| r["placed"].as_u64().unwrap()).sum();
    assert_eq!(placed, 4);
}

#[test]
fn events_to_standard_output_leave_it_to_the_events_and_the_command_writes_to_standard_error() {
    let home = Home::new("dash");
    let out = home
        .xcom(&[
            "run",
            "--workers",
            "loopback",
            "--events",
            "-",
            "--",
            "sh",
            "-c",
            "echo from-command",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.first().unwrap()["event"], "run_started");
    assert_eq!(lines.last().unwrap()["event"], "run_ended");
    assert!(!stdout.contains("from-command"), "{stdout}");
    assert_eq!(stderr_of(&out), "from-command\n");
    let copy: Vec<Value> = home.newest_events();
    assert_eq!(copy, lines, "the run directory holds the same events");
}

#[test]
fn events_to_a_file_are_a_copy_of_the_run_directorys() {
    let home = Home::new("file");
    let file = home.work().join("copy.ndjson");
    let out = home
        .xcom(&[
            "run",
            "--workers",
            "loopback",
            "--events",
            file.to_str().unwrap(),
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        std::fs::read_to_string(home.runs().pop().unwrap().join("events.ndjson")).unwrap()
    );
}

#[test]
fn an_events_file_that_cannot_be_made_ends_the_run_with_the_reason() {
    let home = Home::new("badfile");
    let out = home
        .xcom(&["run", "--events", "/nonexistent-dir/e.ndjson", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(
        stderr_of(&out).contains("cannot create the events file /nonexistent-dir/e.ndjson"),
        "{}",
        stderr_of(&out)
    );
}

// ---------- the live view ----------

/// A pseudo-terminal pair, 100 columns by 30 rows.
fn pty() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (0, 0);
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills the two descriptors; the null pointers mean "no
    // name and no termios".
    let made = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &size,
        )
    };
    assert_eq!(made, 0, "openpty failed");
    // SAFETY: both are fresh descriptors that nothing else owns.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

/// What a run wrote to a terminal and to a pipe.
struct Seen {
    terminal: String,
    stdout: String,
    code: Option<i32>,
}

/// Runs `xcom run` with standard error on a pty and standard output on a pipe.
fn on_a_terminal(home: &Home, env: &[(&str, &str)], args: &[&str]) -> Seen {
    let (master, slave) = pty();
    let mut command = home.xcom(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(slave))
        .spawn()
        .unwrap();
    // The Command holds the slave in its stderr until it is dropped.
    drop(command);
    let mut terminal = std::fs::File::from(master);
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        // EIO, or end of file, once the last holder of the slave has gone.
        while let Ok(n) = terminal.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        bytes
    });
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let status = child.wait().unwrap();
    let terminal = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    Seen {
        terminal,
        stdout,
        code: status.code(),
    }
}

const SLOW_COMMAND: [&str; 4] = [
    "--",
    "sh",
    "-c",
    "echo to-stdout; echo to-stderr >&2; sleep 1.5; echo done",
];

fn slow(args: &mut Vec<&'static str>) {
    args.extend(SLOW_COMMAND);
}

#[test]
fn the_status_block_goes_to_the_terminal_on_standard_error_and_never_to_standard_output() {
    let home = Home::new("pty");
    let mut args = vec!["run", "--workers", "loopback:lab-1"];
    slow(&mut args);
    let seen = on_a_terminal(&home, &[("TERM", "xterm-256color")], &args);
    assert_eq!(seen.code, Some(0), "{:?}", seen.terminal);
    assert_eq!(seen.stdout, "to-stdout\ndone\n");
    assert!(
        !seen.stdout.contains('\x1b'),
        "an escape sequence reached standard output"
    );
    let screen = &seen.terminal;
    assert!(
        screen.contains("\x1b[1;") && screen.contains("r\x1b8"),
        "no scroll region: {screen:?}"
    );
    for word in ["MACHINE", "lab-1", "jobs", "to-stderr"] {
        assert!(
            screen.contains(word),
            "'{word}' not on the terminal: {screen:?}"
        );
    }
    assert!(
        screen.contains("\x1b[32m") || screen.contains("\x1b[2m"),
        "no colour on a colour terminal"
    );
    assert!(
        screen.contains("\x1b[r"),
        "the region was not given back: {screen:?}"
    );
    assert!(
        screen.contains("ended in"),
        "no summary on a terminal: {screen:?}"
    );
}

#[test]
fn without_a_terminal_there_is_no_block_and_no_escape_sequence() {
    let home = Home::new("nopty");
    let out = home
        .xcom(&[
            "run",
            "--workers",
            "loopback:lab-1",
            "--",
            "sh",
            "-c",
            "sleep 0.7; echo done",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let stderr = stderr_of(&out);
    assert!(!stderr.contains('\x1b'), "{stderr:?}");
    assert!(!stderr.contains("MACHINE"), "{stderr:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
}

#[test]
fn no_color_keeps_the_block_and_drops_colour_and_motion() {
    let home = Home::new("nocolor");
    let mut args = vec!["run", "--workers", "loopback:lab-1"];
    slow(&mut args);
    let seen = on_a_terminal(&home, &[("TERM", "xterm"), ("NO_COLOR", "1")], &args);
    assert_eq!(seen.code, Some(0));
    let screen = &seen.terminal;
    assert!(
        screen.contains("MACHINE") && screen.contains("\x1b[1;"),
        "{screen:?}"
    );
    for colour in ["\x1b[32m", "\x1b[33m", "\x1b[1;31m", "\x1b[2m", "\x1b[1m"] {
        assert!(!screen.contains(colour), "{colour:?} with NO_COLOR set");
    }
    assert!(
        !screen.contains("running |") && !screen.contains("running /"),
        "a spinner turned"
    );
}

#[test]
fn a_dumb_terminal_gets_no_cursor_movement() {
    let home = Home::new("dumb");
    let mut args = vec!["run", "--workers", "loopback:lab-1"];
    slow(&mut args);
    let seen = on_a_terminal(&home, &[("TERM", "dumb")], &args);
    assert_eq!(seen.code, Some(0));
    assert!(!seen.terminal.contains("\x1b[1;"), "{:?}", seen.terminal);
    assert!(!seen.terminal.contains("\x1b7"), "{:?}", seen.terminal);
}

#[test]
fn quiet_hides_the_block_and_the_clean_summary_on_a_terminal() {
    let home = Home::new("quiet");
    let mut args = vec!["run", "--quiet", "--workers", "loopback:lab-1"];
    slow(&mut args);
    let seen = on_a_terminal(&home, &[("TERM", "xterm")], &args);
    assert_eq!(seen.code, Some(0));
    assert!(
        !seen.terminal.contains("MACHINE") && !seen.terminal.contains("ended in"),
        "{:?}",
        seen.terminal
    );
}

// ---------- xcom top ----------

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn top_json(home: &Home, run: Option<&str>) -> Option<Value> {
    let mut args = vec!["top", "--json"];
    args.extend(run);
    let out = home.xcom(&args).output().unwrap();
    out.status
        .success()
        .then(|| serde_json::from_slice(&out.stdout).unwrap())
}

#[test]
fn top_attaches_to_a_live_run_lists_its_machines_and_still_answers_after_it_ends() {
    let home = Home::new("top");
    let mut run = home
        .xcom(&[
            "run",
            "--workers",
            "loopback:lab-1,loopback:lab-2",
            "--",
            "sh",
            "-c",
            "sleep 3",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let live = wait_for("a running run in xcom top", || {
        top_json(&home, None).filter(|s| s["status"] == "running")
    });
    let names: Vec<&str> = live["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["home", "lab-1", "lab-2"], "{live}");
    assert_eq!(live["machines"][1]["state"], "connected");
    assert_eq!(live["command"], "sh");
    assert_eq!(live["v"], 1);

    let plain = home.xcom(&["top"]).output().unwrap();
    let screen = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain.status.success() && screen.contains("lab-1") && screen.contains("lab-2"),
        "{screen}"
    );
    assert!(!screen.contains('\x1b'), "{screen:?}");

    assert!(run.wait().unwrap().success());
    let id = live["run_id"].as_str().unwrap();
    let ended = top_json(&home, Some(id)).unwrap();
    assert_eq!(ended["status"], "ended");
    assert_eq!(ended["exit"], 0);
    assert!(
        home.xcom(&["top", "--json", "1999"])
            .output()
            .unwrap()
            .status
            .code()
            == Some(1)
    );
}

#[test]
fn top_says_a_run_whose_process_vanished_died() {
    let home = Home::new("died");
    let mut run = home
        .xcom(&["run", "--workers", "loopback", "--", "sh", "-c", "sleep 30"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("a running run", || {
        top_json(&home, None).filter(|s| s["status"] == "running")
    });
    // SIGKILL leaves no end event; the sleep is orphaned and ends on its own.
    run.kill().unwrap();
    run.wait().unwrap();
    let dead = wait_for("died", || {
        top_json(&home, None).filter(|s| s["status"] == "died")
    });
    assert_eq!(dead["xcom_exit"], Value::Null);
}

#[test]
fn top_with_no_run_says_how_to_start_one() {
    let home = Home::new("norun");
    let out = home.xcom(&["top"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr_of(&out).contains("xcom run -- COMMAND"),
        "{}",
        stderr_of(&out)
    );
}

// ---------- detached runs ----------

#[test]
fn a_detached_run_returns_its_id_once_the_command_started_and_keeps_its_output() {
    let home = Home::new("detach");
    let started = Instant::now();
    let out = home
        .xcom(&[
            "run",
            "--detach",
            "--workers",
            "loopback:lab-1",
            "--",
            "sh",
            "-c",
            "sleep 1; echo from-detached",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr_of(&out));
    assert!(started.elapsed() < Duration::from_secs(10));
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert!(xcom::live::rundir::is_unguessable_id(&id), "{id}");
    let live = top_json(&home, Some(&id)).unwrap();
    assert!(
        ["running", "ended"].contains(&live["status"].as_str().unwrap()),
        "{live}"
    );
    wait_for("the detached run to end", || {
        top_json(&home, Some(&id)).filter(|s| s["status"] == "ended")
    });
    let dir = home.state().join("runs").join(&id);
    assert_eq!(
        std::fs::read_to_string(dir.join("stdout.log")).unwrap(),
        "from-detached\n"
    );
    let start: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("start.json")).unwrap()).unwrap();
    assert_eq!(start["detached"], true);
    assert_eq!(start["run_id"], id.as_str());
    assert!(start["argv"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == "--detach"));
    assert!(dir.join("pid").exists() && dir.join("summary.json").exists());
}

#[test]
fn a_detached_run_that_cannot_start_reports_the_failure_and_prints_no_id() {
    let (home, worker) = refusing_worker("detach-refused");
    let out = home
        .xcom(&["run", "--detach", "--workers", &worker.spec(), "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(69), "{}", stderr_of(&out));
    assert!(out.stdout.is_empty(), "{:?}", out.stdout);
    assert!(
        stderr_of(&out).contains("refused this machine"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn detach_with_events_to_standard_output_is_refused_with_the_way_out() {
    let home = Home::new("detach-dash");
    let out = home
        .xcom(&["run", "--detach", "--events", "-", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(
        stderr_of(&out).contains("Give --events a FILE"),
        "{}",
        stderr_of(&out)
    );
}
