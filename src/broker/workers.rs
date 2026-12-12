//! Starting worker agents and checking what they report.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::carrier::{self, Carrier, TlsHome};
use super::files::exports::{ExportSpec, Exports};
use super::files::FileService;
use super::scope::Violation;
use crate::discover::{admission, Admitted};
use crate::fingerprint;
use crate::jobserver::SharedJobserver;
use crate::live::event::SHUTDOWN_TIMEOUT;
use crate::protocol::{read_frame, Frame, Hello, PROTOCOL_VERSION};
use crate::remote::RemoteContext;
use crate::shutdown::{wait_until, Wait, WORKER_END_WAIT};
use crate::sink::FrameSink;
use crate::ssh;
use crate::tls::TlsEndpoint;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the first placement waits for a worker's first probe, which
/// takes 200 ms and a round trip.
const PROBE_WAIT: Duration = Duration::from_secs(3);

/// How to reach a worker: an agent on this box, one over ssh at a host
/// named by hand, one over TLS at an address named by hand, or one that
/// passed admission from the worker source.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkerSpec {
    /// `loopback`, or `loopback:NAME` to run several and tell them apart.
    Loopback {
        name: String,
    },
    Ssh {
        host: String,
    },
    /// `tls:HOST[:PORT]`; `name` is the text as given.
    Tls {
        name: String,
        endpoint: TlsEndpoint,
    },
    Admitted(Box<Admitted>),
}

impl WorkerSpec {
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "loopback" => Ok(WorkerSpec::Loopback {
                name: "loopback".into(),
            }),
            named if named.starts_with("loopback:") => {
                let name = &named["loopback:".len()..];
                let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.';
                if name.is_empty() || !name.chars().all(plain) {
                    bail!("'{named}' is not a loopback worker: give letters, digits, '-', '_' or '.' after the colon");
                }
                Ok(WorkerSpec::Loopback { name: name.into() })
            }
            tls if tls.starts_with("tls:") => Ok(WorkerSpec::Tls {
                name: tls.into(),
                endpoint: TlsEndpoint::parse(&tls["tls:".len()..])?,
            }),
            host => {
                ssh::check_host(host).context("unknown worker")?;
                Ok(WorkerSpec::Ssh { host: host.into() })
            }
        }
    }

    /// The name that `--speed` and the log know the worker by.
    pub fn name(&self) -> &str {
        match self {
            WorkerSpec::Loopback { name } => name,
            WorkerSpec::Ssh { host } => host,
            WorkerSpec::Tls { name, .. } => name,
            WorkerSpec::Admitted(worker) => &worker.name,
        }
    }

    /// How the worker is reached, as the events name it.
    pub fn transport(&self) -> &'static str {
        match self {
            WorkerSpec::Loopback { .. } => "loopback",
            WorkerSpec::Ssh { .. } => "ssh",
            WorkerSpec::Tls { .. } => "tls",
            WorkerSpec::Admitted(worker) => match worker.route {
                crate::discover::Route::Ssh(_) => "ssh",
                crate::discover::Route::Tls(_) => "tls",
            },
        }
    }

    /// True for a worker reached over TLS, which needs this machine's device key.
    pub fn is_tls(&self) -> bool {
        match self {
            WorkerSpec::Tls { .. } => true,
            WorkerSpec::Admitted(worker) => matches!(worker.route, crate::discover::Route::Tls(_)),
            WorkerSpec::Loopback { .. } | WorkerSpec::Ssh { .. } => false,
        }
    }
}

/// What starting any worker needs from home.
#[derive(Clone)]
pub struct StartContext {
    pub home: BTreeMap<String, String>,
    pub remote: RemoteContext,
    pub files: FilesContext,
    /// Present when the run has a TLS worker.
    pub tls: Option<TlsHome>,
}

/// What a remote worker's file service serves, and where it logs.
#[derive(Clone)]
pub struct FilesContext {
    pub exports: Vec<ExportSpec>,
    /// One line per request, in this path with `.HOST` added.
    pub log: Option<PathBuf>,
}

/// Why a worker was lost, as the log names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossReason {
    AgentExit,
    HeartbeatTimeout,
    DecodeError,
    SshDead,
    /// The TLS connection broke without the worker closing it.
    LinkDead,
    /// Home could not apply a file the worker put (rule 6).
    PutFailed,
    /// The worker sent a frame it may not send: it is hostile (issue 15).
    Violation(Violation),
    /// The agent did not end after its stream was closed at the end of the
    /// run, and was killed.
    ShutdownTimeout,
}

impl LossReason {
    pub fn as_str(self) -> &'static str {
        match self {
            LossReason::AgentExit => "agent_exit",
            LossReason::HeartbeatTimeout => "heartbeat_timeout",
            LossReason::DecodeError => "decode_error",
            LossReason::SshDead => "ssh_dead",
            LossReason::LinkDead => "link_dead",
            LossReason::PutFailed => "put_failed",
            LossReason::Violation(_) => "protocol_violation",
            LossReason::ShutdownTimeout => SHUTDOWN_TIMEOUT,
        }
    }

    /// What a person can do about the loss, when there is something to do.
    /// A worker that revokes this machine mid-run only cuts the connection
    /// (`docs/spec/security.md`, "Revocation"), so a broken link is also what
    /// a revocation looks like from here.
    pub fn fix(self) -> Option<&'static str> {
        match self {
            LossReason::LinkDead => Some(
                "check the network to the worker; if its owner removed this machine, pair it \
                 again: on the worker run `xcom trust add ID --name NAME --role home` (`xcom id` \
                 here prints the ID)",
            ),
            _ => None,
        }
    }
}

pub struct WorkerLink {
    pub name: String,
    /// How the worker is reached, as the events name it.
    pub transport: &'static str,
    pub matching_tools: BTreeSet<String>,
    pub sink: FrameSink,
    /// Home's file service for this worker; a loopback worker has none.
    pub files: Option<Arc<FileService>>,
    /// The worker's threads, which are its slots.
    pub threads: u32,
    /// Jobserver tokens this worker added to the shared pool, synchronized
    /// with loss so a late grant cannot leak tokens after retirement ran.
    tokens: Mutex<TokenState>,
    /// True for a worker that joined mid-run; placement waits for a positive
    /// capacity report before offering it.
    late: AtomicBool,
    /// True once the heartbeat watchdog may check this worker. Initial workers
    /// start watched; a late worker enters only after `Connected` is emitted.
    watched: AtomicBool,
    /// What its last heartbeat reported (rule 5).
    report: Report,
    /// When the broker asked for the session's first probe.
    probe_asked: Mutex<Option<Instant>>,
    /// Set once, by the first loss; the worker takes nothing more after it.
    lost: OnceLock<LossReason>,
    /// When the last frame of any kind arrived from the agent.
    heard: Mutex<Instant>,
    /// The transport under the link; none for a link the scenario tests drive.
    carrier: Option<Box<dyn Carrier>>,
}

struct TokenState {
    added: u32,
    retired: bool,
}

impl TokenState {
    fn initial(added: u32) -> Self {
        TokenState {
            added,
            retired: false,
        }
    }
}

/// A worker's capacity O and probe speed, from its heartbeats. Zero speed
/// means it has not probed yet.
#[derive(Default)]
struct Report {
    capacity_milli: AtomicU32,
    speed_milli: AtomicU32,
    received: AtomicBool,
}

impl WorkerLink {
    pub fn is_alive(&self) -> bool {
        self.lost.get().is_none()
    }

    pub fn has_heartbeat(&self) -> bool {
        self.report.received.load(Ordering::Acquire)
    }

    pub fn is_joining(&self) -> bool {
        self.late.load(Ordering::Acquire) && self.is_alive() && !self.has_heartbeat()
    }

    /// True when placement may send work to this worker. Late workers must
    /// report positive capacity.
    pub fn is_ready(&self) -> bool {
        self.is_alive()
            && (!self.late.load(Ordering::Acquire)
                || (self.has_heartbeat() && self.capacity() > 0.0))
    }

    pub fn mark_late(&self) {
        self.late.store(true, Ordering::Release);
        self.watched.store(false, Ordering::Release);
        let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        tokens.added = 0;
        tokens.retired = false;
    }

    /// Starts the heartbeat clock and admits this worker to the watchdog.
    pub fn start_heartbeat_watch(&self) {
        self.heard_from();
        self.watched.store(true, Ordering::Release);
    }

    pub fn is_watched(&self) -> bool {
        self.watched.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn shared_tokens(&self) -> u32 {
        self.tokens.lock().unwrap_or_else(|p| p.into_inner()).added
    }

    /// Adds this worker's slots to the shared jobserver only if it is in the
    /// heartbeat watchdog and has not been lost.
    pub fn grant_shared_tokens(&self, shared: &SharedJobserver) -> u32 {
        let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        if !self.is_watched() || !self.is_alive() || tokens.retired {
            return 0;
        }
        let added = shared.add(self.threads);
        tokens.added = added;
        added
    }

    /// Marks this worker's shared tokens retired and returns how many were
    /// actually added, so a concurrent late grant cannot leak tokens.
    pub fn retire_shared_tokens(&self) -> u32 {
        let mut tokens = self.tokens.lock().unwrap_or_else(|p| p.into_inner());
        tokens.retired = true;
        std::mem::take(&mut tokens.added)
    }

    pub fn loss(&self) -> Option<LossReason> {
        self.lost.get().copied()
    }

    /// True for the call that marked the worker lost; later calls lose.
    pub fn mark_lost(&self, reason: LossReason) -> bool {
        self.lost.set(reason).is_ok()
    }

    pub fn heard_from(&self) {
        *self.heard.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
    }

    pub fn silent_for(&self) -> Duration {
        self.heard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .elapsed()
    }

    /// Why the agent's stream ended; the transport knows.
    pub fn stream_end_reason(&self) -> LossReason {
        self.carrier
            .as_ref()
            .map_or(LossReason::AgentExit, |c| c.stream_end_reason())
    }

    /// Cuts the worker off. The transport goes first, so the worker's
    /// mounts die and an orphan cannot write home (M2, M4a).
    pub fn fence(&self) {
        if let Some(files) = &self.files {
            files.fence();
        }
        self.sink.close();
        if let Some(carrier) = &self.carrier {
            carrier.fence();
        }
    }

    /// The worker's capacity O in thread-equivalents.
    pub fn capacity(&self) -> f64 {
        f64::from(self.report.capacity_milli.load(Ordering::Relaxed)) / 1000.0
    }

    /// Millions of spin iterations per CPU second of one thread; zero until
    /// the worker has probed.
    pub fn speed(&self) -> f64 {
        f64::from(self.report.speed_milli.load(Ordering::Relaxed)) / 1000.0
    }

    pub fn set_report(&self, capacity_milli: u32, speed_milli: u32) {
        let report = &self.report;
        report
            .capacity_milli
            .store(capacity_milli, Ordering::Relaxed);
        report.speed_milli.store(speed_milli, Ordering::Relaxed);
        report.received.store(true, Ordering::Release);
    }

    /// Asks the agent for its first probe, once. Returns true for the call
    /// that sent the request.
    pub fn ask_for_probe(&self, nice: i32) -> bool {
        let mut asked = self.probe_asked.lock().unwrap_or_else(|p| p.into_inner());
        if asked.is_some() {
            return false;
        }
        *asked = Some(Instant::now());
        drop(asked);
        let _ = self.sink.send(&Frame::Probe { nice });
        true
    }

    /// True while the first probe was asked for less than `PROBE_WAIT` ago
    /// and has not come back. Late workers do not stall placement while they
    /// probe; placement sees them once they report positive capacity.
    pub fn probe_pending(&self) -> bool {
        if self.late.load(Ordering::Acquire) {
            return false;
        }
        let asked = self.probe_asked.lock().unwrap_or_else(|p| p.into_inner());
        let waiting = asked.is_some_and(|at| at.elapsed() < PROBE_WAIT);
        waiting && self.is_alive() && self.speed() == 0.0
    }

    #[cfg(test)]
    pub fn expire_probe_for_test(&self) {
        let expired = Instant::now()
            .checked_sub(PROBE_WAIT + Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        *self.probe_asked.lock().unwrap_or_else(|p| p.into_inner()) = Some(expired);
    }

    #[cfg(test)]
    pub fn backdate_heard_for_test(&self, age: Duration) {
        let old = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
        *self.heard.lock().unwrap_or_else(|p| p.into_inner()) = old;
    }

    /// Closing the agent's stdin ends it; it kills what it still runs.
    /// A remote session is removed after the agent has gone. An agent that
    /// has not ended after `WORKER_END_WAIT`, or when `give_up` holds, is
    /// fenced and killed instead: its session is not removed under it. One
    /// that ran out the wait is marked lost first, so the end of its stream
    /// is not taken for the loss.
    pub fn shut_down(&self, give_up: &dyn Fn() -> bool) -> Wait {
        self.sink.close();
        let Some(carrier) = &self.carrier else {
            return Wait::Done;
        };
        let wait = wait_until(|| carrier.has_ended(), give_up, WORKER_END_WAIT);
        match wait {
            Wait::Done => carrier.shut_down(),
            Wait::TimedOut => {
                self.mark_lost(LossReason::ShutdownTimeout);
                self.fence();
            }
            Wait::GaveUp => self.fence(),
        }
        wait
    }

    /// A link to an agent the caller plays over `sink`, with no process or
    /// transport behind it, that matches home's rustc.
    #[cfg(test)]
    pub fn in_memory(name: &str, sink: FrameSink, files: Option<Arc<FileService>>) -> Self {
        WorkerLink {
            name: name.to_string(),
            transport: "loopback",
            matching_tools: BTreeSet::from(["rustc".to_string()]),
            sink,
            files,
            threads: 4,
            tokens: Mutex::new(TokenState::initial(4)),
            late: AtomicBool::new(false),
            watched: AtomicBool::new(true),
            report: Report::default(),
            probe_asked: Mutex::new(None),
            lost: OnceLock::new(),
            heard: Mutex::new(Instant::now()),
            carrier: None,
        }
    }
}

/// A started agent and the stream its frames arrive on.
pub struct Started {
    pub link: WorkerLink,
    pub frames: Box<dyn Read + Send>,
}

pub fn start(spec: &WorkerSpec, ctx: &StartContext) -> Result<Started> {
    let error = match start_once(spec, ctx) {
        Ok(worker) => return Ok(worker),
        Err(error) => error,
    };
    let WorkerSpec::Admitted(worker) = spec else {
        return Err(error);
    };
    let Some(retry) = &worker.tls_retry else {
        return Err(error);
    };
    let verdict = retry.readmit()?;
    let worker = verdict
        .admitted()
        .ok_or_else(|| error.context(format!("fresh admission: {}", verdict.reason)))?;
    start_once(&WorkerSpec::Admitted(Box::new(worker)), ctx)
}

fn start_once(spec: &WorkerSpec, ctx: &StartContext) -> Result<Started> {
    let name = spec.name().to_string();
    let opened = carrier::open(spec, ctx)?;
    let sink = FrameSink::new(opened.writer);
    let started = handshake(opened.reader, &ctx.home).and_then(|(hello, frames)| {
        let files = match opened.serves_files {
            true => Some(file_service(&ctx.files, (&name, sink.clone()))?),
            false => None,
        };
        Ok((hello, frames, files))
    });
    let (hello, frames, files) = match started {
        Ok(ok) => ok,
        Err(e) => {
            opened.carrier.abort();
            return Err(e.context(format!("worker {name}")));
        }
    };
    let matching_tools = fingerprint::matching(&ctx.home, &hello.fingerprints);
    let link = WorkerLink {
        name,
        transport: spec.transport(),
        threads: hello.threads,
        tokens: Mutex::new(TokenState::initial(hello.threads)),
        late: AtomicBool::new(false),
        watched: AtomicBool::new(true),
        report: Report::default(),
        probe_asked: Mutex::new(None),
        matching_tools,
        sink,
        files,
        lost: OnceLock::new(),
        heard: Mutex::new(Instant::now()),
        carrier: Some(opened.carrier),
    };
    Ok(Started { link, frames })
}

/// Serves the exports to one worker, draining home's changes in the
/// background too, so the inotify queue cannot overflow between spawns.
fn file_service(ctx: &FilesContext, (host, sink): (&str, FrameSink)) -> Result<Arc<FileService>> {
    let exports = Exports::open(&ctx.exports)?;
    let mut files = FileService::new(exports, sink).context("cannot start the file service")?;
    if let Some(log) = &ctx.log {
        let mut path = log.clone().into_os_string();
        path.push(format!(".{host}"));
        let file = std::fs::File::create(&path)
            .with_context(|| format!("cannot create {}", PathBuf::from(&path).display()))?;
        files = files.log_to(file);
    }
    let files = Arc::new(files);
    files.start_background_drain();
    Ok(files)
}

type Frames = Box<dyn Read + Send>;

fn handshake(stdout: Frames, home: &BTreeMap<String, String>) -> Result<(Hello, Frames)> {
    let (hello, frames) = read_hello(stdout)?;
    Ok((check_hello(hello, home)?, frames))
}

/// Waits for the agent's first frame, at most `HELLO_TIMEOUT`.
fn read_hello(mut stdout: Frames) -> Result<(Hello, Frames)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let first = read_frame(&mut stdout);
        let _ = tx.send((first, stdout));
    });
    let (first, stdout) = rx
        .recv_timeout(HELLO_TIMEOUT)
        .map_err(|_| anyhow!("no hello within {}s", HELLO_TIMEOUT.as_secs()))?;
    match first.context("cannot read hello")? {
        Some(Frame::Hello(hello)) => Ok((hello, stdout)),
        Some(other) => bail!("expected hello, got {other:?}"),
        None => bail!("agent exited before saying hello"),
    }
}

/// The agent's Hello does not match home: another protocol or another
/// rustc. An admitted worker that says this is dropped and its admission
/// is void.
#[derive(Debug)]
pub struct HelloMismatch(String);

impl std::fmt::Display for HelloMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HelloMismatch {}

/// A worker with another protocol or another rustc cannot take any process.
fn check_hello(hello: Hello, home: &BTreeMap<String, String>) -> Result<Hello> {
    if hello.version != PROTOCOL_VERSION {
        return Err(HelloMismatch(format!(
            "speaks protocol {}, home speaks {PROTOCOL_VERSION}",
            hello.version
        ))
        .into());
    }
    let (home_rustc, worker_rustc) = (home.get("rustc"), hello.fingerprints.get("rustc"));
    if home_rustc.is_none() || home_rustc != worker_rustc {
        return Err(HelloMismatch(format!(
            "rustc differs (home: {}, worker: {})",
            fingerprint::headline(home_rustc),
            fingerprint::headline(worker_rustc)
        ))
        .into());
    }
    Ok(hello)
}

/// Drops the admission of a worker whose Hello did not match, so the next
/// run asks `xcom doctor` again. Any other failure leaves it in place.
pub fn void_admission(name: &str, failure: &anyhow::Error) {
    if failure.downcast_ref::<HelloMismatch>().is_none() {
        return;
    }
    let voided = admission::cache_path().and_then(|path| admission::void_in_file(&path, name));
    match voided {
        Ok(()) => eprintln!("xcom: {name}: its admission is void"),
        Err(e) => eprintln!("xcom: {name}: cannot void its admission: {e:#}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello_with(version: u32, rustc: Option<&str>) -> Hello {
        let fingerprints = rustc
            .iter()
            .map(|v| ("rustc".to_string(), v.to_string()))
            .collect();
        Hello {
            version,
            fingerprints,
            threads: 4,
        }
    }

    #[test]
    fn hello_is_checked_for_version_and_rustc() {
        let home = BTreeMap::from([("rustc".to_string(), "rustc 1.99.1".to_string())]);
        assert!(check_hello(hello_with(PROTOCOL_VERSION, Some("rustc 1.99.1")), &home).is_ok());
        let err =
            check_hello(hello_with(PROTOCOL_VERSION, Some("rustc 1.98.0")), &home).unwrap_err();
        assert_eq!(
            err.to_string(),
            "rustc differs (home: rustc 1.99.1, worker: rustc 1.98.0)"
        );
        assert!(check_hello(hello_with(PROTOCOL_VERSION, None), &home).is_err());
        assert!(check_hello(hello_with(99, Some("rustc 1.99.1")), &home).is_err());
    }

    #[test]
    fn a_mismatched_hello_is_told_apart_from_other_failures() {
        let home = BTreeMap::from([("rustc".to_string(), "rustc 1.99.1".to_string())]);
        let mismatch = check_hello(hello_with(PROTOCOL_VERSION, None), &home).unwrap_err();
        assert!(mismatch.downcast_ref::<HelloMismatch>().is_some());
        let other = anyhow!("no hello within 10s");
        assert!(other.downcast_ref::<HelloMismatch>().is_none());
    }

    #[test]
    fn loopback_and_hosts_parse() {
        assert_eq!(
            WorkerSpec::parse("loopback").unwrap(),
            WorkerSpec::Loopback {
                name: "loopback".into()
            }
        );
        assert_eq!(WorkerSpec::parse("loopback:lab-1").unwrap().name(), "lab-1");
        assert!(WorkerSpec::parse("loopback:").is_err());
        assert!(WorkerSpec::parse("loopback:a b").is_err());
        assert_eq!(
            WorkerSpec::parse("192.0.2.43").unwrap(),
            WorkerSpec::Ssh {
                host: "192.0.2.43".into()
            }
        );
        assert!(WorkerSpec::parse("-oProxyCommand=x").is_err());
    }
}
