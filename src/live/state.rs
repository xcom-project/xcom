//! The state of a run, folded from its events. The status block, the end
//! summary, `xcom top` and the summary file are all views of this one fold,
//! so none of them knows a fact that another lacks.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use super::event::{Body, Event, LinkState, Summary, EVENT_VERSION, SHUTDOWN_TIMEOUT};

/// The window of a live rate.
const RATE_WINDOW_MS: u64 = 10_000;

/// `xcom run` exits with this when a worker problem stops the run, or under
/// `--strict` fails a run whose command succeeded. 69 is `EX_UNAVAILABLE`.
pub const EXIT_WORKER_PROBLEM: i32 = 69;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowState {
    Connected,
    Busy,
    Lost,
    Refused,
    LeftOut,
}

impl RowState {
    pub fn is_problem(self) -> bool {
        matches!(self, RowState::Lost | RowState::Refused | RowState::LeftOut)
    }
}

/// One machine as the views show it, and as the spec's "Machine row".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineRow {
    pub name: String,
    pub kind: String,
    pub state: RowState,
    pub transport: Option<String>,
    pub slots: Option<u32>,
    pub running: u32,
    pub placed: u32,
    pub done: u32,
    pub failed: u32,
    pub reran: u32,
    pub rerun_in: u32,
    pub peak: u32,
    pub busy_ms: u64,
    pub work_ms: u64,
    pub per_s: f64,
    pub reason: Option<String>,
    pub why: Option<String>,
    pub fix: Option<String>,
    pub unused: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Starting,
    Running,
    Ended,
    Died,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub running: u32,
    pub done: u32,
    pub queued: u32,
    pub at_home: u32,
    pub remote: u32,
    pub reruns: u32,
    pub per_s: f64,
}

/// What `xcom top --json` prints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub v: u32,
    pub run_id: String,
    pub status: Status,
    pub pid: u32,
    pub command: String,
    pub started_unix_ms: u64,
    pub elapsed_ms: u64,
    pub job: Job,
    pub machines: Vec<MachineRow>,
    pub problems: u32,
    pub exit: Option<i32>,
    pub xcom_exit: Option<i32>,
}

struct Machine {
    name: String,
    home: bool,
    transport: Option<String>,
    slots: Option<u32>,
    link: LinkState,
    reason: Option<String>,
    /// A `machine` event once said this worker was not connected for a
    /// reason other than `shutdown_timeout`. Kept when a later event gives
    /// another reason, so a late timeout cannot hide it from `--strict`.
    strict_fault: bool,
    /// A `machine` event said this worker did not end in time.
    timed_out: bool,
    /// Processes of this worker that ended with no exit and no signal, and
    /// not by a rerun: the end of the run wrote them while they were placed.
    unfinished: u32,
    why: Option<String>,
    fix: Option<String>,
    running: u32,
    placed: u32,
    done: u32,
    failed: u32,
    reran: u32,
    rerun_in: u32,
    peak: u32,
    busy_ms: u64,
    busy_since: Option<u64>,
    work_ms: u64,
    finished: VecDeque<u64>,
}

impl Machine {
    fn fails_strict(&self) -> bool {
        self.strict_fault || self.reran > 0 || (self.timed_out && self.unfinished > 0)
    }

    fn new(name: &str, home: bool) -> Self {
        Machine {
            name: name.to_string(),
            home,
            transport: None,
            slots: None,
            link: LinkState::Connected,
            reason: None,
            strict_fault: false,
            timed_out: false,
            unfinished: 0,
            why: None,
            fix: None,
            running: 0,
            placed: 0,
            done: 0,
            failed: 0,
            reran: 0,
            rerun_in: 0,
            peak: 0,
            busy_ms: 0,
            busy_since: None,
            work_ms: 0,
            finished: VecDeque::new(),
        }
    }

    fn begin(&mut self, ts: u64) {
        self.running += 1;
        self.peak = self.peak.max(self.running);
        if self.running == 1 {
            self.busy_since = Some(ts);
        }
    }

    fn end(&mut self, ts: u64) {
        self.running = self.running.saturating_sub(1);
        if self.running == 0 {
            self.close_busy(ts);
        }
    }

    fn close_busy(&mut self, ts: u64) {
        if let Some(since) = self.busy_since.take() {
            self.busy_ms += ts.saturating_sub(since);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Running,
}

struct Proc {
    phase: Phase,
    at: usize,
}

struct Ended {
    ts: u64,
    exit: Option<i32>,
    xcom_exit: i32,
}

pub struct RunState {
    run_id: String,
    pid: u32,
    command: String,
    started_ms: u64,
    seen_start: bool,
    command_started: bool,
    ended: Option<Ended>,
    machines: Vec<Machine>,
    procs: HashMap<u64, Proc>,
    queued: u32,
    done: u32,
    reruns: u32,
    finished: VecDeque<u64>,
    /// Placement reasons of what stayed home, for the note of an unused worker.
    home_reasons: BTreeMap<String, u32>,
}

impl Default for RunState {
    fn default() -> Self {
        RunState {
            run_id: String::new(),
            pid: 0,
            command: String::new(),
            started_ms: 0,
            seen_start: false,
            command_started: false,
            ended: None,
            machines: vec![Machine::new("home", true)],
            procs: HashMap::new(),
            queued: 0,
            done: 0,
            reruns: 0,
            finished: VecDeque::new(),
            home_reasons: BTreeMap::new(),
        }
    }
}

impl RunState {
    /// Folds a whole events file. A trailing part with no newline is not a
    /// line yet and is left out.
    pub fn from_events_text(text: &str) -> Self {
        let mut state = RunState::default();
        let complete = text.rfind('\n').map_or("", |end| &text[..=end]);
        for event in complete.lines().filter_map(super::event::parse_line) {
            state.apply(&event);
        }
        state
    }

    pub fn apply(&mut self, event: &Event) {
        let ts = event.ts_ms;
        match &event.body {
            Body::RunStarted {
                run_id,
                pid,
                argv0,
                home_slots,
                ..
            } => self.on_run_started(run_id, *pid, argv0, *home_slots, ts),
            Body::Machine {
                machine,
                state,
                transport,
                slots,
                reason,
                why,
                fix,
            } => {
                let at = self.index_of(machine);
                let m = &mut self.machines[at];
                m.link = *state;
                m.transport = transport.clone().or(m.transport.take());
                m.slots = slots.or(m.slots);
                m.reason = Some(reason.clone());
                let lost = *state != LinkState::Connected;
                m.strict_fault |= lost && reason != SHUTDOWN_TIMEOUT;
                m.timed_out |= lost && reason == SHUTDOWN_TIMEOUT;
                m.why = why.clone();
                m.fix = fix.clone();
            }
            Body::CommandStarted { .. } => self.command_started = true,
            Body::ProcessQueued { id, .. } => {
                self.queued += 1;
                self.procs.insert(
                    *id,
                    Proc {
                        phase: Phase::Queued,
                        at: 0,
                    },
                );
            }
            Body::ProcessPlaced {
                id,
                placement,
                worker,
                reason,
            } => self.on_placed(*id, (placement.as_str(), worker), reason, ts),
            Body::ProcessStarted { .. } => {}
            Body::ProcessRerun { id, worker, .. } => self.on_rerun(*id, worker, ts),
            Body::ProcessExited {
                id,
                placement,
                worker,
                exit,
                signal,
                rerun,
                wall_ms,
                ..
            } => {
                let outcome = Outcome {
                    failed: exit.is_some_and(|c| c != 0) || signal.is_some(),
                    unfinished: exit.is_none() && signal.is_none() && !*rerun,
                    wall_ms: *wall_ms,
                };
                self.on_exited(*id, (placement.as_str(), worker), (*rerun, outcome), ts)
            }
            Body::RunEnded {
                exit, xcom_exit, ..
            } => {
                for m in &mut self.machines {
                    m.close_busy(ts);
                }
                self.ended = Some(Ended {
                    ts,
                    exit: *exit,
                    xcom_exit: *xcom_exit,
                });
            }
        }
    }

    fn on_run_started(&mut self, run_id: &str, pid: u32, argv0: &str, home_slots: u32, ts: u64) {
        self.run_id = run_id.to_string();
        self.pid = pid;
        self.command = argv0.to_string();
        self.started_ms = ts;
        self.seen_start = true;
        let home = &mut self.machines[0];
        home.slots = Some(home_slots);
        home.transport = None;
    }

    /// The machine named `name`, made as a connected worker when new.
    fn index_of(&mut self, name: &str) -> usize {
        if let Some(at) = self.machines.iter().position(|m| m.name == name) {
            return at;
        }
        self.machines.push(Machine::new(name, false));
        self.machines.len() - 1
    }

    fn machine_for(&mut self, (placement, worker): (&str, &Option<String>)) -> usize {
        match (placement, worker) {
            ("remote", Some(name)) => self.index_of(name),
            _ => 0,
        }
    }

    fn on_placed(&mut self, id: u64, at: (&str, &Option<String>), reason: &str, ts: u64) {
        let machine = self.machine_for(at);
        if let Some(proc) = self.procs.get(&id) {
            if proc.phase == Phase::Queued {
                self.queued = self.queued.saturating_sub(1);
            }
        }
        self.procs.insert(
            id,
            Proc {
                phase: Phase::Running,
                at: machine,
            },
        );
        let m = &mut self.machines[machine];
        m.placed += 1;
        m.begin(ts);
        if machine == 0 {
            *self.home_reasons.entry(reason.to_string()).or_default() += 1;
        }
    }

    fn on_rerun(&mut self, id: u64, worker: &str, ts: u64) {
        let from = self.index_of(worker);
        if let Some(proc) = self.procs.get_mut(&id) {
            proc.at = 0;
        }
        self.machines[from].end(ts);
        self.machines[from].reran += 1;
        self.machines[0].begin(ts);
        self.machines[0].rerun_in += 1;
        self.reruns += 1;
    }

    fn on_exited(&mut self, id: u64, at: (&str, &Option<String>), end: (bool, Outcome), ts: u64) {
        let (rerun, outcome) = end;
        let known = self.procs.remove(&id);
        let machine = match (&known, rerun) {
            (Some(proc), _) => proc.at,
            (None, true) => 0,
            (None, false) => self.machine_for(at),
        };
        if known.as_ref().is_some_and(|p| p.phase == Phase::Queued) {
            self.queued = self.queued.saturating_sub(1);
        }
        let m = &mut self.machines[machine];
        m.end(ts);
        m.done += 1;
        m.work_ms += outcome.wall_ms;
        if outcome.failed && !m.home {
            m.failed += 1;
        }
        if outcome.unfinished && !m.home {
            m.unfinished += 1;
        }
        m.finished.push_back(ts);
        while m.finished.front().is_some_and(|t| t + RATE_WINDOW_MS < ts) {
            m.finished.pop_front();
        }
        self.done += 1;
        self.finished.push_back(ts);
        while self
            .finished
            .front()
            .is_some_and(|t| t + RATE_WINDOW_MS < ts)
        {
            self.finished.pop_front();
        }
    }

    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }

    pub fn has_started(&self) -> bool {
        self.seen_start
    }

    pub fn has_command_started(&self) -> bool {
        self.command_started
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn problems(&self) -> u32 {
        let workers = self.machines.iter().filter(|m| !m.home);
        workers
            .filter(|m| m.link != LinkState::Connected || m.reran > 0)
            .count() as u32
    }

    /// The problems that `--strict` fails a run for: those of `problems`,
    /// less a worker whose only fault is that it did not end in time after
    /// the command had ended and every process had finished. That one is
    /// reported, not fatal. A worker lost for another reason first stays
    /// fatal, and so does one that did not end in time with a process
    /// unfinished.
    pub fn strict_problems(&self) -> u32 {
        let workers = self.machines.iter().filter(|m| !m.home);
        workers.filter(|m| m.fails_strict()).count() as u32
    }

    /// The final rows of the machines, for `run_ended`.
    pub fn summary(&self, now_ms: u64) -> Summary {
        Summary {
            machines: self.rows(now_ms),
        }
    }

    pub fn snapshot(&self, now_ms: u64, alive: bool) -> Snapshot {
        let status = match (&self.ended, alive, self.command_started) {
            (Some(_), _, _) => Status::Ended,
            (None, false, _) => Status::Died,
            (None, true, true) => Status::Running,
            (None, true, false) => Status::Starting,
        };
        let running: u32 = self.machines.iter().map(|m| m.running).sum();
        let at_home = self.machines[0].running;
        Snapshot {
            v: EVENT_VERSION,
            run_id: self.run_id.clone(),
            status,
            pid: self.pid,
            command: self.command.clone(),
            started_unix_ms: self.started_ms,
            elapsed_ms: self.end_of_time(now_ms).saturating_sub(self.started_ms),
            job: Job {
                running,
                done: self.done,
                queued: self.queued,
                at_home,
                remote: running - at_home,
                reruns: self.reruns,
                per_s: self.rate(&self.finished, self.done, now_ms),
            },
            machines: self.rows(now_ms),
            problems: self.problems(),
            exit: self.ended.as_ref().and_then(|e| e.exit),
            xcom_exit: self.ended.as_ref().map(|e| e.xcom_exit),
        }
    }

    fn end_of_time(&self, now_ms: u64) -> u64 {
        self.ended.as_ref().map_or(now_ms, |e| e.ts)
    }

    fn rate(&self, finished: &VecDeque<u64>, done: u32, now_ms: u64) -> f64 {
        let end = self.end_of_time(now_ms);
        let elapsed = end.saturating_sub(self.started_ms);
        let rate = if self.ended.is_some() {
            f64::from(done) / (elapsed.max(1) as f64 / 1000.0)
        } else {
            let window = RATE_WINDOW_MS.min(elapsed).max(1000);
            let recent = finished.iter().filter(|t| **t + window > end).count();
            recent as f64 / (window as f64 / 1000.0)
        };
        (rate * 100.0).round() / 100.0
    }

    fn rows(&self, now_ms: u64) -> Vec<MachineRow> {
        let end = self.end_of_time(now_ms);
        self.machines
            .iter()
            .map(|m| self.row_of(m, end, now_ms))
            .collect()
    }

    fn row_of(&self, m: &Machine, end: u64, now_ms: u64) -> MachineRow {
        let busy_now = m.busy_since.map_or(0, |since| end.saturating_sub(since));
        MachineRow {
            name: m.name.clone(),
            kind: if m.home { "home" } else { "worker" }.into(),
            state: row_state(m),
            transport: m.transport.clone(),
            slots: m.slots,
            running: m.running,
            placed: m.placed,
            done: m.done,
            failed: m.failed,
            reran: m.reran,
            rerun_in: m.rerun_in,
            peak: m.peak,
            busy_ms: m.busy_ms + busy_now,
            work_ms: m.work_ms,
            per_s: self.rate(&m.finished, m.done, now_ms),
            reason: m.reason.clone(),
            why: m.why.clone(),
            fix: m.fix.clone(),
            unused: self.unused_note(m),
        }
    }

    /// Why nothing was placed on a worker.
    fn unused_note(&self, m: &Machine) -> Option<String> {
        if m.home || m.placed > 0 {
            return None;
        }
        let note = match m.link {
            LinkState::Refused | LinkState::LeftOut => {
                m.why.clone().unwrap_or_else(|| "it was not used".into())
            }
            LinkState::Lost => "lost before any process was placed on it".into(),
            LinkState::Connected => self.stayed_home_note(),
        };
        Some(note)
    }

    fn stayed_home_note(&self) -> String {
        if self.home_reasons.is_empty() {
            return "no process asked to be placed".into();
        }
        let mut reasons: Vec<(&String, &u32)> = self.home_reasons.iter().collect();
        reasons.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let top: Vec<String> = reasons
            .iter()
            .take(3)
            .map(|(reason, n)| format!("{reason} {n}"))
            .collect();
        format!("everything stayed home: {}", top.join(", "))
    }
}

struct Outcome {
    failed: bool,
    /// No exit, no signal and no rerun: the run ended before it did.
    unfinished: bool,
    wall_ms: u64,
}

fn row_state(m: &Machine) -> RowState {
    match m.link {
        LinkState::Connected if m.running > 0 => RowState::Busy,
        LinkState::Connected => RowState::Connected,
        LinkState::Lost => RowState::Lost,
        LinkState::Refused => RowState::Refused,
        LinkState::LeftOut => RowState::LeftOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Feed {
        state: RunState,
        seq: u64,
    }

    impl Feed {
        fn new() -> Self {
            let mut feed = Feed {
                state: RunState::default(),
                seq: 0,
            };
            feed.at(
                1000,
                Body::RunStarted {
                    run_id: "r".into(),
                    pid: 1,
                    argv0: "cargo".into(),
                    home_slots: 4,
                    workers: "named".into(),
                    strict: false,
                    fallback_home: false,
                },
            );
            feed
        }

        fn at(&mut self, ts_ms: u64, body: Body) {
            self.seq += 1;
            self.state.apply(&Event {
                v: EVENT_VERSION,
                seq: self.seq,
                ts_ms,
                body,
            });
        }

        fn machine(&mut self, name: &str, state: LinkState, slots: Option<u32>) {
            self.at(
                1000,
                Body::Machine {
                    machine: name.into(),
                    state,
                    transport: Some("tls".into()),
                    slots,
                    reason: "x".into(),
                    why: Some("because".into()),
                    fix: None,
                },
            );
        }

        fn queue(&mut self, ts: u64, id: u64) {
            self.at(
                ts,
                Body::ProcessQueued {
                    id,
                    argv0: "rustc".into(),
                    crate_name: None,
                    unit: None,
                },
            );
        }

        fn place(&mut self, ts: u64, id: u64, worker: Option<&str>, reason: &str) {
            self.at(
                ts,
                Body::ProcessPlaced {
                    id,
                    placement: if worker.is_some() { "remote" } else { "home" }.into(),
                    worker: worker.map(String::from),
                    reason: reason.into(),
                },
            );
        }

        fn exit(&mut self, ts: u64, id: u64, worker: Option<&str>, exit: Option<i32>, wall: u64) {
            self.at(
                ts,
                Body::ProcessExited {
                    id,
                    placement: if worker.is_some() { "remote" } else { "home" }.into(),
                    worker: worker.map(String::from),
                    exit,
                    signal: None,
                    rerun: false,
                    rerun_reason: None,
                    queue_ms: 0,
                    wall_ms: wall,
                },
            );
        }
    }

    fn row<'a>(snap: &'a Snapshot, name: &str) -> &'a MachineRow {
        snap.machines.iter().find(|m| m.name == name).unwrap()
    }

    #[test]
    fn a_process_moves_from_queued_to_running_to_done() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        f.queue(1100, 1);
        let snap = f.state.snapshot(1100, true);
        assert_eq!(
            (snap.job.queued, snap.job.running, snap.job.done),
            (1, 0, 0)
        );
        f.place(1200, 1, Some("lab-1"), "highest_rate");
        let snap = f.state.snapshot(1300, true);
        assert_eq!(
            (snap.job.queued, snap.job.running, snap.job.remote),
            (0, 1, 1)
        );
        assert_eq!(row(&snap, "lab-1").state, RowState::Busy);
        f.exit(2200, 1, Some("lab-1"), Some(0), 1000);
        let snap = f.state.snapshot(2300, true);
        assert_eq!((snap.job.running, snap.job.done), (0, 1));
        let lab = row(&snap, "lab-1");
        assert_eq!(lab.state, RowState::Connected);
        assert_eq!((lab.placed, lab.done, lab.failed, lab.peak), (1, 1, 0, 1));
        assert_eq!((lab.busy_ms, lab.work_ms), (1000, 1000));
    }

    #[test]
    fn busy_time_is_the_union_of_the_intervals_and_not_their_sum() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        for id in [1, 2] {
            f.queue(1000, id);
            f.place(1000, id, Some("lab-1"), "r");
        }
        f.exit(3000, 1, Some("lab-1"), Some(0), 2000);
        f.exit(4000, 2, Some("lab-1"), Some(0), 3000);
        let snap = f.state.snapshot(5000, true);
        let lab = row(&snap, "lab-1");
        assert_eq!(lab.busy_ms, 3000);
        assert_eq!(lab.work_ms, 5000);
        assert_eq!(lab.peak, 2);
    }

    #[test]
    fn a_failed_remote_process_counts_and_a_home_exit_never_does() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        f.queue(1000, 1);
        f.place(1000, 1, Some("lab-1"), "r");
        f.exit(1500, 1, Some("lab-1"), Some(101), 500);
        f.queue(1000, 2);
        f.place(1000, 2, None, "no_worker");
        f.exit(1500, 2, None, Some(101), 500);
        let snap = f.state.snapshot(2000, true);
        assert_eq!(row(&snap, "lab-1").failed, 1);
        assert_eq!(row(&snap, "home").failed, 0);
    }

    #[test]
    fn a_rerun_moves_the_process_to_home_and_is_counted_on_both() {
        let mut f = Feed::new();
        f.machine("lab-2", LinkState::Connected, Some(8));
        f.queue(1000, 1);
        f.place(1000, 1, Some("lab-2"), "r");
        f.machine("lab-2", LinkState::Lost, None);
        f.at(
            2000,
            Body::ProcessRerun {
                id: 1,
                worker: "lab-2".into(),
                rerun_reason: "heartbeat_timeout".into(),
            },
        );
        let snap = f.state.snapshot(2100, true);
        assert_eq!(row(&snap, "lab-2").running, 0);
        assert_eq!(row(&snap, "home").running, 1);
        assert_eq!(snap.job.reruns, 1);
        f.at(
            3000,
            Body::ProcessExited {
                id: 1,
                placement: "remote".into(),
                worker: Some("lab-2".into()),
                exit: None,
                signal: None,
                rerun: true,
                rerun_reason: Some("heartbeat_timeout".into()),
                queue_ms: 0,
                wall_ms: 1000,
            },
        );
        let snap = f.state.snapshot(3100, true);
        let (home, lab) = (row(&snap, "home"), row(&snap, "lab-2"));
        assert_eq!((home.done, home.rerun_in), (1, 1));
        assert_eq!((lab.placed, lab.done, lab.reran), (1, 0, 1));
        assert_eq!(lab.state, RowState::Lost);
        assert_eq!(lab.slots, Some(8), "a lost worker keeps the slots it had");
        assert_eq!(snap.problems, 1);
    }

    fn lost(f: &mut Feed, name: &str, reason: &str) {
        f.at(
            2000,
            Body::Machine {
                machine: name.into(),
                state: LinkState::Lost,
                transport: Some("tls".into()),
                slots: Some(8),
                reason: reason.into(),
                why: None,
                fix: None,
            },
        );
    }

    #[test]
    fn a_worker_that_only_failed_to_end_in_time_is_a_problem_strict_does_not_fail() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        lost(&mut f, "lab-1", SHUTDOWN_TIMEOUT);
        assert_eq!((f.state.problems(), f.state.strict_problems()), (1, 0));
    }

    #[test]
    fn a_worker_that_failed_to_end_in_time_with_a_process_unfinished_fails_strict() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        f.queue(1000, 1);
        f.place(1000, 1, Some("lab-1"), "r");
        // The end of the run writes an unknown outcome for a process still
        // placed, before the agent's timeout is known.
        f.exit(1500, 1, Some("lab-1"), None, 500);
        lost(&mut f, "lab-1", SHUTDOWN_TIMEOUT);
        assert_eq!((f.state.problems(), f.state.strict_problems()), (1, 1));
    }

    #[test]
    fn a_later_shutdown_timeout_does_not_hide_the_loss_that_came_first() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        lost(&mut f, "lab-1", "protocol_violation");
        lost(&mut f, "lab-1", SHUTDOWN_TIMEOUT);
        assert_eq!((f.state.problems(), f.state.strict_problems()), (1, 1));
    }

    #[test]
    fn an_unused_worker_says_why() {
        let mut f = Feed::new();
        f.machine("lab-1", LinkState::Connected, Some(8));
        f.machine("lab-3", LinkState::Refused, None);
        for id in 1..=3 {
            f.queue(1000, id);
            f.place(1000, id, None, "crate_type_bin");
        }
        let snap = f.state.snapshot(2000, true);
        assert_eq!(
            row(&snap, "lab-1").unused.as_deref(),
            Some("everything stayed home: crate_type_bin 3")
        );
        assert_eq!(row(&snap, "lab-3").unused.as_deref(), Some("because"));
        assert_eq!(row(&snap, "home").unused, None);
    }

    #[test]
    fn the_status_says_starting_running_ended_or_died() {
        let mut f = Feed::new();
        assert_eq!(f.state.snapshot(1100, true).status, Status::Starting);
        f.at(1100, Body::CommandStarted { command_pid: 5 });
        assert_eq!(f.state.snapshot(1200, true).status, Status::Running);
        assert_eq!(f.state.snapshot(1200, false).status, Status::Died);
        f.at(
            1500,
            Body::RunEnded {
                ran: true,
                exit: Some(0),
                signal: None,
                xcom_exit: 0,
                elapsed_ms: 500,
                problems: 0,
                summary: Summary { machines: vec![] },
            },
        );
        let snap = f.state.snapshot(9999, false);
        assert_eq!(snap.status, Status::Ended);
        assert_eq!(snap.elapsed_ms, 500, "an ended run stops its clock");
        assert_eq!((snap.exit, snap.xcom_exit), (Some(0), Some(0)));
    }

    #[test]
    fn the_rate_is_over_the_last_ten_seconds_while_live() {
        let mut f = Feed::new();
        for id in 1..=20 {
            f.queue(1000, id);
            f.place(1000, id, None, "r");
            f.exit(1000 + id * 1000, id, None, None, 10);
        }
        let snap = f.state.snapshot(21_000, true);
        assert_eq!(snap.job.per_s, 1.0);
    }

    #[test]
    fn a_partial_last_line_is_not_read() {
        let first = serde_json::to_string(&Event {
            v: EVENT_VERSION,
            seq: 1,
            ts_ms: 5,
            body: Body::CommandStarted { command_pid: 1 },
        })
        .unwrap();
        let half = &first[..first.len() - 3];
        let state = RunState::from_events_text(&format!("{first}\n{half}"));
        assert!(state.command_started);
        let state = RunState::from_events_text(half);
        assert!(!state.command_started);
    }

    #[test]
    fn an_unseen_worker_in_a_placement_is_made_as_connected() {
        let mut f = Feed::new();
        f.queue(1000, 1);
        f.place(1000, 1, Some("surprise"), "r");
        let snap = f.state.snapshot(1500, true);
        assert_eq!(row(&snap, "surprise").state, RowState::Busy);
    }
}
