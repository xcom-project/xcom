//! `xcom worker --stdio`: reads frames on stdin, writes frames on stdout,
//! and runs each requested process through a `Launcher`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use rustix::io::{ioctl_fionread, Errno};
use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};

use crate::capacity::Gauge;
use crate::fingerprint;
use crate::jobserver::{self, Jobserver};
use crate::launcher::{Launcher, SpawnSpec};
use crate::private_dir::PrivateDir;
use crate::protocol::{
    read_frame, ExitStatus, FileStats, Frame, Hello, ProcId, RunTimes, Spawn, PROTOCOL_VERSION,
};
use crate::shutdown::Wait;
use crate::signals;
use crate::sink::FrameSink;

/// The agent reads its processes' scheduler time this often, and tells the
/// broker every second reading.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
const BEAT_EVERY_SAMPLES: u32 = 2;
const OUTPUT_CHUNK: usize = 64 * 1024;

/// How long after its leader exited a process's group gets to close its
/// output pipes. At that deadline the group is killed.
const PUMP_GRACE: Duration = Duration::from_secs(2);

/// A process the agent was asked for. `pid` is set from the spawn until the
/// process has exited, and cleared before it is reaped, so a signal never
/// reaches a reused pid. A signal that arrives before the spawn is kept.
#[derive(Default)]
struct Slot {
    pid: Option<u32>,
    pending_signal: Option<i32>,
}

struct Agent {
    sink: FrameSink,
    jobserver: Arc<Jobserver>,
    /// This box's capacity O (rule 5), measured on its placed processes.
    gauge: Gauge,
    launcher: Box<dyn Launcher>,
    slots: Mutex<HashMap<ProcId, Slot>>,
    extension: Option<Arc<dyn Extension>>,
    /// The agent's private directory, which each process must see.
    dir: PathBuf,
}

/// A duty the agent carries beside its processes, such as the file daemon.
pub trait Extension: Send + Sync {
    /// Takes each frame the agent does not handle itself, in stream order,
    /// on the thread that reads the stream.
    fn on_frame(&self, frame: Frame);
    /// Called in stream order when a spawn frame arrives. The gate runs on
    /// the process's own thread before the process starts.
    fn spawn_gate(&self) -> Box<dyn FnOnce() + Send>;
    /// The agent started process `id` as `pid`, the root of its tree.
    fn on_spawned(&self, id: ProcId, pid: u32);
    /// A frame of process `id` is about to leave the worker.
    fn before_frame(&self, id: ProcId);
    /// Process `id` has ended and its last frame follows; what its files cost.
    fn on_ended(&self, id: ProcId) -> FileStats;
    /// The broker's stream ended.
    fn on_stream_end(&self);
}

/// Builds the extension once the frame stream exists, before the hello.
pub type ExtensionStart = Box<dyn FnOnce(FrameSink) -> Result<Arc<dyn Extension>>>;

pub fn serve_stdio(launcher: Box<dyn Launcher>) -> Result<()> {
    serve_stdio_with(launcher, None)
}

pub fn serve_stdio_with(
    launcher: Box<dyn Launcher>,
    extension: Option<ExtensionStart>,
) -> Result<()> {
    let sink = FrameSink::new(take_stdout_for_frames()?);
    let extension = extension.map(|start| start(sink.clone())).transpose()?;
    let dir = PrivateDir::create("agent").context("cannot create the agent's private directory")?;
    let agent = Arc::new(Agent::new(launcher, sink, dir.path(), extension)?);
    clean_up_on_signal(&agent);
    agent.sink.send(&Frame::Hello(Hello {
        version: PROTOCOL_VERSION,
        fingerprints: worker_fingerprints(),
        threads: available_threads(),
    }))?;
    start_sampler(&agent);
    serve_frames(&agent, io::stdin().lock());
    agent.shut_down();
    Ok(())
}

/// The tools, and the programs home asked this worker to hash.
fn worker_fingerprints() -> std::collections::BTreeMap<String, String> {
    let mut all = fingerprint::local();
    all.extend(fingerprint::of_programs(&fingerprint::programs_from_env()));
    all
}

/// Moves the frame stream off fd 1 and points fd 1 at stderr, so a stray
/// print can never corrupt the protocol.
fn take_stdout_for_frames() -> Result<File> {
    // Close-on-exec, or every child would hold the broker's stream open.
    let frames =
        rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 3).context("cannot dup stdout")?;
    rustix::stdio::dup2_stdout(rustix::stdio::stderr()).context("cannot redirect stdout")?;
    Ok(File::from(frames))
}

pub fn available_threads() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// Ctrl-C at a terminal, a kill, or a closed ssh session: the processes
/// die, the extension ends and the private directory goes, then the agent
/// dies of the signal.
fn clean_up_on_signal(agent: &Arc<Agent>) {
    let agent = Arc::clone(agent);
    let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    let installed = crate::signals::forward(&signals, move |signo| {
        agent.shut_down();
        let _ = std::fs::remove_dir_all(&agent.dir);
        crate::signals::reraise(signo)
    });
    if let Err(e) = installed {
        eprintln!("xcom: worker: cannot handle signals ({e}); a kill leaves its directory behind");
    }
}

/// Reads the placed processes' scheduler time each second and probes when
/// the schedule says so; every second reading is a heartbeat.
fn start_sampler(agent: &Arc<Agent>) {
    let agent = Arc::clone(agent);
    std::thread::spawn(move || {
        for n in 1u32.. {
            std::thread::sleep(SAMPLE_EVERY);
            agent.sample();
            if n % BEAT_EVERY_SAMPLES == 0 && agent.beat().is_err() {
                return;
            }
        }
    });
}

/// Returns when the broker closes the stream.
fn serve_frames(agent: &Arc<Agent>, mut input: impl Read) {
    loop {
        match read_frame(&mut input) {
            Ok(Some(Frame::Spawn(spawn))) => {
                let gate = agent.extension.as_ref().map(|e| e.spawn_gate());
                agent.start(spawn, gate);
            }
            Ok(Some(Frame::Signal { id, signo })) => agent.signal(id, signo),
            Ok(Some(Frame::Heartbeat { .. })) => {}
            Ok(Some(Frame::Probe { nice })) => agent.probe_first(nice),
            Ok(Some(other)) => match &agent.extension {
                Some(extension) => extension.on_frame(other),
                None => eprintln!("xcom: worker: ignoring unexpected frame {other:?}"),
            },
            Ok(None) => return,
            Err(e) => {
                eprintln!("xcom: worker: broker stream broken: {e}");
                return;
            }
        }
    }
}

impl Agent {
    /// One jobserver token per thread of this box.
    fn new(
        launcher: Box<dyn Launcher>,
        sink: FrameSink,
        dir: &Path,
        extension: Option<Arc<dyn Extension>>,
    ) -> Result<Self> {
        let jobserver =
            Jobserver::create(dir, available_threads()).context("cannot create the jobserver")?;
        Ok(Agent {
            sink,
            jobserver,
            launcher,
            gauge: Gauge::new(available_threads()),
            slots: Mutex::default(),
            extension,
            dir: dir.to_path_buf(),
        })
    }

    /// Reads the scheduler time of every placed process, and probes if due.
    fn sample(&self) {
        let (roots, running) = self.placed();
        self.gauge.tick(&roots);
        self.gauge.probe_if_due(running);
    }

    /// The pids of the processes that have started, and how many are placed,
    /// those waiting for a token included.
    fn placed(&self) -> (Vec<u32>, u32) {
        let slots = self.lock_slots();
        let roots = slots.values().filter_map(|s| s.pid).collect();
        (roots, slots.len() as u32)
    }

    fn beat(&self) -> io::Result<()> {
        let running = self.placed().1;
        let probe = self.gauge.last_probe();
        self.sink.send(&Frame::Heartbeat {
            capacity_milli: milli(self.gauge.capacity(running)),
            running,
            speed_milli: probe.map_or(0, |p| milli(p.speed).max(1)),
        })
    }

    /// The broker asks for the session's first probe, at the work's
    /// niceness, and gets it in a heartbeat at once.
    fn probe_first(self: &Arc<Self>, nice: i32) {
        let agent = Arc::clone(self);
        std::thread::spawn(move || {
            agent.gauge.note_nice(nice);
            agent.gauge.probe_first(nice);
            let _ = agent.beat();
        });
    }

    /// Kills every process, then ends the extension.
    fn shut_down(&self) {
        self.kill_all();
        if let Some(extension) = &self.extension {
            extension.on_stream_end();
        }
    }

    fn start(self: &Arc<Self>, spawn: Spawn, gate: Option<Box<dyn FnOnce() + Send>>) {
        self.gauge.note_nice(spawn.nice);
        self.lock_slots().insert(spawn.id, Slot::default());
        let agent = Arc::clone(self);
        std::thread::spawn(move || {
            if let Some(gate) = gate {
                gate();
            }
            let id = spawn.id;
            let (frame, ran) = match agent.run_process(spawn) {
                Ok((status, ran)) => (Frame::Exit { id, status }, Some(ran)),
                Err(e) => {
                    let message = format!("{e:#}");
                    (Frame::Error { id, message }, None)
                }
            };
            agent.lock_slots().remove(&id);
            agent.send_last(id, &frame, ran);
        });
    }

    /// The process's files go home first (rule 1), then what they and its
    /// run cost, then its exit or error.
    fn send_last(&self, id: ProcId, last: &Frame, ran: Option<Ran>) {
        if let Some(extension) = &self.extension {
            extension.before_frame(id);
            let stats = extension.on_ended(id);
            let times = ran.map_or_else(RunTimes::default, |ran| RunTimes {
                run_us: micros(ran.run),
                flush_us: micros(ran.exited.elapsed()),
            });
            let _ = self.sink.send(&Frame::Stats { id, stats, times });
        }
        let _ = self.sink.send(last);
    }

    fn run_process(&self, spawn: Spawn) -> Result<(ExitStatus, Ran)> {
        let received = Instant::now();
        let id = spawn.id;
        let nice = spawn.nice;
        let spec = self.spec_for(spawn)?;
        let _token = self
            .jobserver
            .acquire()
            .context("cannot take a jobserver token")?;
        let token_at = Instant::now();
        let (mut child, probe) = self.spawn_child(&spec, nice)?;
        if let Some(extension) = &self.extension {
            extension.on_spawned(id, child.id());
        }
        self.record_pid(id, child.id());
        probe.into_iter().for_each(ExecProbe::wait);
        let exec_at = Instant::now();
        let started = Frame::Started {
            id,
            queued_us: micros(token_at - received),
            start_us: micros(token_at.elapsed()),
        };
        if let Err(e) = self.sink.send(&started) {
            // Nobody can read this process's output any more.
            self.deliver(child.id(), libc::SIGKILL);
            self.reap(id, child)?;
            return Err(e).context("cannot report the start to the broker");
        }
        let gate = OutputGate::default();
        let pumps = self.start_pumps(id, &mut child, &gate);
        // The leader stays a zombie until after the group kill, so its pgid
        // cannot be reused while the kill may still go out.
        self.await_exit(id, child.id())?;
        let ran = Ran {
            run: exec_at.elapsed(),
            exited: Instant::now(),
        };
        // Output still in the pipes after the exit is sent before the exit.
        self.finish_pumps(child.id(), &pumps, ran.exited + PUMP_GRACE);
        gate.close();
        let status = child.wait()?;
        Ok((exit_status_of(status), ran))
    }

    fn spec_for(&self, spawn: Spawn) -> Result<SpawnSpec> {
        anyhow::ensure!(!spawn.argv.is_empty(), "spawn request has an empty argv");
        let env = spawn.env.into_iter().map(|(k, v)| (os(k), os(v))).collect();
        Ok(SpawnSpec {
            argv: spawn.argv.into_iter().map(os).collect(),
            cwd: PathBuf::from(os(spawn.cwd)),
            env: jobserver::rewrite_env(env, &self.jobserver.makeflags()),
            shared: vec![self.dir.clone()],
        })
    }

    /// Each process leads its own group, so a signal reaches what it started,
    /// and dies with the agent, so a killed agent leaves no orphan running.
    /// It runs at its stub's niceness, which everything it starts inherits.
    fn spawn_child(&self, spec: &SpawnSpec, nice: i32) -> Result<(Child, Option<ExecProbe>)> {
        let mut cmd = self.launcher.command(spec);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let agent = std::process::id() as libc::pid_t;
        // SAFETY: the hook calls only prctl, getppid and setpriority, which
        // are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                die_with(agent)?;
                renice_self(nice);
                Ok(())
            });
        }
        let probe = self
            .launcher
            .exec_probe_fd()
            .map(|fd| ExecProbe::attach(&mut cmd, fd))
            .transpose()
            .context("cannot create the exec probe")?;
        let child = cmd
            .spawn()
            .with_context(|| format!("cannot start {:?}", spec.argv[0]))?;
        Ok((child, probe))
    }

    fn start_pumps(&self, id: ProcId, child: &mut Child, gate: &OutputGate) -> Pumps {
        let pumps = Pumps::default();
        if let Some(out) = child.stdout.take() {
            let send = self.output_sender(id, gate.clone());
            pumps.start(out, move |bytes| send(Frame::Stdout { id, bytes }));
        }
        if let Some(err) = child.stderr.take() {
            let send = self.output_sender(id, gate.clone());
            pumps.start(err, move |bytes| send(Frame::Stderr { id, bytes }));
        }
        pumps
    }

    /// Waits for the output pumps, which end when every holder of the pipes
    /// has closed them. A program that left a child running holds them for as
    /// long as the child lives, and its exit would never be sent. So at
    /// `deadline`, however much the holder still writes, the group is killed.
    /// Then each pump delivers what it owed at that moment (see
    /// `Pumps::owe_what_is_left`), however slowly home reads, and the caller
    /// closes the process's `OutputGate`. A pump that is still blocked
    /// waiting for a holder that left the group is left behind; it sends
    /// nothing more.
    fn finish_pumps(&self, group: u32, pumps: &Pumps, deadline: Instant) {
        if pumps.wait_until(deadline) == Wait::Done {
            return;
        }
        let _ = signals::send_group(group, libc::SIGKILL);
        pumps.owe_what_is_left();
        pumps.wait_delivered();
    }

    /// Sends one output frame of process `id`, its pending files first.
    fn output_sender(
        &self,
        id: ProcId,
        gate: OutputGate,
    ) -> impl Fn(Frame) -> io::Result<()> + Send + 'static {
        let sink = self.sink.clone();
        let extension = self.extension.clone();
        move |frame| {
            gate.send(|| {
                if let Some(extension) = &extension {
                    extension.before_frame(id);
                }
                sink.send(&frame)
            })
        }
    }

    /// Waits until the process has exited, without reaping it, and forgets
    /// its pid: until it is reaped the kernel cannot hand the pid to anyone
    /// else.
    fn await_exit(&self, id: ProcId, pid: u32) -> io::Result<()> {
        wait_until_exited(pid)?;
        self.forget_pid(id);
        Ok(())
    }

    /// Waits for the process and reaps it.
    fn reap(&self, id: ProcId, mut child: Child) -> io::Result<std::process::ExitStatus> {
        wait_until_exited(child.id())?;
        self.forget_pid(id);
        child.wait()
    }

    fn record_pid(&self, id: ProcId, pid: u32) {
        let pending = self.lock_slots().get_mut(&id).and_then(|slot| {
            slot.pid = Some(pid);
            slot.pending_signal.take()
        });
        if let Some(signo) = pending {
            self.deliver(pid, signo);
        }
    }

    fn forget_pid(&self, id: ProcId) {
        if let Some(slot) = self.lock_slots().get_mut(&id) {
            slot.pid = None;
        }
    }

    fn signal(&self, id: ProcId, signo: i32) {
        let mut slots = self.lock_slots();
        let Some(slot) = slots.get_mut(&id) else {
            return;
        };
        match slot.pid {
            Some(pid) => self.deliver(pid, signo),
            None => slot.pending_signal = Some(signo),
        }
    }

    /// `pid` leads its own process group; the group gets the signal.
    fn deliver(&self, pid: u32, signo: i32) {
        if let Err(e) = crate::signals::send_group(pid, signo) {
            eprintln!("xcom: worker: cannot send signal {signo} to group {pid}: {e}");
        }
    }

    /// The broker is gone, so nobody can read these processes' output.
    fn kill_all(&self) {
        let slots = self.lock_slots();
        slots
            .values()
            .filter_map(|s| s.pid)
            .for_each(|pid| self.deliver(pid, libc::SIGKILL));
    }

    fn lock_slots(&self) -> std::sync::MutexGuard<'_, HashMap<ProcId, Slot>> {
        self.slots.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Blocks until `pid` has exited, without reaping it.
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

/// A pipe whose write end the child holds at a fixed fd until it execs the
/// program; end of file on the read end is that exec.
struct ExecProbe {
    read: File,
}

impl ExecProbe {
    fn attach(cmd: &mut Command, child_fd: i32) -> io::Result<Self> {
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
        // SAFETY: the hook calls only dup2 and fcntl, which are
        // async-signal-safe, on fds the hook owns.
        unsafe {
            cmd.pre_exec(move || place_inheritable(&write, child_fd));
        }
        Ok(ExecProbe {
            read: File::from(read),
        })
    }

    fn wait(mut self) {
        let mut byte = [0u8; 1];
        loop {
            match self.read.read(&mut byte) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }
}

/// In a forked child: SIGKILL when the thread that forked it ends, which
/// lives until the child is reaped. An agent already gone fails the spawn.
fn die_with(agent: libc::pid_t) -> io::Result<()> {
    // SAFETY: plain process calls in the child between fork and exec.
    let set = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    if set == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above.
    match unsafe { libc::getppid() } == agent {
        true => Ok(()),
        false => Err(io::Error::other(
            "the agent ended before the process started",
        )),
    }
}

/// In a forked child: takes `nice`. A niceness below the agent's needs
/// privilege; without it the process keeps the agent's and still runs.
fn renice_self(nice: i32) {
    // SAFETY: a plain process call in the child between fork and exec.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
}

/// Puts `fd` at `target` without close-on-exec, in a forked child.
fn place_inheritable(fd: &OwnedFd, target: i32) -> io::Result<()> {
    // SAFETY: plain fd calls in the child between fork and exec.
    let rc = unsafe {
        match fd.as_raw_fd() == target {
            true => libc::fcntl(target, libc::F_SETFD, 0),
            false => libc::dup2(fd.as_raw_fd(), target),
        }
    };
    match rc {
        -1 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// When a process ran: from its exec to its exit, and the exit itself.
#[derive(Debug)]
struct Ran {
    run: Duration,
    exited: Instant,
}

/// Lets a process's output pumps send until it is closed. Closing waits for
/// a send in progress, so nothing is sent after `close` returns, and the
/// process's `Exit` can follow with no output behind it.
#[derive(Clone, Default)]
struct OutputGate(Arc<Mutex<bool>>);

impl OutputGate {
    /// Runs `send` unless the gate is closed; a closed gate ends the pump.
    fn send(&self, send: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let closed = self.0.lock().unwrap_or_else(|p| p.into_inner());
        match *closed {
            true => Err(io::Error::new(io::ErrorKind::BrokenPipe, "output closed")),
            false => send(),
        }
    }

    fn close(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    }
}

/// What a process's output pumps are doing, so the agent can tell a pump
/// that waits for output from one that is delivering it.
#[derive(Default)]
struct Pumps(Arc<(Mutex<Vec<PumpState>>, Condvar)>);

/// One pump. It reads its pipe only while holding the lock of `Pumps`, and
/// only after `poll` said the read cannot block, so the lock always shows
/// the bytes the pipe holds together with the bytes the pump holds.
struct PumpState {
    fd: RawFd,
    /// Bytes read from the pipe and not yet sent.
    held: usize,
    /// Once set: the bytes still in the pipe that the pump may read and
    /// send, and no more.
    owed: Option<usize>,
    ended: bool,
}

impl PumpState {
    /// Nothing more will be sent, though the pump may still wait in `poll`.
    fn delivered(&self) -> bool {
        self.ended || (self.held == 0 && self.owed == Some(0))
    }

    /// How many bytes the next read may take, at most `chunk`.
    fn read_limit(&self, chunk: usize) -> usize {
        self.owed.map_or(chunk, |owed| owed.min(chunk))
    }
}

impl Pumps {
    /// Starts a pump over `from`, which counts as running until it ends.
    fn start(
        &self,
        from: impl Read + AsFd + Send + 'static,
        send: impl Fn(Vec<u8>) -> io::Result<()> + Send + 'static,
    ) {
        let at = self.update(|pumps| {
            pumps.push(PumpState {
                fd: from.as_fd().as_raw_fd(),
                held: 0,
                owed: None,
                ended: false,
            });
            pumps.len() - 1
        });
        let pumps = Pumps(Arc::clone(&self.0));
        std::thread::spawn(move || {
            let mut from = from;
            // Dropped before `from`, so the descriptor is open for as long as
            // the pump counts as running.
            let _ended = PumpEnded(&pumps, at);
            pump(&mut from, &pumps, at, send);
        });
    }

    fn update<T>(&self, change: impl FnOnce(&mut Vec<PumpState>) -> T) -> T {
        let (pumps, wake) = &*self.0;
        let mut pumps = pumps.lock().unwrap_or_else(|p| p.into_inner());
        let changed = change(&mut pumps);
        wake.notify_all();
        changed
    }

    /// Waits until every pump has ended (`Done`), or until `deadline`
    /// (`TimedOut`). Output that keeps coming does not move the deadline.
    fn wait_until(&self, deadline: Instant) -> Wait {
        let (pumps, wake) = &*self.0;
        let mut pumps = pumps.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if pumps.iter().all(|p| p.ended) {
                return Wait::Done;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Wait::TimedOut;
            }
            pumps = wake
                .wait_timeout(pumps, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Limits each pump that has not ended to the bytes its pipe holds now.
    /// Together with what the pump already holds, that is all the output
    /// the process wrote before the caller killed its group; what a holder
    /// outside the group writes later is dropped.
    fn owe_what_is_left(&self) {
        self.update(|pumps| {
            for pump in pumps.iter_mut().filter(|p| !p.ended) {
                // SAFETY: the pump marks itself ended, under this lock,
                // before it closes the descriptor.
                let fd = unsafe { BorrowedFd::borrow_raw(pump.fd) };
                // An error means the pipe is unreadable, so nothing is owed.
                let in_pipe = ioctl_fionread(fd).unwrap_or(0);
                pump.owed = Some(usize::try_from(in_pipe).unwrap_or(usize::MAX));
            }
        });
    }

    /// Waits, for as long as home needs, until each pump has sent what
    /// `owe_what_is_left` fixed or has reached the end of its pipe.
    fn wait_delivered(&self) {
        let (pumps, wake) = &*self.0;
        let mut pumps = pumps.lock().unwrap_or_else(|p| p.into_inner());
        while !pumps.iter().all(PumpState::delivered) {
            pumps = wake.wait(pumps).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Reads the next piece for pump `at` into `buf`: `None` when the pump
    /// is to stop, because the pipe ended, failed, or the pump owes no more.
    fn read_piece(&self, at: usize, from: &mut impl Read, buf: &mut [u8]) -> Option<usize> {
        self.update(|pumps| {
            let state = &mut pumps[at];
            let limit = state.read_limit(buf.len());
            if limit == 0 {
                return None;
            }
            let n = loop {
                match from.read(&mut buf[..limit]) {
                    Ok(0) => return None,
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            };
            state.held = n;
            state.owed = state.owed.map(|owed| owed - n);
            Some(n)
        })
    }
}

/// Counts a pump as ended when dropped, even by a panic.
struct PumpEnded<'a>(&'a Pumps, usize);

impl Drop for PumpEnded<'_> {
    fn drop(&mut self) {
        self.0.update(|pumps| pumps[self.1].ended = true);
    }
}

/// Blocks until `from` has output, or has ended or failed.
fn wait_readable(from: &impl AsFd) {
    loop {
        let mut fds = [PollFd::new(from, PollFlags::IN)];
        match poll(&mut fds, None) {
            Err(Errno::INTR) => {}
            _ => return,
        }
    }
}

/// Sends output as it arrives, so rustc's rmeta notice reaches cargo at once.
fn pump(
    from: &mut (impl Read + AsFd),
    pumps: &Pumps,
    at: usize,
    send: impl Fn(Vec<u8>) -> io::Result<()>,
) {
    let mut buf = vec![0u8; OUTPUT_CHUNK];
    loop {
        wait_readable(from);
        let Some(n) = pumps.read_piece(at, from, &mut buf) else {
            return;
        };
        let sent = send(buf[..n].to_vec());
        pumps.update(|pumps| pumps[at].held = 0);
        if sent.is_err() {
            return;
        }
    }
}

fn exit_status_of(status: std::process::ExitStatus) -> ExitStatus {
    match (status.code(), status.signal()) {
        (Some(code), _) => ExitStatus::Code(code),
        (None, Some(signo)) => ExitStatus::Signal(signo),
        (None, None) => ExitStatus::Code(-1),
    }
}

/// Thousandths, rounded down; a value too large for `u32` saturates.
fn milli(value: f64) -> u32 {
    (value * 1000.0) as u32
}

fn micros(d: Duration) -> u64 {
    d.as_micros() as u64
}

fn os(bytes: Vec<u8>) -> OsString {
    OsString::from_vec(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::PlainLauncher;

    /// A broker stream that is already broken.
    struct Broken;

    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn agent_with(sink: FrameSink, dir: &PrivateDir) -> Agent {
        Agent::new(Box::new(PlainLauncher), sink, dir.path(), None).unwrap()
    }

    fn sh(id: ProcId, script: &str) -> Spawn {
        Spawn {
            id,
            argv: vec![b"/bin/sh".to_vec(), b"-c".to_vec(), script.into()],
            cwd: b"/".to_vec(),
            env: vec![],
            nice: 0,
        }
    }

    /// No child of this process is left, running or zombie. nextest runs
    /// each test in its own process, so other tests' children do not count.
    fn no_children_left() -> bool {
        let none = rustix::process::waitpid(None, rustix::process::WaitOptions::NOHANG);
        matches!(none, Err(rustix::io::Errno::CHILD))
    }

    #[test]
    fn a_lost_broker_at_start_kills_and_reaps_the_process() {
        let dir = PrivateDir::create("agent-test").unwrap();
        let agent = agent_with(FrameSink::new(Broken), &dir);
        let result = agent.run_process(sh(1, "exec sleep 30"));
        assert!(result.is_err(), "{result:?}");
        assert!(
            no_children_left(),
            "the process was left running or unreaped"
        );
    }

    #[test]
    fn a_reaped_process_leaves_no_pid_to_signal() {
        let dir = PrivateDir::create("agent-test").unwrap();
        let agent = agent_with(FrameSink::new(io::sink()), &dir);
        agent.lock_slots().insert(1, Slot::default());
        let (status, _) = agent.run_process(sh(1, "exit 0")).unwrap();
        assert_eq!(status, ExitStatus::Code(0));
        assert_eq!(agent.lock_slots()[&1].pid, None);
    }
}
