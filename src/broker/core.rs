//! The broker's shared state: placement, in-flight counts and routes from a
//! worker's process ids back to the stubs that asked for them.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::capacity::Gauge;
use crate::eligibility::{self, HostFilesystem, Ineligible, ProcessView, WorkerView};
use crate::jobserver::{Jobserver, SharedJobserver};
use crate::live::event::{Body, LinkState};
use crate::live::hub::Hub;
use crate::peer::PeerProcess;
use crate::placement::{self, Choice, Decision, Machine, Offer, PlaceMode, Request, Target};
use crate::protocol::{
    read_frame, write_frame, ExitStatus, FileStats, Frame, Place, ProcId, RunTimes, Spawn,
};
use crate::sink::FrameSink;

use crate::fs::wire::FileFrame;

use super::files::{Admission, Askers, Lost};
use super::log::{LogLine, ProcessLog, WorkerSeen, LOG_VERSION};
use super::scope::{Scope, Violation, THIS_RUN};
use super::workers::{LossReason, WorkerLink};
use crate::shutdown::{Wait, WORKER_END_WAIT};

/// How long shutdown waits for in-flight processes to be logged.
const LOG_GRACE: Duration = Duration::from_secs(2);

/// How often home's placed processes are read, as often as an agent reads.
const HOME_SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// A process waiting for a free slot looks again at least this often, in
/// case a worker was lost while it slept.
const SLOT_RECHECK: Duration = Duration::from_secs(1);
/// How long overflow waits in xcom's queue for a late worker before it goes
/// home. A listed worker needs its admission and first heartbeat, which took
/// 1.0-2.2 s on two loaded boxes (bench spread_overhead, 2026-12-01); 1 s sent
/// every queued process home first. The bound breaks a wait that a home
/// process depends on.
const LATE_WAIT: Duration = Duration::from_secs(3);

/// How often the first placement looks for a worker's first probe.
const PROBE_POLL: Duration = Duration::from_millis(5);

/// A worker that sends no frame for this long is lost. Agents beat every 2 s.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Broker {
    config: BrokerConfig,
    /// Home's slots: its threads less one, which the broker keeps.
    home_slots: u32,
    /// Home's capacity O, measured on the processes placed at home.
    home_gauge: Gauge,
    /// The pids of the processes running at home, by id.
    home_pids: Mutex<HashMap<ProcId, u32>>,
    /// Processes that asked for a slot and have none yet, by id. Whoever
    /// removes one writes its end: the thread that places it, or the end of
    /// the run.
    waiting: Mutex<HashMap<ProcId, Waiting>>,
    /// The log records of the processes running at home, by id. Whoever
    /// removes one writes its end: the process's thread, or the end of the run.
    home_records: Mutex<HashMap<ProcId, Record>>,
    /// Append-only: a pending source may add workers mid-run, and a worker's
    /// index never changes. Locked inside `load` when both are held.
    workers: Mutex<Vec<Arc<WorkerLink>>>,
    /// Thread speeds against home's, by worker name; `--speed` entries come
    /// first so they win over late workers' measured speeds.
    speeds: Mutex<Vec<(String, f64)>>,
    /// Niceness of the work, noted on the first placement so late workers
    /// can be asked for their probe at once.
    last_nice: Mutex<Option<i32>>,
    shutting_down: AtomicBool,
    load: Mutex<Load>,
    /// Signalled when a slot frees, for processes waiting in `place`.
    slot_freed: Condvar,
    #[cfg(test)]
    slot_wait_started: Mutex<Option<mpsc::Sender<()>>>,
    routes: Mutex<HashMap<ProcId, Route>>,
    /// Processes of a lost worker that their stubs run again at home, until
    /// the stub ends. Locked inside `routes` when both are held.
    reruns: Mutex<HashMap<ProcId, Record>>,
    /// Which worker may name which process (issue 15).
    scope: Scope,
    next_id: AtomicU64,
}

/// What the caller chose for this run.
pub struct BrokerConfig {
    pub mode: PlaceMode,
    pub roots: Vec<PathBuf>,
    /// The roots a placed process may write to.
    pub writable: Vec<PathBuf>,
    pub log: Option<ProcessLog>,
    /// Off only for the negative control: a lost worker's processes fail.
    pub rerun_on_loss: bool,
    /// Fault `rerun-placed`: every placed process runs again at home at
    /// once, with no worker lost, to compare the rerun path with a home
    /// placement.
    pub rerun_every_placed: bool,
    /// Off only for the negative control `no-cleanup`: a lost process's
    /// files stay at home (rule 6).
    pub clean_up_lost: bool,
    /// Home's own jobserver, by path: each process placed at home takes a
    /// slot from it and runs under it (rule 5).
    pub home_box: Arc<Jobserver>,
    /// The jobserver every cargo of the run shares.
    pub shared: Arc<SharedJobserver>,
    /// A worker's extra time over its local time, as a fraction (rule 5).
    pub slope: f64,
    /// Workers' thread speeds against home's, by host as given, that
    /// replace the probe's score.
    pub speeds: Vec<(String, f64)>,
    /// Programs besides rustc that the run may place, as absolute paths.
    pub programs: Vec<PathBuf>,
    /// Where the run's events go (`docs/spec/events.md`).
    pub hub: Arc<Hub>,
}

/// Processes running now, at home and on each worker.
struct Load {
    home: i64,
    workers: Vec<i64>,
    /// The source is pending or its late admissions are still running.
    late_workers: bool,
}

/// A process that asked for a slot: what its end needs if it never gets one.
struct Waiting {
    argv0: String,
    crate_name: Option<String>,
    unit: Option<String>,
    received: Instant,
}

/// What the log needs about one process, filled in as it runs.
struct Record {
    id: ProcId,
    argv0: String,
    crate_name: Option<String>,
    unit: Option<String>,
    decision: Decision,
    /// The boxes as placement saw them: home, and the worker chosen.
    seen: Seen,
    received: Instant,
    started: Option<Instant>,
    remote: RemoteTiming,
    /// Why the process ran again at home: its worker's loss reason,
    /// `spawn_error` when a live worker could not run it, or
    /// `unexported_path` when home withheld a path it may have asked for.
    rerun: Option<&'static str>,
    /// For `unexported_path`, the first path withheld from it.
    rerun_path: Option<String>,
    /// Rule 6: what home removed of the lost process before its rerun,
    /// and after it.
    removed: [usize; 2],
}

/// Home's and the chosen worker's slots, count and capacity at placement,
/// and every live worker's, whichever box won.
struct Seen {
    home: Machine,
    worker: Option<Machine>,
    offered: Vec<(usize, Machine)>,
}

/// How long a remote process took to start, and what its files cost.
#[derive(Default)]
struct RemoteTiming {
    spawn_sent: Option<Instant>,
    start_us: Option<u64>,
    agent_start_us: Option<u64>,
    /// The wait for a worker token, on the worker's clock.
    queued_us: Option<u64>,
    files: Option<FileStats>,
    times: Option<RunTimes>,
    /// When the process's exit frame came off the worker's stream.
    exit_seen: Option<Instant>,
}

/// A remote process: its worker, and the stub its output goes to.
struct Route {
    worker: usize,
    stub: FrameSink,
    record: Record,
    /// The process's frames in order, on a thread of their own, so a slow
    /// stub does not hold up the worker's reader.
    lane: Option<mpsc::Sender<Laned>>,
    /// The stub has gone; the process was killed and nobody waits for it.
    orphaned: bool,
}

/// How a process ended, as far as the broker knows.
enum Outcome {
    Exited(ExitStatus),
    Unknown,
}

/// One worker's index and eligibility verdict for a process.
type WorkerVerdict = (usize, Result<(), Ineligible>);

/// Verdicts for live workers from an index on, and the worker count seen.
struct Verdicts {
    list: Vec<WorkerVerdict>,
    total: usize,
}

impl Broker {
    pub fn new(config: BrokerConfig, workers: Vec<WorkerLink>) -> Self {
        let load = Load {
            home: 0,
            workers: vec![0; workers.len()],
            late_workers: false,
        };
        let speeds = Mutex::new(config.speeds.clone());
        let workers = Mutex::new(workers.into_iter().map(Arc::new).collect());
        let home_slots = home_slots();
        Broker {
            config,
            home_slots,
            home_gauge: Gauge::new(home_slots),
            home_pids: Mutex::default(),
            home_records: Mutex::default(),
            waiting: Mutex::default(),
            workers,
            speeds,
            last_nice: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            load: Mutex::new(load),
            slot_freed: Condvar::new(),
            #[cfg(test)]
            slot_wait_started: Mutex::default(),
            routes: Mutex::default(),
            reruns: Mutex::default(),
            scope: Scope::default(),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn worker(&self, index: usize) -> Arc<WorkerLink> {
        Arc::clone(&self.lock_workers()[index])
    }

    pub fn workers_snapshot(&self) -> Vec<Arc<WorkerLink>> {
        self.lock_workers().clone()
    }

    pub(super) fn expect_late_workers(&self) {
        self.lock_load().late_workers = true;
    }

    pub(super) fn finish_late_workers(&self) {
        self.lock_load().late_workers = false;
        self.slot_freed.notify_all();
    }

    /// Adds a worker that joined after the run started, unless the run is
    /// shutting down: then the link comes back for its caller to shut down.
    /// Emits `Connected`, starts the heartbeat watchdog clock, and grants
    /// shared tokens before the frame reader starts so `Lost` can never
    /// precede `Connected` and tokens are added only for a watched worker.
    pub fn add_worker(
        self: &Arc<Self>,
        link: WorkerLink,
        frames: Box<dyn Read + Send>,
        speed: Option<f64>,
    ) -> Result<usize, Box<WorkerLink>> {
        let (index, added) = self.attach_late_worker(link, speed)?;
        self.activate_late_worker(index, &added, frames);
        Ok(index)
    }

    fn attach_late_worker(
        &self,
        link: WorkerLink,
        speed: Option<f64>,
    ) -> Result<(usize, Arc<WorkerLink>), Box<WorkerLink>> {
        let name = link.name.clone();
        let (index, added) = {
            let mut load = self.lock_load();
            let mut workers = self.lock_workers();
            if self.shutting_down.load(Ordering::SeqCst) {
                return Err(Box::new(link));
            }
            let index = workers.len();
            link.mark_late();
            let added = Arc::new(link);
            workers.push(Arc::clone(&added));
            load.workers.push(0);
            (index, added)
        };
        if let Some(ratio) = speed {
            self.lock_speeds().push((name, ratio));
        }
        Ok((index, added))
    }

    fn activate_late_worker(
        self: &Arc<Self>,
        index: usize,
        added: &Arc<WorkerLink>,
        frames: Box<dyn Read + Send>,
    ) {
        self.emit(Body::Machine {
            machine: added.name.clone(),
            state: LinkState::Connected,
            transport: Some(added.transport.into()),
            slots: Some(added.threads),
            reason: "started".into(),
            why: None,
            fix: None,
        });
        added.start_heartbeat_watch();
        if !self.shutting_down.load(Ordering::SeqCst) {
            added.grant_shared_tokens(&self.config.shared);
        }
        let broker = Arc::clone(self);
        std::thread::spawn(move || broker.route_worker_frames(index, frames));
        let last_nice = *self.lock_last_nice();
        if let Some(nice) = last_nice {
            added.ask_for_probe(nice);
        }
        self.slot_freed.notify_all();
    }

    /// The command has ended, so its processes have too, but the threads
    /// serving them may not have logged them yet. Waits at most `grace`.
    fn wait_for_log(&self, grace: Duration) {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            let load = self.lock_load();
            if load.home == 0 && load.workers.iter().all(|n| *n == 0) {
                return;
            }
            drop(load);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The record of a process the run ended on before it got a slot. It
    /// counts as home's, started when the run ended, so its queue time is
    /// the whole wait.
    fn never_placed(&self, id: ProcId, waited: Waiting) -> Record {
        let home = self.home_machine(&self.lock_load());
        Record {
            id,
            argv0: waited.argv0,
            crate_name: waited.crate_name,
            unit: waited.unit,
            decision: Decision {
                target: Target::Home,
                reason: "run_ended".into(),
            },
            seen: Seen {
                home,
                worker: None,
                offered: Vec::new(),
            },
            received: waited.received,
            started: Some(Instant::now()),
            remote: RemoteTiming::default(),
            rerun: None,
            rerun_path: None,
            removed: [0; 2],
        }
    }

    /// Slots in the whole pool: home's plus every worker's.
    pub fn pooled_threads(&self) -> i64 {
        let workers: u32 = self.workers_snapshot().iter().map(|w| w.threads).sum();
        i64::from(self.home_slots + workers)
    }

    /// `MAKEFLAGS` for the command: the jobserver all its cargos share.
    pub fn shared_makeflags(&self) -> String {
        self.config.shared.makeflags()
    }

    /// Ends every worker, all at once. Streams that close from here on are
    /// expected. A worker that does not end in time is killed and said to be
    /// lost; `give_up` ends the wait early.
    pub fn shut_down_workers(&self, give_up: &(dyn Fn() -> bool + Sync)) {
        self.wait_for_log(LOG_GRACE);
        self.shutting_down.store(true, Ordering::SeqCst);
        self.slot_freed.notify_all();
        self.end_what_is_left();
        let workers = self.workers_snapshot();
        let waits: Vec<Wait> = std::thread::scope(|scope| {
            let ending: Vec<_> = workers
                .iter()
                .map(|link| scope.spawn(move || link.shut_down(give_up)))
                .collect();
            let joined = ending.into_iter().map(|end| end.join());
            joined
                .map(|wait| wait.expect("a worker's shutdown panicked"))
                .collect()
        });
        for (link, _) in workers
            .iter()
            .zip(waits)
            .filter(|(_, w)| *w == Wait::TimedOut)
        {
            self.say_agent_stuck(link);
        }
    }

    /// Writes the end of each process still placed, with no exit and no
    /// signal, so every process the run queued has its `process_exited` and
    /// its log line before `run_ended`. The command has ended: what runs
    /// on is its orphans, which nothing here waits for.
    fn end_what_is_left(&self) {
        let routes: Vec<Route> = self.lock_routes().drain().map(|(_, r)| r).collect();
        for route in routes {
            self.scope.end(route.record.id);
            self.finish(route, Outcome::Unknown);
        }
        let reruns: Vec<Record> = self.lock_reruns().drain().map(|(_, r)| r).collect();
        for record in reruns {
            self.write_log(&record, Outcome::Unknown);
            self.lock_load().home -= 1;
        }
        let waiting: Vec<(ProcId, Waiting)> = self.lock_waiting().drain().collect();
        for (id, waited) in waiting {
            self.write_log(&self.never_placed(id, waited), Outcome::Unknown);
        }
        let at_home: Vec<Record> = self.lock_home_records().drain().map(|(_, r)| r).collect();
        for record in at_home {
            self.write_log(&record, Outcome::Unknown);
        }
    }

    /// The agent did not end after its stream closed, so it was killed.
    fn say_agent_stuck(&self, link: &WorkerLink) {
        let reason = LossReason::ShutdownTimeout;
        let text = format!(
            "xcom: worker {} did not end within {} s of the end of the run ({}); killed it.",
            link.name,
            WORKER_END_WAIT.as_secs(),
            reason.as_str()
        );
        self.config.hub.console().loud(&text);
        // A worker already lost with an event keeps that reason: the machine
        // event would replace it in the summary and under `--strict`. One
        // lost while shutting down, such as by the end of its stream, was
        // marked without an event, so this is the first the summary hears.
        if !self.has_lost_event(link) {
            self.emit(lost_event(link, reason));
        }
    }

    /// Whether a machine event has said the worker is not connected.
    fn has_lost_event(&self, link: &WorkerLink) -> bool {
        let machines = self.config.hub.snapshot().machines;
        machines
            .iter()
            .any(|m| m.name == link.name && m.state.is_problem())
    }

    /// Reads one worker's frames until its stream ends or it sends a frame
    /// it may not. File frames are served in stream order, so a put lands
    /// before the writer's output.
    pub fn route_worker_frames(&self, worker: usize, mut frames: impl Read) {
        let link = self.worker(worker);
        let reason = loop {
            match read_frame(&mut frames) {
                Ok(Some(frame)) => {
                    link.heard_from();
                    if let Err(violation) = self.on_worker_frame(worker, frame) {
                        eprintln!(
                            "xcom: worker {} is hostile: {violation}; closing it",
                            link.name
                        );
                        break LossReason::Violation(violation);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    eprintln!(
                        "xcom: worker {} sent a frame home cannot read: {e}",
                        link.name
                    );
                    break LossReason::DecodeError;
                }
                Ok(None) | Err(_) => break link.stream_end_reason(),
            }
        };
        if let Some(files) = &link.files {
            files.abort_puts();
        }
        self.on_worker_lost(worker, reason);
    }

    /// Reads the scheduler time of the processes placed at home, as an
    /// agent does for its box, and probes when the schedule says so.
    /// Returns at shutdown.
    pub fn watch_home_capacity(&self) {
        while !self.shutting_down.load(Ordering::SeqCst) {
            std::thread::sleep(HOME_SAMPLE_EVERY);
            let roots: Vec<u32> = self.lock_home_pids().values().copied().collect();
            self.home_gauge.tick(&roots);
            self.home_gauge.probe_if_due(self.lock_load().home as u32);
        }
    }

    /// Declares a worker lost once it has sent no frame, heartbeat or
    /// other, for `HEARTBEAT_TIMEOUT`. Returns at shutdown.
    pub fn watch_heartbeats(&self) {
        while !self.shutting_down.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
            self.check_heartbeats();
        }
    }

    fn check_heartbeats(&self) {
        let workers = self.workers_snapshot();
        let silent: Vec<usize> = workers
            .iter()
            .enumerate()
            .filter(|(_, w)| w.is_watched() && w.is_alive() && w.silent_for() > HEARTBEAT_TIMEOUT)
            .map(|(i, _)| i)
            .collect();
        for worker in silent {
            self.on_worker_lost(worker, LossReason::HeartbeatTimeout);
        }
    }

    /// Serves one stub connection until its process ends.
    pub fn serve_stub(&self, mut stream: UnixStream) {
        let received = Instant::now();
        let request = match read_frame(&mut stream) {
            Ok(Some(Frame::Spawn(spawn))) => spawn,
            Ok(_) | Err(_) => return,
        };
        let argv: Vec<OsString> = request
            .argv
            .iter()
            .cloned()
            .map(OsString::from_vec)
            .collect();
        let cwd = PathBuf::from(OsString::from_vec(request.cwd.clone()));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let argv0 = argv
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        let crate_name = eligibility::crate_name(&argv);
        let unit = eligibility::unit_key(&argv);
        self.emit(Body::ProcessQueued {
            id,
            argv0: argv0.clone(),
            crate_name: crate_name.clone(),
            unit: unit.clone(),
        });
        self.lock_waiting().insert(
            id,
            Waiting {
                argv0: argv0.clone(),
                crate_name: crate_name.clone(),
                unit: unit.clone(),
                received,
            },
        );
        let placed = self.place(&argv, &cwd, request.nice);
        // If the end of the run took the process while it waited, it wrote
        // the process's end.
        let (decision, seen) = match (placed, self.lock_waiting().remove(&id)) {
            (Some(placed), Some(_)) => placed,
            (None, Some(waited)) => {
                return self.write_log(&self.never_placed(id, waited), Outcome::Unknown);
            }
            (_, None) => return,
        };
        self.emit(self.placed_event(id, &decision));
        let record = Record {
            id,
            argv0,
            crate_name,
            unit,
            decision,
            seen,
            received,
            started: None,
            remote: RemoteTiming::default(),
            rerun: None,
            rerun_path: None,
            removed: [0; 2],
        };
        match record.decision.target {
            Target::Home => self.serve_home(stream, record),
            Target::Worker(w) => self.serve_remote(
                stream,
                RemoteRun {
                    worker: w,
                    request,
                    record,
                },
            ),
        }
    }

    /// Decides and counts the process against its box in one step, so two
    /// stubs asking at once cannot both take the last free slot. With no
    /// free slot anywhere the process waits here until one frees, or the run
    /// ends: then there is no placement.
    fn place(
        &self,
        argv: &[OsString],
        cwd: &std::path::Path,
        nice: i32,
    ) -> Option<(Decision, Seen)> {
        let process = ProcessView {
            argv,
            cwd,
            fs: &HostFilesystem,
        };
        let mut verdicts = self.verdicts(&process, 0);
        self.measure_first(nice);
        let mut load = self.lock_load();
        let mut late_wait_until: Option<Instant> = None;
        loop {
            if self.shutting_down.load(Ordering::SeqCst) {
                return None;
            }
            if load.workers.len() > verdicts.total {
                drop(load);
                let added = self.verdicts(&process, verdicts.total);
                verdicts.list.extend(added.list);
                verdicts.total = added.total;
                self.measure_first(nice);
                load = self.lock_load();
                continue;
            }
            let offers = self.offers(&verdicts.list, &load);
            let now = Instant::now();
            let joining = self.lock_workers().iter().any(|w| w.is_joining());
            let late_workers = (load.late_workers || joining)
                && late_wait_until.is_none_or(|deadline| now < deadline);
            let request = Request {
                mode: self.config.mode,
                home: self.home_machine(&load),
                offers: &offers,
                late_workers,
            };
            if let Choice::Place(decision) = placement::decide(&request) {
                let seen = seen_by(&request, &decision);
                match decision.target {
                    Target::Home => load.home += 1,
                    Target::Worker(w) => load.workers[w] += 1,
                }
                return Some((decision, seen));
            }
            let timeout = if offers.is_empty() {
                let deadline = *late_wait_until.get_or_insert_with(|| now + LATE_WAIT);
                deadline.saturating_duration_since(Instant::now())
            } else {
                SLOT_RECHECK
            };
            load = self.wait_for_slot(load, timeout);
        }
    }

    fn wait_for_slot<'a>(
        &self,
        load: MutexGuard<'a, Load>,
        timeout: Duration,
    ) -> MutexGuard<'a, Load> {
        #[cfg(test)]
        if let Some(started) = self.slot_wait_started.lock().unwrap().take() {
            let _ = started.send(());
        }
        let (load, _) = self
            .slot_freed
            .wait_timeout(load, timeout)
            .unwrap_or_else(|p| p.into_inner());
        load
    }

    /// Before the first placement: probes home, and asks each worker for its
    /// probe, at the work's niceness (rule 5), then waits for the answers.
    /// Later calls find the probes done and return at once.
    fn measure_first(&self, nice: i32) {
        *self.lock_last_nice() = Some(nice);
        self.home_gauge.note_nice(nice);
        for worker in self.workers_snapshot().iter().filter(|w| w.is_alive()) {
            worker.ask_for_probe(nice);
        }
        self.home_gauge.probe_first(nice);
        while self.workers_snapshot().iter().any(|w| w.probe_pending()) {
            std::thread::sleep(PROBE_POLL);
        }
    }

    fn home_machine(&self, load: &Load) -> Machine {
        let running = load.home as u32;
        Machine {
            slots: self.home_slots,
            running,
            capacity: self.home_gauge.capacity(running),
            speed: 1.0,
            slope: 0.0,
        }
    }

    /// Home's speed score, the unit the workers' speeds are measured in.
    fn home_speed(&self) -> Option<f64> {
        let probe = self.home_gauge.last_probe();
        probe.map(|p| p.speed).filter(|s| *s > 0.0)
    }

    /// Each live worker's verdict from `from` on, taken outside the load lock:
    /// the path check reads the filesystem. Also returns the worker count seen.
    fn verdicts(&self, process: &ProcessView, from: usize) -> Verdicts {
        let workers = self.workers_snapshot();
        let total = workers.len();
        let list = workers
            .iter()
            .enumerate()
            .skip(from)
            .filter(|(_, w)| w.is_alive())
            .map(|(i, w)| {
                let worker = WorkerView {
                    roots: &self.config.roots,
                    writable: &self.config.writable,
                    matching_tools: &w.matching_tools,
                    programs: &self.config.programs,
                };
                (i, eligibility::assess(process, &worker))
            })
            .collect();
        Verdicts { list, total }
    }

    /// The live workers ready for placement among those that were judged, as
    /// placement sees them. A worker's speed is its flagged ratio, else its
    /// score over home's, else 1 when either has not probed.
    fn offers(&self, verdicts: &[WorkerVerdict], load: &Load) -> Vec<Offer> {
        let home_speed = self.home_speed();
        let workers = self.workers_snapshot();
        let speeds = self.lock_speeds();
        verdicts
            .iter()
            .filter(|(i, _)| workers[*i].is_ready())
            .map(|(i, verdict)| {
                let worker = &workers[*i];
                let flagged = speeds
                    .iter()
                    .find(|(host, _)| *host == worker.name)
                    .map(|(_, ratio)| *ratio);
                let speed = placement::thread_speed(flagged, worker.speed(), home_speed);
                Offer {
                    worker: *i,
                    machine: Machine {
                        slots: worker.threads,
                        running: load.workers[*i] as u32,
                        capacity: worker.capacity(),
                        speed,
                        slope: self.config.slope,
                    },
                    verdict: verdict.clone(),
                }
            })
            .collect()
    }

    /// The stub execs the process, and the connection closes at that exec so
    /// no descendant inherits it. The broker waits on the process itself.
    fn serve_home(&self, mut stream: UnixStream, mut record: Record) {
        // The process's slot on this box, held until it exits. Its codegen
        // threads draw more from the same jobserver through the stub.
        let slot = self.config.home_box.acquire();
        if let Err(e) = &slot {
            eprintln!("xcom: cannot take a slot of home's jobserver: {e}");
        }
        let reply = placement_frame(&record, Place::Home, self.config.home_box.makeflags());
        // Opened before the reply: the stub waits for it, so its pid is live.
        let process = PeerProcess::of(&stream);
        if let Ok(process) = &process {
            self.lock_home_pids().insert(record.id, process.pid());
        }
        record.started = Some(Instant::now());
        let id = record.id;
        self.emit(Body::ProcessStarted {
            id,
            placement: "home".into(),
            worker: None,
        });
        if let Some(record) = self.insert_home_record(record) {
            self.write_log(&record, Outcome::Unknown);
        }
        if write_frame(&mut stream, &reply).is_ok() {
            match process {
                Ok(process) => drop(process.wait_exit()),
                // Without a pidfd the end of stream at exec is the best
                // signal left; home's count is then short for this process.
                Err(_) => drop(io::copy(&mut stream, &mut io::sink())),
            }
        }
        self.lock_home_pids().remove(&id);
        drop(slot);
        // Logged before the count drops: shutdown waits for the count. A
        // record the end of the run took has been logged already.
        let record = self.lock_home_records().remove(&id);
        if let Some(record) = record {
            self.write_log(&record, Outcome::Unknown);
        }
        self.lock_load().home -= 1;
        self.slot_freed.notify_all();
    }

    fn serve_remote(&self, mut stream: UnixStream, run: RemoteRun) {
        let RemoteRun {
            worker,
            mut request,
            record,
        } = run;
        let id = record.id;
        let reply = placement_frame(&record, Place::Remote, String::new());
        let (lane_in, lane_out) = mpsc::channel();
        let mut route = Route {
            worker,
            stub: FrameSink::new(io::sink()),
            record,
            lane: Some(lane_in),
            orphaned: false,
        };
        let key = RouteKey { worker, id };
        std::thread::scope(|scope| {
            scope.spawn(move || self.run_lane(worker, lane_out));
            match stream.try_clone() {
                Ok(clone) if write_frame(&mut stream, &reply).is_ok() => {
                    route.stub = FrameSink::new(clone)
                }
                _ => return self.finish(route, Outcome::Unknown),
            }
            if let Some(route) = self.insert_route(route) {
                return self.finish(route, Outcome::Unknown);
            }
            request.id = id;
            self.start_remote(key, request);
            self.relay_signals(&mut stream, key);
            self.on_stub_ended(key);
        });
    }

    /// Adds a placed process's route, unless the run is ending: then the
    /// route comes back, for its caller to end. The check and the insert
    /// hold the lock `end_what_is_left` drains under, after it sets
    /// `shutting_down`, so a route is either drained or refused here, and a
    /// process placed just before the end of the run is never left with no
    /// `process_exited`.
    fn insert_route(&self, route: Route) -> Option<Route> {
        let mut routes = self.lock_routes();
        if self.shutting_down.load(Ordering::SeqCst) {
            return Some(route);
        }
        routes.insert(route.record.id, route);
        None
    }

    /// As `insert_route`, for a process running at home.
    fn insert_home_record(&self, record: Record) -> Option<Record> {
        let mut records = self.lock_home_records();
        if self.shutting_down.load(Ordering::SeqCst) {
            return Some(record);
        }
        records.insert(record.id, record);
        None
    }

    /// Sends the spawn unless the worker was lost after placement; a loss
    /// that did not see the new route leaves its rerun to this check.
    fn start_remote(&self, key: RouteKey, request: Spawn) {
        let link = self.worker(key.worker);
        if !link.is_alive() || self.config.rerun_every_placed {
            return self.queue_rerun(key.id);
        }
        self.scope.place(key.id, (key.worker, THIS_RUN));
        if self.send_spawn(key.worker, request).is_err() {
            self.lose_for(key, link.stream_end_reason());
        }
    }

    /// The worker is lost while starting this process: everything on it
    /// runs again at home, this process included.
    fn lose_for(&self, key: RouteKey, reason: LossReason) {
        self.on_worker_lost(key.worker, reason);
        self.queue_rerun(key.id);
    }

    /// A remote process's frames in order, on their own thread, so a stub
    /// that reads slowly does not hold up the worker's reader, and with it
    /// the heartbeat and the file service.
    fn run_lane(&self, worker: usize, frames: mpsc::Receiver<Laned>) {
        let mut lane = LaneState::default();
        for laned in frames {
            let last = matches!(
                laned.frame,
                Frame::Exit { .. } | Frame::Error { .. } | Frame::Rerun { .. }
            );
            self.handle_output(worker, &mut lane, laned);
            if last {
                return;
            }
        }
    }

    /// Sends every change home saw so far ahead of the spawn, so the new
    /// process sees them (rule 4), then the spawn, noting when for the
    /// start cost. An error means the agent's stream is broken.
    fn send_spawn(&self, worker: usize, request: Spawn) -> io::Result<()> {
        let link = self.worker(worker);
        if let Some(files) = &link.files {
            files.drain_before_spawn();
        }
        if let Some(route) = self.lock_routes().get_mut(&request.id) {
            route.record.remote.spawn_sent = Some(Instant::now());
        }
        link.sink.send(&Frame::Spawn(request))
    }

    /// Forwards the stub's signals until the stub ends.
    fn relay_signals(&self, stream: &mut UnixStream, key: RouteKey) {
        let worker = self.worker(key.worker);
        loop {
            match read_frame(stream) {
                Ok(Some(Frame::Signal { signo, .. })) => {
                    let _ = worker.sink.send(&Frame::Signal { id: key.id, signo });
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return,
            }
        }
    }

    /// A stub that vanishes takes its remote process with it. A stub that
    /// ran the process again at home has finished it.
    fn on_stub_ended(&self, key: RouteKey) {
        let mut routes = self.lock_routes();
        if let Some(route) = routes.get_mut(&key.id) {
            route.orphaned = true;
            drop(routes);
            let _ = self.worker(key.worker).sink.send(&Frame::Signal {
                id: key.id,
                signo: libc::SIGKILL,
            });
            return;
        }
        drop(routes);
        let Some(mut record) = self.lock_reruns().remove(&key.id) else {
            return;
        };
        record.removed[1] = self.clean_up_after_rerun(key.worker, key.id);
        // Logged before the count drops: shutdown waits for the count.
        self.write_log(&record, Outcome::Unknown);
        self.lock_load().home -= 1;
        self.slot_freed.notify_all();
    }

    /// Handles one frame from worker `worker`, unless the worker may not
    /// send it: then nothing of it is acted on, and the caller loses the
    /// worker. A lost worker's frames are dropped unread: it is fenced, and
    /// its processes leave the scope as they rerun.
    pub fn on_worker_frame(&self, worker: usize, frame: Frame) -> Result<(), Violation> {
        if !self.worker(worker).is_alive() {
            return Ok(());
        }
        self.scope.check(worker, &frame)?;
        // Ended here, in stream order, not when the lane gets to it: the
        // next frame on the stream must already find the id ended.
        if let Frame::Exit { id, .. } | Frame::Error { id, .. } = &frame {
            self.scope.end(*id);
        }
        if let Some(frame) = self.admit_file(worker, frame)? {
            self.handle_worker_frame(worker, frame);
        }
        Ok(())
    }

    /// Passes on every frame but a file request the worker may not make
    /// now: that one is answered here with its errno, in stream order, so
    /// it sees the scope as the frames before it left it.
    fn admit_file(&self, worker: usize, frame: Frame) -> Result<Option<Frame>, Violation> {
        let link = self.worker(worker);
        let Some(files) = &link.files else {
            return Ok(Some(frame));
        };
        let Frame::File(file) = frame else {
            return Ok(Some(frame));
        };
        let live = self.scope.live_runs(worker);
        let errno = match files.admit(&file, &live) {
            Err(breach) => return Err(Violation::of(breach, &Frame::File(file))),
            Ok(Admission::Serve) => return Ok(Some(Frame::File(file))),
            Ok(Admission::Refuse(errno)) => errno,
        };
        if let Err(Lost(message)) = files.refuse(file, errno) {
            eprintln!("xcom: worker {}: {message}", link.name);
            self.on_worker_lost(worker, LossReason::PutFailed);
        }
        Ok(None)
    }

    fn handle_worker_frame(&self, worker: usize, frame: Frame) {
        match frame {
            Frame::Started {
                id,
                queued_us,
                start_us,
            } => self.on_started(id, queued_us, start_us),
            Frame::Stdout { id, .. }
            | Frame::Stderr { id, .. }
            | Frame::Exit { id, .. }
            | Frame::Error { id, .. } => self.dispatch(worker, id, frame),
            Frame::Stats { id, stats, times } => self.on_stats(id, stats, times),
            Frame::File(file) => self.serve_file(worker, file),
            // The agent's own count of its processes is in the frame too; the
            // broker's count is current at placement, so it uses that.
            Frame::Heartbeat {
                capacity_milli,
                speed_milli,
                ..
            } => {
                let link = self.worker(worker);
                // Publish readiness under the lock used to check offers and wait.
                let _load = self.lock_load();
                link.set_report(capacity_milli, speed_milli);
                self.slot_freed.notify_all();
            }
            other => eprintln!(
                "xcom: worker {} sent an unexpected frame: {other:?}",
                self.worker(worker).name
            ),
        }
    }

    /// Hands a process's frame to its lane when it has one, with where the
    /// journal stands: every change before the frame on the stream is in
    /// it. An exit is timed here, on the reader, not when its lane gets to it.
    /// Output of a tainted process is dropped here, in stream order: what
    /// came off the stream before the withheld read was written before its
    /// answer, and the rerun at home writes the rest.
    fn dispatch(&self, worker: usize, id: ProcId, frame: Frame) {
        let link = self.worker(worker);
        let files = link.files.as_deref();
        let output = matches!(frame, Frame::Stdout { .. } | Frame::Stderr { .. });
        if output && files.is_some_and(|f| f.is_tainted(id)) {
            return;
        }
        let journal_seq = files.map_or(0, |files| files.journal_seq());
        let mut routes = self.lock_routes();
        let mut route = routes.get_mut(&id);
        if let (Some(route), Frame::Exit { .. }) = (&mut route, &frame) {
            route.record.remote.exit_seen = Some(Instant::now());
        }
        let lane = route.and_then(|r| r.lane.clone());
        drop(routes);
        let laned = Laned { frame, journal_seq };
        let unsent = match lane {
            Some(lane) => lane.send(laned).err().map(|e| e.0),
            None => Some(laned),
        };
        if let Some(laned) = unsent {
            self.handle_output(worker, &mut LaneState::default(), laned);
        }
    }

    /// A file request, reply or put from the worker. A put home cannot
    /// apply loses the worker (rule 6). A read is handed the processes live
    /// on the worker now, in stream order, so its asker is among them.
    fn serve_file(&self, worker: usize, file: FileFrame) {
        let link = self.worker(worker);
        let Some(files) = &link.files else {
            return eprintln!(
                "xcom: worker {} sent a file frame but serves no files",
                link.name
            );
        };
        let askers = match &file {
            FileFrame::Dir { .. } | FileFrame::Get { .. } | FileFrame::Stat { .. } => {
                self.scope.live_processes(worker, THIS_RUN)
            }
            _ => Askers::new(),
        };
        if let Err(Lost(message)) = files.accept_asked(file, askers) {
            eprintln!("xcom: worker {}: {message}", link.name);
            self.on_worker_lost(worker, LossReason::PutFailed);
        }
    }

    /// Output, exit or error of a remote process. Output of a lost worker
    /// stops here: its files may not have reached home, and the rerun at
    /// home writes the output again. A tainted process may have gone on
    /// with a withheld answer, so its end is not forwarded either: it runs
    /// again at home (`dispatch` has dropped its later output). So is the
    /// end of a process whose output was dropped here: the stub must not take
    /// it for a whole run. An exit read before the loss, with nothing of the
    /// process dropped, is the process's real end whenever the lane gets to it.
    fn handle_output(&self, worker: usize, lane: &mut LaneState, laned: Laned) {
        let Laned { frame, journal_seq } = laned;
        let link = self.worker(worker);
        let files = link.files.as_deref();
        match frame {
            Frame::Stdout { id, .. } | Frame::Stderr { id, .. } if link.is_alive() => {
                self.forward(id, &frame);
                if let Some(files) = files {
                    files.forwarded(id, journal_seq);
                }
            }
            Frame::Exit { id, .. } | Frame::Error { id, .. }
                if files.is_some_and(|f| f.is_tainted(id)) =>
            {
                let paths = files.and_then(|f| f.take_taint(id)).unwrap_or_default();
                eprintln!(
                    "xcom: process {id} on worker {} may have asked for {paths:?}, which home \
                     withholds; running it at home",
                    link.name
                );
                self.rerun_at_home(id, Cause::Withheld(paths))
            }
            Frame::Exit { id, .. } if lane.dropped_output => self.rerun_at_home(id, Cause::Worker),
            Frame::Exit { id, .. } => self.end_route(id, frame),
            Frame::Error { id, message } => {
                eprintln!(
                    "xcom: worker {} could not run process {id} ({message}); running it at home",
                    link.name
                );
                self.rerun_at_home(id, Cause::Worker)
            }
            Frame::Stdout { .. } | Frame::Stderr { .. } => lane.dropped_output = true,
            Frame::Rerun { id, .. } => self.rerun_at_home(id, Cause::Worker),
            _ => {}
        }
    }

    /// The start cost is home's spawn-to-started round trip less the wait
    /// for a worker token, which is queueing, not starting.
    fn on_started(&self, id: ProcId, queued_us: u64, agent_start_us: u64) {
        let now = Instant::now();
        let mut routes = self.lock_routes();
        let Some(route) = routes.get_mut(&id) else {
            return;
        };
        self.emit(Body::ProcessStarted {
            id,
            placement: "remote".into(),
            worker: Some(self.worker(route.worker).name.clone()),
        });
        route.record.started = Some(now);
        let timing = &mut route.record.remote;
        timing.agent_start_us = Some(agent_start_us);
        timing.queued_us = Some(queued_us);
        timing.start_us = timing
            .spawn_sent
            .map(|sent| (now - sent).as_micros() as u64)
            .map(|round_trip| round_trip.saturating_sub(queued_us));
    }

    fn on_stats(&self, id: ProcId, stats: FileStats, times: RunTimes) {
        if let Some(route) = self.lock_routes().get_mut(&id) {
            route.record.remote.files = Some(stats);
            route.record.remote.times = Some(times);
        }
    }

    /// The worker is lost: it is fenced, takes nothing more this run, and
    /// each process on it runs again at home. Only the first call acts.
    pub fn on_worker_lost(&self, worker: usize, reason: LossReason) {
        let link = self.worker(worker);
        if !link.mark_lost(reason) || self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let lost: Vec<ProcId> = self
            .lock_routes()
            .iter()
            .filter(|(_, r)| r.worker == worker)
            .map(|(id, _)| *id)
            .collect();
        self.config
            .hub
            .console()
            .loud(&lost_line(&link.name, reason.as_str(), lost.len()));
        self.emit(lost_event(&link, reason));
        link.fence();
        self.config.shared.retire(link.retire_shared_tokens());
        self.slot_freed.notify_all();
        lost.into_iter().for_each(|id| self.queue_rerun(id));
    }

    /// Sends the rerun down the process's lane, behind the frames already
    /// there, so the stub has all the lost process's output it will get.
    fn queue_rerun(&self, id: ProcId) {
        self.scope.end(id);
        let lane = self.lock_routes().get(&id).and_then(|r| r.lane.clone());
        let rerun = Laned {
            frame: Frame::Rerun {
                id,
                reason: String::new(),
                jobserver: String::new(),
            },
            journal_seq: 0,
        };
        if let Some(Err(_)) | None = lane.map(|lane| lane.send(rerun)) {
            self.rerun_at_home(id, Cause::Worker)
        }
    }

    /// Tells the stub to run the process at home. Home counts it until the
    /// stub ends (`on_stub_ended`), which logs it then.
    fn rerun_at_home(&self, id: ProcId, cause: Cause) {
        let mut routes = self.lock_routes();
        let Some(route) = routes.remove(&id) else {
            return;
        };
        let link = self.worker(route.worker);
        let reason = self.rerun_reason(route.worker, &cause);
        if route.orphaned || !self.config.rerun_on_loss {
            drop(routes);
            let message = format!("worker {} lost ({reason})", link.name);
            self.clean_up_without_rerun(route.worker, id);
            return self.fail_route(route, message);
        }
        let Route {
            worker,
            stub,
            mut record,
            ..
        } = route;
        record.rerun = Some(reason);
        self.emit(Body::ProcessRerun {
            id,
            worker: link.name.clone(),
            rerun_reason: reason.into(),
        });
        record.rerun_path = cause.path();
        record.removed[0] = self.clean_up_before_rerun(worker, id);
        let mut load = self.lock_load();
        load.workers[worker] -= 1;
        load.home += 1;
        drop(load);
        self.slot_freed.notify_all();
        // Under the routes lock, so `on_stub_ended` finds the process in
        // one map or the other.
        self.lock_reruns().insert(id, record);
        drop(routes);
        let reason = reason.to_string();
        let jobserver = self.config.home_box.makeflags();
        let _ = stub.send(&Frame::Rerun {
            id,
            reason,
            jobserver,
        });
        stub.close();
    }

    /// The reason the log and the stub are given for a rerun.
    fn rerun_reason(&self, worker: usize, cause: &Cause) -> &'static str {
        match (
            cause,
            self.worker(worker).loss(),
            self.config.rerun_every_placed,
        ) {
            (Cause::Withheld(_), _, _) => "unexported_path",
            (Cause::Worker, Some(loss), _) => loss.as_str(),
            (Cause::Worker, None, true) => "forced",
            (Cause::Worker, None, false) => "spawn_error",
        }
    }

    fn fail_route(&self, route: Route, message: String) {
        let id = route.record.id;
        let _ = route.stub.send(&Frame::Error { id, message });
        route.stub.close();
        self.finish(route, Outcome::Unknown);
    }

    fn forward(&self, id: ProcId, frame: &Frame) {
        let stub = self.lock_routes().get(&id).map(|r| r.stub.clone());
        if let Some(stub) = stub {
            let _ = stub.send(frame);
        }
    }

    /// Rule 6, phase one, before the stub reruns the process: what it made
    /// since its last forwarded frame goes. A lost worker is fenced first,
    /// so nothing of it can land after the removal.
    fn clean_up_before_rerun(&self, worker: usize, id: ProcId) -> usize {
        let link = self.worker(worker);
        let Some(files) = &link.files else { return 0 };
        if !link.is_alive() {
            files.fence();
        }
        match self.config.clean_up_lost {
            true => files.remove_unforwarded(id),
            false => 0,
        }
    }

    /// Rule 6, phase two, once the rerun has exited: the rest of what the
    /// lost process made goes unless the rerun rewrote it. When the worker
    /// has nothing left in flight, so do the files no process was named for.
    fn clean_up_after_rerun(&self, worker: usize, id: ProcId) -> usize {
        let link = self.worker(worker);
        let Some(files) = link.files.as_ref() else {
            return 0;
        };
        if !self.config.clean_up_lost {
            return 0;
        }
        let removed = files.remove_not_rewritten(Some(id));
        files.forget(id);
        if self.nothing_left_on(worker) {
            files.remove_not_rewritten(None);
        }
        removed
    }

    /// No rerun follows (the stub went, or the negative control): both
    /// phases at once.
    fn clean_up_without_rerun(&self, worker: usize, id: ProcId) {
        self.clean_up_before_rerun(worker, id);
        self.clean_up_after_rerun(worker, id);
    }

    fn nothing_left_on(&self, worker: usize) -> bool {
        let on_worker = |target: &Target| *target == Target::Worker(worker);
        let routes = self.lock_routes();
        let running = routes.values().any(|r| r.worker == worker);
        let rerunning = self
            .lock_reruns()
            .values()
            .any(|r| on_worker(&r.decision.target));
        !running && !rerunning
    }

    /// Removes the route before telling the stub, so the stub's end of
    /// stream never looks like an orphan. Its files are home and stay.
    fn end_route(&self, id: ProcId, last: Frame) {
        let Some(route) = self.lock_routes().remove(&id) else {
            return;
        };
        self.scope.end(id);
        if let Some(files) = &self.worker(route.worker).files {
            files.forget(id);
        }
        let _ = route.stub.send(&last);
        route.stub.close();
        let outcome = match last {
            Frame::Exit { status, .. } => Outcome::Exited(status),
            _ => Outcome::Unknown,
        };
        self.finish(route, outcome);
    }

    fn finish(&self, route: Route, outcome: Outcome) {
        self.write_log(&route.record, outcome);
        self.lock_load().workers[route.worker] -= 1;
        self.slot_freed.notify_all();
    }

    /// The end of a process: one event, and one log line when there is a log.
    fn write_log(&self, record: &Record, outcome: Outcome) {
        self.emit(self.exited_event(record, &outcome));
        let Some(log) = &self.config.log else { return };
        log.write(&self.log_line(record, outcome));
    }

    fn emit(&self, body: Body) {
        self.config.hub.emit(body);
    }

    fn placed_event(&self, id: ProcId, decision: &Decision) -> Body {
        let (placement, worker) = self.placement_of(&decision.target);
        Body::ProcessPlaced {
            id,
            placement: placement.into(),
            worker,
            reason: decision.reason.clone(),
        }
    }

    /// `home` or `remote`, and the worker's name when remote, as the log
    /// and the events write them.
    fn placement_of(&self, target: &Target) -> (&'static str, Option<String>) {
        match target {
            Target::Home => ("home", None),
            Target::Worker(w) => ("remote", Some(self.worker(*w).name.clone())),
        }
    }

    fn exited_event(&self, record: &Record, outcome: &Outcome) -> Body {
        let started = record.started.unwrap_or(record.received);
        let (exit, signal) = match outcome {
            Outcome::Exited(ExitStatus::Code(c)) => (Some(*c), None),
            Outcome::Exited(ExitStatus::Signal(s)) => (None, Some(*s)),
            Outcome::Unknown => (None, None),
        };
        let (placement, worker) = self.placement_of(&record.decision.target);
        Body::ProcessExited {
            id: record.id,
            placement: placement.into(),
            worker,
            exit,
            signal,
            rerun: record.rerun.is_some(),
            rerun_reason: record.rerun.map(String::from),
            queue_ms: millis(started.duration_since(record.received)),
            wall_ms: millis(started.elapsed()),
        }
    }

    fn log_line(&self, record: &Record, outcome: Outcome) -> LogLine {
        let started = record.started.unwrap_or(record.received);
        let (exit, signal) = exit_and_signal(outcome);
        let worker = match record.decision.target {
            Target::Home => None,
            Target::Worker(w) => Some(self.worker(w).name.clone()),
        };
        LogLine {
            v: LOG_VERSION,
            id: record.id,
            argv0: record.argv0.clone(),
            crate_name: record.crate_name.clone(),
            unit: record.unit.clone(),
            placement: if worker.is_some() { "remote" } else { "home" },
            worker,
            reason: record.decision.reason.clone(),
            home_capacity: record.seen.home.capacity,
            home_running: record.seen.home.running,
            worker_capacity: record.seen.worker.map(|m| m.capacity),
            worker_running: record.seen.worker.map(|m| m.running),
            worker_speed: record.seen.worker.map(|m| m.speed),
            workers: self.workers_seen(&record.seen),
            queue_ms: millis(started.duration_since(record.received)),
            wall_ms: millis(started.elapsed()),
            ended_unix_ms: unix_millis(),
            start_us: record.remote.start_us,
            agent_start_us: record.remote.agent_start_us,
            token_wait_us: record.remote.queued_us,
            files: record.remote.files,
            worker_run_us: record.remote.times.map(|t| t.run_us),
            exit_flush_us: record.remote.times.map(|t| t.flush_us),
            exit_to_home_us: exit_to_home_us(record),
            exit,
            signal,
            rerun: record.rerun.is_some(),
            rerun_reason: record.rerun,
            rerun_path: record.rerun_path.clone(),
            removed_before_rerun: record.removed[0],
            removed_after_rerun: record.removed[1],
        }
    }

    fn workers_seen(&self, seen: &Seen) -> Vec<WorkerSeen> {
        let workers = self.workers_snapshot();
        seen.offered
            .iter()
            .map(|(w, m)| WorkerSeen {
                name: workers[*w].name.clone(),
                capacity: m.capacity,
                running: m.running,
                speed: m.speed,
            })
            .collect()
    }

    fn lock_workers(&self) -> MutexGuard<'_, Vec<Arc<WorkerLink>>> {
        self.workers.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_speeds(&self) -> MutexGuard<'_, Vec<(String, f64)>> {
        self.speeds.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_last_nice(&self) -> MutexGuard<'_, Option<i32>> {
        self.last_nice.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_load(&self) -> MutexGuard<'_, Load> {
        self.load.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_home_pids(&self) -> MutexGuard<'_, HashMap<ProcId, u32>> {
        self.home_pids.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_waiting(&self) -> MutexGuard<'_, HashMap<ProcId, Waiting>> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_home_records(&self) -> MutexGuard<'_, HashMap<ProcId, Record>> {
        self.home_records.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_routes(&self) -> MutexGuard<'_, HashMap<ProcId, Route>> {
        self.routes.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_reruns(&self) -> MutexGuard<'_, HashMap<ProcId, Record>> {
        self.reruns.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Why a process cannot keep the end it had on its worker.
enum Cause {
    /// The worker's loss, or an error the worker reported while starting it.
    Worker,
    /// Home withheld these paths while the process was live on its worker,
    /// so it may have gone on with an answer a run at home would not give
    /// (`docs/spec/lifecycle.md`, "Rerun procedure").
    Withheld(Vec<String>),
}

impl Cause {
    /// The first path withheld, for the log.
    fn path(self) -> Option<String> {
        match self {
            Cause::Withheld(paths) => paths.into_iter().next(),
            Cause::Worker => None,
        }
    }
}

struct RemoteRun {
    worker: usize,
    request: Spawn,
    record: Record,
}

/// What one process's lane has done so far.
#[derive(Default)]
struct LaneState {
    /// Output of the process was dropped, so its exit is not the whole run.
    dropped_output: bool,
}

/// A frame on its process's lane, with where home's journal stood when the
/// frame came off the worker's stream.
struct Laned {
    frame: Frame,
    journal_seq: u64,
}

#[derive(Clone, Copy)]
struct RouteKey {
    worker: usize,
    id: ProcId,
}

fn exit_and_signal(outcome: Outcome) -> (Option<i32>, Option<i32>) {
    match outcome {
        Outcome::Exited(ExitStatus::Code(c)) => (Some(c), None),
        Outcome::Exited(ExitStatus::Signal(s)) => (None, Some(s)),
        Outcome::Unknown => (None, None),
    }
}

fn seen_by(request: &Request, decision: &Decision) -> Seen {
    let chosen = |w: &usize| request.offers.iter().find(|o| o.worker == *w);
    let worker = match &decision.target {
        Target::Worker(w) => chosen(w).map(|o| o.machine),
        Target::Home => None,
    };
    Seen {
        home: request.home,
        worker,
        offered: request
            .offers
            .iter()
            .map(|o| (o.worker, o.machine))
            .collect(),
    }
}

/// The machine event that says a worker was lost.
fn lost_event(link: &WorkerLink, reason: LossReason) -> Body {
    Body::Machine {
        machine: link.name.clone(),
        state: LinkState::Lost,
        transport: Some(link.transport.into()),
        slots: Some(link.threads),
        reason: reason.as_str().into(),
        why: Some(format!("lost ({})", reason.as_str())),
        fix: reason.fix().map(String::from),
    }
}

/// The line that says a worker went away and what that does to the run.
fn lost_line(name: &str, reason: &str, running: usize) -> String {
    let effect = match running {
        0 => "no process was running there".to_string(),
        1 => "1 process there runs again at home".to_string(),
        n => format!("{n} processes there run again at home"),
    };
    format!("xcom: worker {name} LOST ({reason}); {effect}.")
}

/// Home's slots: its threads less one, for the broker.
pub fn home_slots() -> u32 {
    crate::agent::available_threads().saturating_sub(1).max(1)
}

fn placement_frame(record: &Record, place: Place, jobserver: String) -> Frame {
    Frame::Placement {
        id: record.id,
        place,
        reason: record.decision.reason.clone(),
        jobserver,
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, millis)
}

fn millis(d: std::time::Duration) -> u64 {
    d.as_millis() as u64
}

/// From the process's exit on the worker to its exit frame at home, with no
/// shared clock: the started and exit frames take the same one-way trip, so
/// the home time between them less the worker's run time is what the exit
/// waited for (the last puts, output and the trip home).
fn exit_to_home_us(record: &Record) -> Option<u64> {
    let between = record.remote.exit_seen? - record.started?;
    let run = record.remote.times?.run_us;
    Some((between.as_micros() as u64).saturating_sub(run))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;

    fn lost_machine_fix(reason: LossReason) -> Option<String> {
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        match lost_event(&link, reason) {
            Body::Machine { fix, .. } => fix,
            other => panic!("expected a machine event, got {other:?}"),
        }
    }

    #[test]
    fn a_broken_link_says_where_to_look_and_how_to_pair_again() {
        let fix = lost_machine_fix(LossReason::LinkDead).expect("a fix for link_dead");
        assert!(fix.contains("xcom trust add"), "{fix}");
    }

    #[test]
    fn a_loss_with_nothing_to_do_has_no_fix() {
        assert_eq!(lost_machine_fix(LossReason::AgentExit), None);
    }

    fn idle_machine() -> Machine {
        Machine {
            slots: 4,
            running: 0,
            capacity: 4.0,
            speed: 1.0,
            slope: 0.0,
        }
    }

    fn record(id: ProcId, target: Target) -> Record {
        Record {
            id,
            argv0: "rustc".into(),
            crate_name: None,
            unit: None,
            decision: Decision {
                target,
                reason: "test".into(),
            },
            seen: Seen {
                home: idle_machine(),
                worker: None,
                offered: Vec::new(),
            },
            received: Instant::now(),
            started: None,
            remote: RemoteTiming::default(),
            rerun: None,
            rerun_path: None,
            removed: [0; 2],
        }
    }

    /// A broker with one in-memory worker whose run has just ended: the
    /// state a process placed a moment before `shutting_down` finds when it
    /// goes on to insert its route.
    fn broker_after_the_end_of_the_run() -> (Arc<Broker>, PrivateDir) {
        let dir = PrivateDir::create("core-test").unwrap();
        let config = BrokerConfig {
            mode: PlaceMode::Remote,
            roots: Vec::new(),
            writable: Vec::new(),
            log: None,
            rerun_on_loss: true,
            rerun_every_placed: false,
            clean_up_lost: true,
            home_box: Jobserver::create_by_path(dir.path(), 4).unwrap(),
            shared: Arc::new(SharedJobserver::create(dir.path(), 4).unwrap()),
            slope: 0.0,
            speeds: Vec::new(),
            programs: Vec::new(),
            hub: Arc::new(Hub::silent()),
        };
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        let broker = Arc::new(Broker::new(config, vec![link]));
        broker.shutting_down.store(true, Ordering::SeqCst);
        broker.end_what_is_left();
        (broker, dir)
    }

    fn wait_for_done(broker: &Broker, count: u32) {
        let until = Instant::now() + Duration::from_secs(3);
        while broker.config.hub.snapshot().job.done < count {
            assert!(Instant::now() < until, "no process_exited after 3 s");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_remote_process_placed_just_before_the_end_of_the_run_has_its_end() {
        let (broker, _dir) = broker_after_the_end_of_the_run();
        broker.lock_load().workers[0] += 1;
        let (_stub, server) = UnixStream::pair().unwrap();
        let run = RemoteRun {
            worker: 0,
            request: Spawn {
                id: 0,
                argv: vec![b"rustc".to_vec()],
                cwd: b"/".to_vec(),
                env: Vec::new(),
                nice: 0,
            },
            record: record(7, Target::Worker(0)),
        };
        let serving = Arc::clone(&broker);
        std::thread::spawn(move || serving.serve_remote(server, run));
        wait_for_done(&broker, 1);
        assert!(broker.lock_routes().is_empty(), "a route outlived the run");
    }

    #[test]
    fn a_stuck_agent_is_told_when_its_stream_ending_was_lost_without_an_event() {
        let (broker, _dir) = broker_after_the_end_of_the_run();
        let link = broker.worker(0);
        // While the broker shuts down the loss is marked and nothing is said.
        broker.on_worker_lost(0, LossReason::AgentExit);
        broker.say_agent_stuck(&link);
        let snapshot = broker.config.hub.snapshot();
        let row = snapshot.machines.iter().find(|m| m.name == "w").unwrap();
        assert_eq!(row.reason.as_deref(), Some("shutdown_timeout"));
        assert_eq!(snapshot.problems, 1);
    }

    #[test]
    fn a_stuck_agent_does_not_replace_the_reason_a_worker_was_lost_for() {
        let (broker, _dir) = broker_after_the_end_of_the_run();
        let link = broker.worker(0);
        assert!(link.mark_lost(LossReason::LinkDead));
        broker.emit(lost_event(&link, LossReason::LinkDead));
        link.mark_lost(LossReason::ShutdownTimeout);
        broker.say_agent_stuck(&link);
        let machines = broker.config.hub.snapshot().machines;
        let row = machines.iter().find(|m| m.name == "w").unwrap();
        assert_eq!(row.reason.as_deref(), Some("link_dead"));
    }

    #[test]
    fn a_home_process_placed_just_before_the_end_of_the_run_has_its_end() {
        let (broker, _dir) = broker_after_the_end_of_the_run();
        broker.lock_load().home += 1;
        let (_stub, server) = UnixStream::pair().unwrap();
        let serving = Arc::clone(&broker);
        let record = record(8, Target::Home);
        std::thread::spawn(move || serving.serve_home(server, record));
        wait_for_done(&broker, 1);
    }

    #[test]
    fn a_worker_added_mid_run_is_placed_from_its_first_heartbeat() {
        let dir = PrivateDir::create("late-worker").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = BrokerConfig {
            mode: PlaceMode::Remote,
            roots: vec![root.clone()],
            writable: vec![root.clone()],
            log: None,
            rerun_on_loss: true,
            rerun_every_placed: false,
            clean_up_lost: true,
            home_box: Jobserver::create_by_path(dir.path(), 4).unwrap(),
            shared: Arc::new(SharedJobserver::create(dir.path(), 4).unwrap()),
            slope: 0.0,
            speeds: Vec::new(),
            programs: Vec::new(),
            hub: Arc::new(Hub::silent()),
        };
        let broker = Arc::new(Broker::new(config, Vec::new()));
        let argv: Vec<OsString> = ["rustc", "--crate-type", "lib", "--crate-name", "a"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let (first, _) = broker.place(&argv, &root, 0).unwrap();
        assert_eq!(first.target, Target::Home);
        broker.lock_load().home -= 1;

        let (mut agent_tx, broker_rx) = UnixStream::pair().unwrap();
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        let index = broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .expect("broker accepts worker before shutdown");
        assert_eq!(index, 0);
        assert_eq!(broker.config.shared.available(), 8);

        write_frame(
            &mut agent_tx,
            &Frame::Heartbeat {
                capacity_milli: 4000,
                running: 0,
                speed_milli: 1000,
            },
        )
        .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while broker.worker(0).capacity() == 0.0 {
            assert!(Instant::now() < until, "heartbeat was not recorded");
            std::thread::sleep(Duration::from_millis(5));
        }

        let (second, _) = broker.place(&argv, &root, 0).unwrap();
        assert_eq!(second.target, Target::Worker(0));
        broker.lock_load().workers[0] -= 1;
        broker.shut_down_workers(&|| false);
        drop(agent_tx);
    }

    #[test]
    fn add_worker_refuses_a_worker_once_shutting_down() {
        let (broker, _dir) = broker_after_the_end_of_the_run();
        let link = WorkerLink::in_memory("late", FrameSink::new(io::sink()), None);
        let rejected = broker.add_worker(link, Box::new(io::empty()), None);
        assert!(rejected.is_err());
    }

    fn late_broker(mode: PlaceMode, dir: &PrivateDir) -> (Arc<Broker>, PathBuf) {
        test_broker(mode, dir, 4, None)
    }

    fn test_broker(
        mode: PlaceMode,
        dir: &PrivateDir,
        slots: u32,
        log: Option<ProcessLog>,
    ) -> (Arc<Broker>, PathBuf) {
        let root = dir.path().canonicalize().unwrap();
        let config = BrokerConfig {
            mode,
            roots: vec![root.clone()],
            writable: vec![root.clone()],
            log,
            rerun_on_loss: true,
            rerun_every_placed: false,
            clean_up_lost: true,
            home_box: Jobserver::create_by_path(dir.path(), slots).unwrap(),
            shared: Arc::new(SharedJobserver::create(dir.path(), 4).unwrap()),
            slope: 0.0,
            speeds: Vec::new(),
            programs: Vec::new(),
            hub: Arc::new(Hub::silent()),
        };
        let mut broker = Broker::new(config, Vec::new());
        broker.home_slots = slots;
        (Arc::new(broker), root)
    }

    fn lib_argv() -> Vec<OsString> {
        ["rustc", "--crate-type", "lib", "--crate-name", "a"]
            .into_iter()
            .map(OsString::from)
            .collect()
    }

    #[test]
    fn a_late_worker_that_never_heartbeats_gets_no_process() {
        let dir = PrivateDir::create("late-no-hb").unwrap();
        let (broker, root) = late_broker(PlaceMode::Remote, &dir);
        let argv = lib_argv();
        let (agent_tx, broker_rx) = UnixStream::pair().unwrap();
        let link = WorkerLink::in_memory("silent", FrameSink::new(io::sink()), None);
        broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .unwrap();

        let (before_probe, _) = broker.place(&argv, &root, 0).unwrap();
        assert_eq!(before_probe.target, Target::Home);
        broker.lock_load().home -= 1;

        broker.worker(0).expire_probe_for_test();
        let (after_probe, _) = broker.place(&argv, &root, 0).unwrap();
        assert_eq!(after_probe.target, Target::Home);
        broker.lock_load().home -= 1;

        assert!(
            broker
                .offers(&[(0, Ok(()))], &broker.lock_load())
                .is_empty(),
            "silent late worker must not be offered to placement"
        );
        broker
            .on_worker_frame(
                0,
                Frame::Heartbeat {
                    capacity_milli: 0,
                    running: 0,
                    speed_milli: 1000,
                },
            )
            .unwrap();
        assert!(
            broker
                .offers(&[(0, Ok(()))], &broker.lock_load())
                .is_empty(),
            "late worker reporting zero capacity must not be offered"
        );

        broker.shut_down_workers(&|| false);
        drop(agent_tx);
    }

    #[test]
    fn a_failed_token_write_for_a_late_worker_does_not_shrink_the_shared_pool() {
        let dir = PrivateDir::create("late-full-fifo").unwrap();
        let (broker, _) = late_broker(PlaceMode::Auto, &dir);
        let filler = broker.config.shared.fill_for_test();
        let (agent_tx, broker_rx) = UnixStream::pair().unwrap();
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .unwrap();
        assert_eq!(broker.worker(0).shared_tokens(), 0);

        broker.config.shared.drain_for_test(filler);
        assert_eq!(broker.config.shared.available(), 4);

        broker.on_worker_lost(0, LossReason::LinkDead);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(broker.config.shared.available(), 4);
        broker.shut_down_workers(&|| false);
        drop(agent_tx);
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn captured_events(capture: &Capture) -> Vec<crate::live::event::Event> {
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter_map(crate::live::event::parse_line)
            .collect()
    }

    fn captured_machine_states(capture: &Capture, name: &str) -> Vec<LinkState> {
        captured_events(capture)
            .into_iter()
            .filter_map(|e| match e.body {
                Body::Machine { machine, state, .. } if machine == name => Some(state),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn auto_sends_third_process_to_idle_worker_when_home_borrows_fifo_token() {
        use std::io::Write;

        let dir = PrivateDir::create("auto-idle-worker-borrowed-token").unwrap();
        let (broker, root) = test_broker(PlaceMode::Auto, &dir, 2, None);
        broker.measure_first(0);
        let (worker, _) = broker
            .attach_late_worker(
                WorkerLink::in_memory("slow", FrameSink::new(io::sink()), None),
                Some(0.1),
            )
            .map_err(|w| w.name.clone())
            .unwrap();
        broker
            .on_worker_frame(
                worker,
                Frame::Heartbeat {
                    capacity_milli: 4000,
                    running: 0,
                    speed_milli: 1000,
                },
            )
            .unwrap();

        // A runs at home and borrows the remaining FIFO token.
        let (first, _) = broker.place(&lib_argv(), &root, 0).unwrap();
        assert_eq!(first.target, Target::Home);
        let first_slot = broker.config.home_box.acquire().unwrap();
        let mut fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.path().join("jobserver.fifo"))
            .unwrap();
        let mut borrowed = [0u8; 1];
        fifo.read_exact(&mut borrowed).unwrap();

        // B claims home's second placement slot and waits for A's token.
        let (second, _) = broker.place(&lib_argv(), &root, 0).unwrap();
        assert_eq!(second.target, Target::Home);
        let (b_tx, b_rx) = mpsc::channel();
        let b_home = Arc::clone(&broker.config.home_box);
        let b_waiter = std::thread::spawn(move || {
            let _token = b_home.acquire().unwrap();
            let _ = b_tx.send(());
        });

        // While A waits for C to start, C sees home full and runs on the idle worker.
        let (third, _) = broker.place(&lib_argv(), &root, 0).unwrap();
        assert_eq!(third.target, Target::Worker(worker));

        fifo.write_all(&borrowed).unwrap();
        drop(first_slot);
        b_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        b_waiter.join().unwrap();
    }

    #[test]
    fn returning_a_home_token_does_not_block_remote_placement() {
        let dir = PrivateDir::create("home-token-return-remote").unwrap();
        let (broker, root) = test_broker(PlaceMode::Auto, &dir, 1, None);
        broker.measure_first(0);
        let (worker, _) = broker
            .attach_late_worker(
                WorkerLink::in_memory("w", FrameSink::new(io::sink()), None),
                None,
            )
            .map_err(|w| w.name.clone())
            .unwrap();
        broker
            .on_worker_frame(
                worker,
                Frame::Heartbeat {
                    capacity_milli: 4000,
                    running: 0,
                    speed_milli: 1000,
                },
            )
            .unwrap();

        let (releasing_tx, releasing_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        broker.config.home_box.on_release_for_test(move || {
            let _ = releasing_tx.send(());
            let _ = finish_rx.recv();
        });

        let (stub, server) = UnixStream::pair().unwrap();
        drop(stub);
        let serving = Arc::clone(&broker);
        let first = std::thread::spawn(move || {
            serving.lock_load().home += 1;
            serving.serve_home(server, record(7, Target::Home));
        });
        releasing_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let (placed_tx, placed_rx) = mpsc::channel();
        let placing = Arc::clone(&broker);
        let second = std::thread::spawn(move || {
            let (decision, _) = placing.place(&lib_argv(), &root, 0).unwrap();
            let _ = placed_tx.send(decision.target);
        });
        let answer = placed_rx.recv_timeout(Duration::from_secs(2));
        let _ = finish_tx.send(());
        first.join().unwrap();
        second.join().unwrap();
        assert_eq!(answer.unwrap(), Target::Worker(worker));
    }

    #[test]
    fn a_rerun_at_home_can_wait_for_a_new_home_process() {
        let dir = PrivateDir::create("rerun-needs-home-slot").unwrap();
        let (broker, root) = test_broker(PlaceMode::Auto, &dir, 1, None);
        broker.expect_late_workers();
        let (worker, _) = broker
            .attach_late_worker(
                WorkerLink::in_memory("w", FrameSink::new(io::sink()), None),
                None,
            )
            .map_err(|w| w.name.clone())
            .unwrap();
        let (mut stub, server) = UnixStream::pair().unwrap();
        broker.lock_load().workers[worker] = 1;
        assert!(broker
            .insert_route(Route {
                worker,
                stub: FrameSink::new(server),
                record: record(7, Target::Worker(worker)),
                lane: None,
                orphaned: false,
            })
            .is_none());
        broker.on_worker_lost(worker, LossReason::LinkDead);
        assert!(matches!(
            read_frame(&mut stub),
            Ok(Some(Frame::Rerun { id: 7, .. }))
        ));
        assert_eq!(broker.lock_load().home, 1);

        // A's stub stays open while its rerun waits for B to start. After the
        // late-worker wait cap, B goes home and takes the free jobserver slot.
        let (tx, rx) = mpsc::channel();
        let placing = Arc::clone(&broker);
        let request = std::thread::spawn(move || {
            let (decision, _) = placing.place(&lib_argv(), &root, 0).unwrap();
            let _slot = placing.config.home_box.acquire().unwrap();
            let _ = tx.send(decision.target);
        });
        let answer = rx.recv_timeout(LATE_WAIT + Duration::from_secs(2));
        broker.on_stub_ended(RouteKey { worker, id: 7 });
        request.join().unwrap();
        assert_eq!(answer.unwrap(), Target::Home);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_final_empty_source_does_not_wait_for_a_slow_log_reader() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let dir = PrivateDir::create("slow-home-log").unwrap();
        let path = dir.path().join("log");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &path,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        let log = ProcessLog::create(&path).unwrap();
        let mut filler = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        for chunk in [&[0; 4096][..], &[0; 1][..]] {
            while filler.write_all(chunk).is_ok() {}
        }

        let (broker, root) = test_broker(PlaceMode::Auto, &dir, 1, Some(log));
        let (stub, server) = UnixStream::pair().unwrap();
        drop(stub);
        let serving = Arc::clone(&broker);
        let first = std::thread::spawn(move || {
            serving.lock_load().home += 1;
            serving.serve_home(server, record(7, Target::Home));
        });
        wait_for_done(&broker, 1);

        let (tx, rx) = mpsc::channel();
        let placing = Arc::clone(&broker);
        let second = std::thread::spawn(move || {
            let (decision, _) = placing.place(&lib_argv(), &root, 0).unwrap();
            let _slot = placing.config.home_box.acquire().unwrap();
            let _ = tx.send(decision.target);
        });
        let answer = rx.recv_timeout(Duration::from_secs(3));
        drop(reader);
        first.join().unwrap();
        second.join().unwrap();
        assert_eq!(answer.unwrap(), Target::Home);
    }

    #[test]
    fn a_late_worker_places_queued_work_within_500_ms_of_connected() {
        let dir = PrivateDir::create("late-queued-work").unwrap();
        let (broker, root) = late_broker(PlaceMode::Auto, &dir);
        let capture = Capture::default();
        broker
            .config
            .hub
            .add_sink("test", Box::new(capture.clone()));
        broker.measure_first(0);
        broker.expect_late_workers();
        broker.lock_load().home = i64::from(broker.home_slots);

        let (decided_or_waiting, attempted) = mpsc::channel();
        *broker.slot_wait_started.lock().unwrap() = Some(decided_or_waiting.clone());
        let (mut stub, server) = UnixStream::pair().unwrap();
        write_frame(
            &mut stub,
            &Frame::Spawn(Spawn {
                id: 0,
                argv: lib_argv().into_iter().map(OsString::into_vec).collect(),
                cwd: root.into_os_string().into_vec(),
                env: Vec::new(),
                nice: 0,
            }),
        )
        .unwrap();
        // Observe placement via events. Closing the stub also lets an
        // incorrect home placement return without waiting on this test's PID.
        drop(stub);
        let placing = Arc::clone(&broker);
        let request = std::thread::spawn(move || {
            placing.serve_stub(server);
            let _ = decided_or_waiting.send(());
        });
        // Wait for the first decision even if it wrongly commits to home.
        attempted.recv_timeout(Duration::from_secs(3)).unwrap();

        let (mut agent, broker_rx) = UnixStream::pair().unwrap();
        let sink = FrameSink::new(broker_rx.try_clone().unwrap());
        let mut link = WorkerLink::in_memory("late", sink, None);
        link.transport = "tls";
        broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .unwrap();
        let deadline = Instant::now() + Duration::from_millis(500);
        agent
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let probe = read_frame(&mut agent);
        let report = write_frame(
            &mut agent,
            &Frame::Heartbeat {
                capacity_milli: 4000,
                running: 0,
                speed_milli: 1000,
            },
        );
        let _ = attempted.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        {
            let _load = broker.lock_load();
            broker.shutting_down.store(true, Ordering::SeqCst);
            broker.slot_freed.notify_all();
        }
        request.join().unwrap();

        assert!(matches!(probe, Ok(Some(Frame::Probe { nice: 0 }))));
        report.unwrap();
        let events = captured_events(&capture);
        let [queued, connected, placed, ..] = events.as_slice() else {
            panic!("expected ProcessQueued, Connected, and ProcessPlaced: {events:?}");
        };
        assert!(matches!(&queued.body, Body::ProcessQueued { id: 1, .. }));
        assert!(
            matches!(&connected.body, Body::Machine { machine, state: LinkState::Connected, .. } if machine == "late"),
            "expected Connected before placement: {events:?}"
        );
        assert!(
            matches!(&placed.body, Body::ProcessPlaced { id: 1, worker: Some(worker), .. } if worker == "late")
                && (connected.ts_ms..=connected.ts_ms + 500).contains(&placed.ts_ms),
            "expected remote placement within 500 ms of Connected: {events:?}"
        );
    }

    #[test]
    fn queued_work_waits_for_a_late_worker_that_joined_after_the_source_went_final() {
        let dir = PrivateDir::create("late-final-source").unwrap();
        let (broker, root) = late_broker(PlaceMode::Auto, &dir);
        let capture = Capture::default();
        broker
            .config
            .hub
            .add_sink("test", Box::new(capture.clone()));
        broker.measure_first(0);
        broker.expect_late_workers();
        broker.lock_load().home = i64::from(broker.home_slots);

        let (decided_or_waiting, attempted) = mpsc::channel();
        *broker.slot_wait_started.lock().unwrap() = Some(decided_or_waiting.clone());
        let (mut stub, server) = UnixStream::pair().unwrap();
        write_frame(
            &mut stub,
            &Frame::Spawn(Spawn {
                id: 0,
                argv: lib_argv().into_iter().map(OsString::into_vec).collect(),
                cwd: root.into_os_string().into_vec(),
                env: Vec::new(),
                nice: 0,
            }),
        )
        .unwrap();
        // Observe placement via events. Closing the stub also lets an
        // incorrect home placement return without waiting on this test's PID.
        drop(stub);
        let placing = Arc::clone(&broker);
        let request = std::thread::spawn(move || {
            placing.serve_stub(server);
            let _ = decided_or_waiting.send(());
        });
        // Wait for the first decision even if it wrongly commits to home.
        attempted.recv_timeout(Duration::from_secs(3)).unwrap();

        let (mut agent, broker_rx) = UnixStream::pair().unwrap();
        let sink = FrameSink::new(broker_rx.try_clone().unwrap());
        let mut link = WorkerLink::in_memory("late", sink, None);
        link.transport = "tls";
        broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .unwrap();
        // The source's final answer listed this worker, so the poller ends as
        // soon as the admission returns; the worker has not yet reported.
        broker.finish_late_workers();
        std::thread::sleep(Duration::from_millis(100));
        let deadline = Instant::now() + Duration::from_millis(900);
        agent
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let probe = read_frame(&mut agent);
        let report = write_frame(
            &mut agent,
            &Frame::Heartbeat {
                capacity_milli: 4000,
                running: 0,
                speed_milli: 1000,
            },
        );
        let _ = attempted.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        {
            let _load = broker.lock_load();
            broker.shutting_down.store(true, Ordering::SeqCst);
            broker.slot_freed.notify_all();
        }
        request.join().unwrap();

        assert!(matches!(probe, Ok(Some(Frame::Probe { nice: 0 }))));
        report.unwrap();
        let events = captured_events(&capture);
        let [queued, connected, placed, ..] = events.as_slice() else {
            panic!("expected ProcessQueued, Connected, and ProcessPlaced: {events:?}");
        };
        assert!(matches!(&queued.body, Body::ProcessQueued { id: 1, .. }));
        assert!(
            matches!(&connected.body, Body::Machine { machine, state: LinkState::Connected, .. } if machine == "late"),
            "expected Connected before placement: {events:?}"
        );
        assert!(
            matches!(&placed.body, Body::ProcessPlaced { id: 1, worker: Some(worker), .. } if worker == "late")
                && (connected.ts_ms..=connected.ts_ms + 1000).contains(&placed.ts_ms),
            "expected remote placement, not home, within 1 s of Connected: {events:?}"
        );
    }

    #[test]
    fn queued_work_waits_for_a_late_worker_ready_1500_ms_after_the_request() {
        let dir = PrivateDir::create("late-ready-1500").unwrap();
        let (broker, root) = late_broker(PlaceMode::Auto, &dir);
        broker.measure_first(0);
        broker.expect_late_workers();
        broker.lock_load().home = i64::from(broker.home_slots);

        let placing = Arc::clone(&broker);
        let request =
            std::thread::spawn(move || placing.place(&lib_argv(), &root, 0).map(|(d, _)| d.target));
        std::thread::sleep(Duration::from_millis(1500));
        let (mut agent, broker_rx) = UnixStream::pair().unwrap();
        let mut link =
            WorkerLink::in_memory("late", FrameSink::new(broker_rx.try_clone().unwrap()), None);
        link.transport = "tls";
        broker
            .add_worker(link, Box::new(broker_rx), None)
            .map_err(|w| w.name.clone())
            .unwrap();
        write_frame(
            &mut agent,
            &Frame::Heartbeat {
                capacity_milli: 4000,
                running: 0,
                speed_milli: 1000,
            },
        )
        .unwrap();
        let target = request.join().unwrap();
        broker.shutting_down.store(true, Ordering::SeqCst);

        assert!(
            matches!(target, Some(Target::Worker(_))),
            "a worker ready 1.5 s after the request lost it to home: {target:?}"
        );
    }

    #[test]
    fn a_zero_capacity_heartbeat_after_the_source_goes_final_releases_placement() {
        let dir = PrivateDir::create("late-zero-capacity").unwrap();
        let (broker, root) = test_broker(PlaceMode::Auto, &dir, 1, None);
        broker.expect_late_workers();
        broker.lock_load().home = i64::from(broker.home_slots);
        let link = WorkerLink::in_memory("late", FrameSink::new(io::sink()), None);
        let (index, _) = broker
            .attach_late_worker(link, None)
            .map_err(|w| w.name.clone())
            .unwrap();
        broker.finish_late_workers();
        broker
            .on_worker_frame(
                index,
                Frame::Heartbeat {
                    capacity_milli: 0,
                    running: 0,
                    speed_milli: 1000,
                },
            )
            .unwrap();

        let (waiting, waited) = mpsc::channel();
        *broker.slot_wait_started.lock().unwrap() = Some(waiting);
        let (decision, _) = broker.place(&lib_argv(), &root, 0).unwrap();

        assert_eq!(decision.target, Target::Home);
        assert!(
            matches!(waited.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "placement waited after the late worker reported zero capacity"
        );
    }

    #[test]
    fn a_late_worker_whose_stream_ends_at_once_stays_lost_in_live_status() {
        let dir = PrivateDir::create("late-instant-eof").unwrap();
        let (broker, _) = late_broker(PlaceMode::Remote, &dir);
        let capture = Capture::default();
        broker
            .config
            .hub
            .add_sink("test", Box::new(capture.clone()));

        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        broker
            .add_worker(link, Box::new(io::empty()), None)
            .map_err(|w| w.name.clone())
            .unwrap();

        let until = Instant::now() + Duration::from_secs(3);
        while !captured_machine_states(&capture, "w").contains(&LinkState::Lost) {
            assert!(Instant::now() < until, "Lost event was not emitted");
            std::thread::sleep(Duration::from_millis(5));
        }

        let snapshot = broker.config.hub.snapshot();
        let row = snapshot.machines.iter().find(|m| m.name == "w").unwrap();
        assert_eq!(row.state, crate::live::state::RowState::Lost);
        assert_eq!(snapshot.problems, 1);
        assert_eq!(
            captured_machine_states(&capture, "w"),
            [LinkState::Connected, LinkState::Lost]
        );
        broker.shut_down_workers(&|| false);
    }

    #[test]
    fn a_late_worker_enters_watchdog_only_after_connected_and_resets_its_clock() {
        let dir = PrivateDir::create("late-watchdog").unwrap();
        let (broker, _) = late_broker(PlaceMode::Remote, &dir);
        let capture = Capture::default();
        broker
            .config
            .hub
            .add_sink("test", Box::new(capture.clone()));

        let (agent_tx, broker_rx) = UnixStream::pair().unwrap();
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        link.backdate_heard_for_test(HEARTBEAT_TIMEOUT + Duration::from_secs(5));

        let (index, added) = broker
            .attach_late_worker(link, None)
            .map_err(|w| w.name.clone())
            .unwrap();
        assert!(!added.is_watched());
        assert_eq!(added.shared_tokens(), 0);
        assert_eq!(broker.config.shared.available(), 4);

        broker.check_heartbeats();
        assert!(added.is_alive(), "unwatched late worker must not be lost");
        assert!(captured_machine_states(&capture, "w").is_empty());
        assert_eq!(added.grant_shared_tokens(&broker.config.shared), 0);
        assert_eq!(broker.config.shared.available(), 4);

        broker.activate_late_worker(index, &added, Box::new(broker_rx));
        assert!(added.is_watched());
        assert_eq!(added.shared_tokens(), 4);
        assert_eq!(broker.config.shared.available(), 8);
        assert_eq!(
            captured_machine_states(&capture, "w"),
            [LinkState::Connected]
        );

        broker.check_heartbeats();
        assert!(
            added.is_alive(),
            "heartbeat clock must start when the worker enters the watchdog"
        );

        added.backdate_heard_for_test(HEARTBEAT_TIMEOUT + Duration::from_secs(5));
        broker.check_heartbeats();
        assert_eq!(added.loss(), Some(LossReason::HeartbeatTimeout));
        assert_eq!(
            captured_machine_states(&capture, "w"),
            [LinkState::Connected, LinkState::Lost]
        );
        let until = Instant::now() + Duration::from_secs(3);
        while broker.config.shared.available() != 4 {
            assert!(Instant::now() < until, "lost worker tokens did not retire");
            std::thread::sleep(Duration::from_millis(5));
        }

        broker.shut_down_workers(&|| false);
        drop(agent_tx);
    }

    #[test]
    fn tokens_are_not_added_after_a_watched_late_worker_is_lost() {
        let dir = PrivateDir::create("late-lost-before-tokens").unwrap();
        let (broker, _) = late_broker(PlaceMode::Remote, &dir);
        let link = WorkerLink::in_memory("w", FrameSink::new(io::sink()), None);
        let (_, added) = broker
            .attach_late_worker(link, None)
            .map_err(|w| w.name.clone())
            .unwrap();
        added.start_heartbeat_watch();
        added.backdate_heard_for_test(HEARTBEAT_TIMEOUT + Duration::from_secs(5));
        broker.check_heartbeats();
        assert_eq!(added.loss(), Some(LossReason::HeartbeatTimeout));

        assert_eq!(added.grant_shared_tokens(&broker.config.shared), 0);
        assert_eq!(added.shared_tokens(), 0);
        assert_eq!(broker.config.shared.available(), 4);
        broker.shut_down_workers(&|| false);
    }
}
