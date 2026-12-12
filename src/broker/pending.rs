//! Polls a pending worker source until it is final or the command ends.

use std::collections::{HashSet, VecDeque};
use std::io::{self, Read};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};

use super::core::Broker;
use super::policy::{self, Failure};
use super::workers::{self, StartContext, WorkerSpec};
use crate::discover::report::{self, LateVerdict};
use crate::discover::source::{self, Candidate, Listing};
use crate::discover::{Admitted, Home};
use crate::fingerprint;
use crate::live::event::LinkState;
use crate::live::hub::Hub;

/// How often xcom reads a pending worker source again.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long shutdown waits for the poller and any cancelled tool probes after
/// killing an in-flight source process group; past this deadline shutdown
/// stops waiting so a source helper holding stdout cannot hang exit.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum number of late workers admitted at the same time. Extra candidates
/// wait their turn in a queue instead of spawning unbounded threads.
pub const MAX_CONCURRENT_ADMISSIONS: usize = 8;

/// Everything the polling thread needs to admit and start late workers.
pub struct PendingState {
    pub command: String,
    pub initial: Vec<Candidate>,
    pub ctx: StartContext,
    pub broker: Arc<Broker>,
    pub hub: Arc<Hub>,
}

/// Shared state passed to each late worker's admission task.
struct Shared {
    ctx: Arc<Mutex<StartContext>>,
    home: Arc<OnceLock<Result<Home>>>,
    broker: Arc<Broker>,
    hub: Arc<Hub>,
    pool: Arc<AdmissionPool>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // The poll loop and every admission task have finished.
        self.broker.finish_late_workers();
    }
}

struct PollerThread {
    handle: JoinHandle<()>,
    done: mpsc::Receiver<()>,
}

/// Handle to the thread polling a pending worker source.
pub struct Poller {
    stop: Arc<StopFlag>,
    thread: Mutex<Option<PollerThread>>,
}

impl Poller {
    pub fn start(state: PendingState) -> Self {
        state.broker.expect_late_workers();
        Self::start_with(|stop| poll_loop(state, stop))
    }

    fn start_with(run: impl FnOnce(Arc<StopFlag>) + Send + 'static) -> Self {
        let stop = Arc::new(StopFlag::new());
        let flag = Arc::clone(&stop);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            run(flag);
            let _ = done_tx.send(());
        });
        Poller {
            stop,
            thread: Mutex::new(Some(PollerThread {
                handle,
                done: done_rx,
            })),
        }
    }

    /// Stops polling, kills any in-flight source process group and tool
    /// probes, and waits at most `STOP_TIMEOUT` for them to finish. Past the
    /// deadline it detaches the poller thread so shutdown never hangs.
    pub fn stop(&self) {
        self.stop_within(STOP_TIMEOUT);
    }

    fn stop_within(&self, timeout: Duration) {
        let Some(thread) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        self.stop.signal();
        let left = deadline.saturating_duration_since(Instant::now());
        match thread.done.recv_timeout(left) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = thread.handle.join();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        self.stop.probes.wait_reaped(left);
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Default)]
struct StopState {
    stopped: bool,
    in_flight_pgid: Option<u32>,
}

struct StopFlag {
    state: Mutex<StopState>,
    changed: Condvar,
    probes: fingerprint::Cancel,
}

impl StopFlag {
    fn new() -> Self {
        StopFlag {
            state: Mutex::default(),
            changed: Condvar::new(),
            probes: fingerprint::Cancel::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, StopState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn signal(&self) {
        let mut state = self.lock();
        state.stopped = true;
        if let Some(pgid) = state.in_flight_pgid {
            let _ = crate::signals::send_group(pgid, libc::SIGKILL);
        }
        self.changed.notify_all();
        drop(state);
        self.probes.cancel();
    }

    fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Registers an in-flight source process group unless already stopped.
    fn register_in_flight(&self, pgid: u32) -> bool {
        let mut state = self.lock();
        if state.stopped {
            return false;
        }
        state.in_flight_pgid = Some(pgid);
        true
    }

    /// Clears the in-flight process group once its child has exited and
    /// returns whether shutdown was signalled.
    fn clear_in_flight(&self) -> bool {
        let mut state = self.lock();
        state.in_flight_pgid = None;
        state.stopped
    }

    /// Waits up to `duration`, returning true when signalled before it elapses.
    fn wait(&self, duration: Duration) -> bool {
        let guard = self.lock();
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, duration, |s| !s.stopped)
            .unwrap_or_else(|p| p.into_inner());
        guard.stopped
    }
}

/// Bounds concurrent late-admission threads to `limit`; extra candidates wait
/// in a FIFO queue until a running thread finishes.
struct AdmissionPool {
    limit: usize,
    state: Mutex<PoolState>,
}

#[derive(Default)]
struct PoolState {
    queue: VecDeque<Candidate>,
    running: usize,
}

struct SlotGuard {
    pool: Arc<AdmissionPool>,
    released: bool,
}

impl SlotGuard {
    fn next_or_release(&mut self, stop: &StopFlag) -> Option<Candidate> {
        let mut state = self.pool.lock();
        if stop.is_stopped() {
            state.queue.clear();
        } else if let Some(next) = state.queue.pop_front() {
            return Some(next);
        }
        state.running = state.running.saturating_sub(1);
        self.released = true;
        None
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if !self.released {
            let mut state = self.pool.lock();
            state.running = state.running.saturating_sub(1);
        }
    }
}

impl AdmissionPool {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(AdmissionPool {
            limit: limit.max(1),
            state: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn clear_queued(&self) {
        self.lock().queue.clear();
    }

    fn submit<S, F>(
        self: &Arc<Self>,
        candidate: Candidate,
        stop: &Arc<StopFlag>,
        spawn: S,
        admit: F,
    ) -> Result<(), (String, io::Error)>
    where
        S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
        F: FnMut(&Candidate, &StopFlag) + Send + 'static,
    {
        let mut state = self.lock();
        if stop.is_stopped() {
            return Ok(());
        }
        if state.running >= self.limit {
            state.queue.push_back(candidate);
            return Ok(());
        }
        state.running += 1;
        drop(state);
        let name = candidate.name.clone();
        let pool = Arc::clone(self);
        let stop_flag = Arc::clone(stop);
        let task = Box::new(move || run_admissions(pool, candidate, stop_flag, admit));
        if let Err(e) = spawn(task) {
            let mut state = self.lock();
            state.running = state.running.saturating_sub(1);
            return Err((name, e));
        }
        Ok(())
    }
}

fn run_admissions<F>(pool: Arc<AdmissionPool>, first: Candidate, stop: Arc<StopFlag>, mut admit: F)
where
    F: FnMut(&Candidate, &StopFlag),
{
    let mut guard = SlotGuard {
        pool,
        released: false,
    };
    let mut current = first;
    loop {
        if stop.is_stopped() {
            guard.next_or_release(&stop);
            return;
        }
        admit(&current, &stop);
        match guard.next_or_release(&stop) {
            Some(next) => current = next,
            None => return,
        }
    }
}

fn poll_loop(state: PendingState, stop: Arc<StopFlag>) {
    let PendingState {
        command,
        initial,
        ctx,
        broker,
        hub,
    } = state;
    let shared = Arc::new(Shared {
        ctx: Arc::new(Mutex::new(ctx)),
        home: Arc::new(OnceLock::new()),
        broker,
        hub,
        pool: AdmissionPool::new(MAX_CONCURRENT_ADMISSIONS),
    });
    let ctx = Arc::clone(&shared.ctx);
    let home = Arc::clone(&shared.home);
    let prepare_stop = Arc::clone(&stop);
    std::thread::spawn(move || {
        let _ = home.set(prepare_home(&ctx, &prepare_stop.probes));
    });
    let mut seen = HashSet::new();
    for candidate in take_unseen(&mut seen, initial) {
        if stop.is_stopped() {
            shared.pool.clear_queued();
            return;
        }
        dispatch_candidate(&shared, candidate, &stop);
    }
    while !stop.wait(POLL_INTERVAL) {
        let listing = match fetch_cancellable(&command, &stop) {
            Ok(Some(listing)) => listing,
            Ok(None) => {
                shared.pool.clear_queued();
                return;
            }
            Err(e) => {
                shared.hub.console().loud(&format!("xcom: {e:#}"));
                return;
            }
        };
        if stop.is_stopped() {
            shared.pool.clear_queued();
            return;
        }
        for candidate in take_unseen(&mut seen, listing.workers) {
            if stop.is_stopped() {
                shared.pool.clear_queued();
                return;
            }
            dispatch_candidate(&shared, candidate, &stop);
        }
        if !listing.pending {
            return;
        }
    }
    shared.pool.clear_queued();
}

/// Runs the worker source in its own process group so shutdown kills and reaps
/// it promptly. Returns `Ok(None)` when cancelled by `stop`.
fn fetch_cancellable(command: &str, stop: &StopFlag) -> Result<Option<Listing>> {
    if stop.is_stopped() {
        return Ok(None);
    }
    let mut child = source::spawn(command)?;
    let pgid = child.id();
    if !stop.register_in_flight(pgid) {
        let _ = crate::signals::send_group(pgid, libc::SIGKILL);
        let _ = child.wait();
        return Ok(None);
    }
    let mut stdout = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut stdout);
    }
    let _ = wait_until_exited(pgid);
    let cancelled = stop.clear_in_flight();
    let status = child.wait();
    if cancelled {
        return Ok(None);
    }
    let status =
        status.with_context(|| format!("cannot wait for the worker source `{command}`"))?;
    Ok(Some(source::finish(command, status, &stdout)?))
}

/// Blocks until `pid` has exited without reaping it, keeping `in_flight_pgid`
/// pinned to this process until `clear_in_flight` runs.
fn wait_until_exited(pid: u32) -> io::Result<()> {
    let pid = Pid::from_raw(pid as i32).ok_or_else(|| io::Error::other("pid 0"))?;
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn take_unseen(seen: &mut HashSet<String>, candidates: Vec<Candidate>) -> Vec<Candidate> {
    candidates
        .into_iter()
        .filter(|c| seen.insert(c.name.clone()))
        .collect()
}

/// Admits one newly listed candidate through the bounded late-admission pool so
/// a stalled endpoint cannot hide a healthy worker listed later and large
/// batches cannot exhaust OS threads. Non-TLS candidates are left out without
/// touching `known_hosts`.
fn dispatch_candidate(shared: &Arc<Shared>, candidate: Candidate, stop: &Arc<StopFlag>) {
    if !candidate.is_tls_worker() {
        report_left_out(&shared.hub, &non_tls_failure(&candidate));
        return;
    }
    let shared_for_task = Arc::clone(shared);
    let submitted = shared.pool.submit(
        candidate,
        stop,
        |task| std::thread::Builder::new().spawn(task).map(drop),
        move |candidate, stop| admit_and_start_one(&shared_for_task, candidate, stop),
    );
    if let Err((name, e)) = submitted {
        if !stop.is_stopped() {
            report_left_out(&shared.hub, &spawn_failure(&name, &e));
        }
    }
}

fn non_tls_failure(candidate: &Candidate) -> Failure {
    Failure {
        name: crate::discover::one_line(&candidate.name),
        state: LinkState::LeftOut,
        reason: "not_admitted",
        why: "a worker that joins after the start must be a TLS worker".into(),
        fix: None,
    }
}

fn spawn_failure(name: &str, error: &io::Error) -> Failure {
    Failure {
        name: crate::discover::one_line(name),
        state: LinkState::LeftOut,
        reason: "start_failed",
        why: crate::discover::one_line(&format!("cannot start admission thread: {error}")),
        fix: None,
    }
}

fn admit_and_start_one(shared: &Shared, candidate: &Candidate, stop: &StopFlag) {
    if stop.is_stopped() {
        return;
    }
    let home = shared.home.wait();
    if stop.is_stopped() {
        return;
    }
    let result = match home {
        Ok(home) => report::admit_late_tls(home, candidate),
        Err(e) => {
            shared.hub.console().loud(&format!("xcom: {e:#}"));
            return;
        }
    };
    let admitted = match result {
        Ok(LateVerdict::Admitted(admitted)) => admitted,
        Ok(LateVerdict::LeftOut(miss)) => {
            if !stop.is_stopped() {
                report_left_out(&shared.hub, &Failure::from(miss));
            }
            return;
        }
        Err(e) => {
            if !stop.is_stopped() {
                shared.hub.console().loud(&format!("xcom: {e:#}"));
            }
            return;
        }
    };
    if stop.is_stopped() {
        return;
    }
    start_late_worker(shared, admitted, stop);
}

fn start_late_worker(shared: &Shared, admitted: Box<Admitted>, stop: &StopFlag) {
    let speed = admitted.speed;
    let spec = WorkerSpec::Admitted(admitted);
    let ctx = match prepared_context(&shared.ctx, &stop.probes) {
        Ok(ctx) => ctx,
        Err(e) => {
            report_start_error(shared, &spec, &e, stop);
            return;
        }
    };
    if stop.is_stopped() {
        return;
    }
    let result = start_and_attach_late_worker(
        stop,
        || workers::start(&spec, &ctx),
        |worker| shared.broker.add_worker(worker.link, worker.frames, speed),
    );
    if let Err(e) = result {
        report_start_error(shared, &spec, &e, stop);
    }
}

fn start_and_attach_late_worker(
    stop: &StopFlag,
    start: impl FnOnce() -> Result<workers::Started>,
    add: impl FnOnce(workers::Started) -> Result<usize, Box<workers::WorkerLink>>,
) -> Result<()> {
    let worker = start()?;
    if stop.is_stopped() {
        worker.link.shut_down(&|| false);
        return Ok(());
    }
    if let Err(link) = add(worker) {
        link.shut_down(&|| false);
    }
    Ok(())
}

fn report_start_error(shared: &Shared, spec: &WorkerSpec, error: &anyhow::Error, stop: &StopFlag) {
    let failure = policy::classify(spec.name(), error);
    workers::void_admission(spec.name(), error);
    if !stop.is_stopped() {
        report_left_out(&shared.hub, &failure);
    }
}

fn report_left_out(hub: &Hub, failure: &Failure) {
    hub.emit(policy::machine_event(failure));
    hub.console().loud(&format!(
        "xcom: worker {}: {}; left out",
        failure.name, failure.why
    ));
}

fn prepared_context(
    ctx: &Mutex<StartContext>,
    cancel: &fingerprint::Cancel,
) -> Result<StartContext> {
    let mut guard = ctx.lock().unwrap_or_else(|p| p.into_inner());
    if cancel.is_cancelled() {
        return Ok(guard.clone());
    }
    if guard.tls.is_none() {
        guard.tls = Some(super::load_tls_home()?);
    }
    Ok(guard.clone())
}

fn prepare_home(ctx: &Mutex<StartContext>, cancel: &fingerprint::Cancel) -> Result<Home> {
    let versions = fingerprint::local_cancellable(cancel);
    anyhow::ensure!(
        !cancel.is_cancelled(),
        "home fingerprint preparation cancelled"
    );
    let home = Home::from_versions(&versions)?;
    let mut ctx = ctx.lock().unwrap_or_else(|p| p.into_inner());
    ctx.home = versions;
    let programs = fingerprint::of_programs(&ctx.remote.programs);
    ctx.home.extend(programs);
    Ok(home)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn stat_is_zombie(stat: &str) -> bool {
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().bytes().next())
            == Some(b'Z')
    }

    fn process_is_gone(pid: i32) -> bool {
        let Some(raw) = Pid::from_raw(pid) else {
            return true;
        };
        if rustix::process::test_kill_process(raw) == Err(rustix::io::Errno::SRCH) {
            return true;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat_is_zombie(&stat),
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    struct KillOnDrop(u32);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = crate::signals::send_group(self.0, libc::SIGKILL);
            let _ = crate::signals::send(self.0, libc::SIGKILL);
        }
    }

    fn candidate(name: &str) -> Candidate {
        Candidate {
            name: name.into(),
            addresses: vec!["127.0.0.1".into()],
            ssh_port: 22,
            login: String::new(),
            worker_account: String::new(),
            host_key: None,
            arch: std::env::consts::ARCH.into(),
            device_id: Some("id".into()),
            tls_port: Some(7620),
        }
    }

    #[test]
    fn take_unseen_keeps_only_names_not_listed_before() {
        let mut seen = HashSet::from(["a".to_string()]);
        let first = take_unseen(&mut seen, vec![candidate("a"), candidate("b")]);
        let names: Vec<&str> = first.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["b"]);
        let second = take_unseen(&mut seen, vec![candidate("b"), candidate("c")]);
        let names: Vec<&str> = second.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["c"]);
    }

    #[test]
    fn stop_flag_wakes_a_waiter_immediately() {
        let stop = Arc::new(StopFlag::new());
        let flag = Arc::clone(&stop);
        let waiter = std::thread::spawn(move || flag.wait(Duration::from_secs(5)));
        stop.signal();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn a_worker_started_after_stop_is_closed_without_being_added() {
        use crate::protocol::Frame;
        use crate::sink::FrameSink;

        let stop = StopFlag::new();
        let sink = FrameSink::new(io::sink());
        let mut added = false;
        start_and_attach_late_worker(
            &stop,
            || {
                stop.signal();
                Ok(workers::Started {
                    link: workers::WorkerLink::in_memory("late", sink.clone(), None),
                    frames: Box::new(io::empty()),
                })
            },
            |_| {
                added = true;
                Ok(0)
            },
        )
        .unwrap();

        assert!(!added);
        assert_eq!(
            sink.send(&Frame::Probe { nice: 0 }).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn late_candidate_without_tls_port_and_device_id_is_rejected() {
        let mut ssh_worker = candidate("ssh-late");
        ssh_worker.tls_port = None;
        ssh_worker.device_id = None;
        ssh_worker.host_key = Some("ssh-ed25519 AAAA".into());
        assert!(!ssh_worker.is_tls_worker());

        let mut no_id = candidate("no-id");
        no_id.device_id = Some("  ".into());
        assert!(!no_id.is_tls_worker());

        let failure = non_tls_failure(&ssh_worker);
        assert_eq!(failure.name, "ssh-late");
        assert_eq!(failure.state, LinkState::LeftOut);
        assert_eq!(failure.reason, "not_admitted");
        assert_eq!(
            failure.why,
            "a worker that joins after the start must be a TLS worker"
        );
    }

    fn read_pid(path: &std::path::Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(Instant::now() < until, "no pid in {}", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn fetch_cancellable_kills_and_reaps_a_blocking_source_process_group() {
        let dir = PrivateDir::create("pending-cancel").unwrap();
        let shell_pid_path = dir.path().join("shell.pid");
        let child_pid_path = dir.path().join("child.pid");
        let cmd = format!(
            "sleep 60 & echo $! > '{c}.tmp' && mv '{c}.tmp' '{c}'; \
             echo $$ > '{s}.tmp' && mv '{s}.tmp' '{s}'; wait",
            c = child_pid_path.display(),
            s = shell_pid_path.display()
        );
        let stop = Arc::new(StopFlag::new());
        let flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || fetch_cancellable(&cmd, &flag));

        let shell_pid = read_pid(&shell_pid_path);
        let child_pid = read_pid(&child_pid_path);
        stop.signal();

        let started = Instant::now();
        let result = handle.join().unwrap().unwrap();
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));

        let pid = Pid::from_raw(shell_pid).unwrap();
        assert_eq!(
            rustix::process::test_kill_process(pid),
            Err(rustix::io::Errno::SRCH),
            "source shell {shell_pid} survived shutdown"
        );
        let until = Instant::now() + Duration::from_secs(2);
        while !process_is_gone(child_pid) {
            assert!(
                Instant::now() < until,
                "source child {child_pid} survived shutdown"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn stat_is_zombie_recognizes_z_even_with_parentheses_in_comm() {
        assert!(stat_is_zombie("42 (sleep) Z 1 41 41"));
        assert!(stat_is_zombie("42 (a ) b) Z 1 41 41"));
        assert!(!stat_is_zombie("42 (sleep) S 1 41 41"));
        assert!(!stat_is_zombie("42 (Z) R 1 41 41"));
    }

    #[test]
    fn poller_stop_detaches_after_timeout_when_helper_holds_stdout() {
        let dir = PrivateDir::create("pending-setsid").unwrap();
        let helper_pid_path = dir.path().join("helper.pid");
        let cmd = format!(
            "setsid sh -c 'echo $$ > \"{h}.tmp\" && mv \"{h}.tmp\" \"{h}\"; sleep 60' 2>/dev/null & wait",
            h = helper_pid_path.display()
        );
        let poller = Poller::start_with(move |stop| {
            let _ = fetch_cancellable(&cmd, &stop);
        });
        let helper_pid = read_pid(&helper_pid_path);
        let _cleanup = KillOnDrop(helper_pid as u32);

        let started = Instant::now();
        poller.stop();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "poller.stop() waited {elapsed:?} for a setsid helper holding stdout"
        );
    }

    #[test]
    fn late_admissions_are_bounded_and_extra_candidates_wait_their_turn() {
        let pool = AdmissionPool::new(MAX_CONCURRENT_ADMISSIONS);
        let stop = Arc::new(StopFlag::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Mutex::new(Vec::<String>::new()));
        let gate = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
        let total = MAX_CONCURRENT_ADMISSIONS + 6;

        for i in 0..total {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let done = Arc::clone(&done);
            let gate = Arc::clone(&gate);
            pool.submit(
                candidate(&format!("w-{i}")),
                &stop,
                |task| std::thread::Builder::new().spawn(task).map(drop),
                move |c, _| {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    let (lock, cv) = &*gate;
                    let mut state = lock.lock().unwrap();
                    state.0 += 1;
                    if state.0 >= MAX_CONCURRENT_ADMISSIONS {
                        state.1 = true;
                        cv.notify_all();
                    }
                    while !state.1 {
                        state = cv.wait(state).unwrap();
                    }
                    drop(state);
                    std::thread::sleep(Duration::from_millis(5));
                    done.lock().unwrap().push(c.name.clone());
                    active.fetch_sub(1, Ordering::SeqCst);
                },
            )
            .unwrap();
        }

        let until = Instant::now() + Duration::from_secs(5);
        while done.lock().unwrap().len() < total {
            assert!(Instant::now() < until, "queued candidates did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(peak.load(Ordering::SeqCst), MAX_CONCURRENT_ADMISSIONS);
        while pool.lock().running > 0 {
            assert!(Instant::now() < until, "admission slots did not drain");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_spawn_failure_leaves_that_worker_out_without_panicking() {
        let pool = AdmissionPool::new(MAX_CONCURRENT_ADMISSIONS);
        let stop = Arc::new(StopFlag::new());
        let hub = Arc::new(Hub::silent());
        let err = pool
            .submit(
                candidate("bad-spawn"),
                &stop,
                |_| Err(io::Error::new(io::ErrorKind::WouldBlock, "thread limit")),
                |_, _| {},
            )
            .unwrap_err();
        assert_eq!(err.0, "bad-spawn");
        assert_eq!(pool.lock().running, 0);

        report_left_out(&hub, &spawn_failure(&err.0, &err.1));
        let snap = hub.snapshot();
        let row = snap
            .machines
            .iter()
            .find(|m| m.name == "bad-spawn")
            .unwrap();
        assert_eq!(row.state, crate::live::state::RowState::LeftOut);
        assert_eq!(row.reason.as_deref(), Some("start_failed"));
        assert!(row.why.as_deref().unwrap().contains("thread limit"));
    }

    #[test]
    fn a_program_missing_at_preparation_is_not_rehashed_on_late_admission() {
        let dir = PrivateDir::create("pending-missing-program").unwrap();
        let tool = dir.path().join("late-tool");
        let fifo = dir.path().join("late-fifo");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        std::fs::write(&tool, b"#!/bin/sh\n").unwrap();

        let key = crate::device::DeviceKey::generate().unwrap();
        let identity = crate::tls::Identity::new(&key).unwrap();
        let ctx = Arc::new(Mutex::new(StartContext {
            home: std::collections::BTreeMap::new(),
            remote: crate::remote::RemoteContext {
                user: crate::ssh::WorkerUser::Login,
                known_hosts: dir.path().join("known_hosts"),
                control_path: None,
                dir: dir.path().to_path_buf(),
                roots: Vec::new(),
                home: crate::remote::HomeIdentity {
                    uid: 0,
                    gid: 0,
                    hostname: "home".into(),
                    rustup: dir.path().to_path_buf(),
                },
                agent_nice: 0,
                programs: vec![tool.clone(), fifo.clone()],
            },
            files: super::super::workers::FilesContext {
                exports: Vec::new(),
                log: None,
            },
            tls: Some(super::super::carrier::TlsHome {
                identity,
                store: dir.path().join("trust"),
            }),
        }));
        let (tx, rx) = mpsc::channel();
        let ctx_for_thread = Arc::clone(&ctx);
        std::thread::spawn(move || {
            let cancel = fingerprint::Cancel::new();
            let _ = tx.send(prepared_context(&ctx_for_thread, &cancel));
        });
        let prepared = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("prepared_context blocked on a missing --program path")
            .unwrap();
        assert!(!prepared
            .home
            .contains_key(&crate::eligibility::program_key(&tool)));
        assert!(!prepared
            .home
            .contains_key(&crate::eligibility::program_key(&fifo)));
    }
}
