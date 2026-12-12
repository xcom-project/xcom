//! `xcom serve`: the worker's side of the TLS transport. It listens, checks
//! each home against the trust store, and starts one agent per session, the
//! way sshd starts one command per login. The agent is `xcom worker --stdio`
//! as ever; this process only carries its stdio over the TLS connection. It
//! runs as the user who started it and needs no privilege.

use std::cell::Cell;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::admission::{AcceptErrors, Admission, Limits, Ticket};
use crate::device::DeviceId;
use crate::fs::worker::widen_pipe;
use crate::launcher::View;
use crate::pump::{self, Ending, Local};
use crate::remote::{niced, AgentArgv, HomeIdentity};
use crate::sessions;
use crate::tls::{self, Identity, Open, PeerPolicy, Refusal, Reply, StorePolicy};
use crate::trust::Role;

/// Sessions at once. A home normally holds one per run; the cap bounds what
/// a paired home can start.
pub const DEFAULT_MAX_SESSIONS: usize = 8;

/// Connections still in their handshake. The cap bounds what an unpaired
/// peer can hold open.
pub const MAX_HANDSHAKES: usize = 32;

/// Handshakes one source address may have open. A stranger on one address
/// cannot take more than this share of `MAX_HANDSHAKES`.
pub const MAX_HANDSHAKES_PER_SOURCE: usize = 4;

/// How long a handshake that has begun may take before a newcomer at a full
/// gate can take its place. A handshake needs milliseconds; this is a margin
/// for a slow link.
pub const STALLED_AFTER: Duration = Duration::from_secs(3);

/// How long a new connection may take to send its first byte. A client sends
/// its hello at once; one that has not within this is closed, and its place
/// goes to the next, instead of being held for the whole setup timeout.
pub const FIRST_BYTE_DEADLINE: Duration = Duration::from_secs(2);

/// The default for `ServerSettings::refusal_window`.
pub const DEFAULT_REFUSAL_WINDOW: Duration = Duration::from_secs(60);

/// The default for `ServerSettings::setup_timeout`.
pub const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the reply to an accepted `Open` may take to write.
const REPLY_WINDOW: Duration = Duration::from_secs(10);

/// How often a session looks at the trust store for a revocation.
const REVOCATION_CHECK: Duration = Duration::from_secs(1);

/// How long an agent gets to exit once its stream has ended.
const AGENT_EXIT_WAIT: Duration = Duration::from_secs(15);

pub struct Server {
    listener: TcpListener,
    identity: Identity,
    agent_exe: PathBuf,
    sessions_dir: PathBuf,
    setup_timeout: Duration,
    /// The homes this worker serves, read through a cache.
    policy: StorePolicy,
    stopping: Arc<AtomicBool>,
    sessions: Slots,
    handshakes: Admission,
    refusals: Arc<RefusalLog>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

/// Wakes a server's accept loop and ends it.
#[derive(Clone)]
pub struct ServerHandle {
    stopping: Arc<AtomicBool>,
    handshakes: Admission,
    store: Arc<tls::StoreCache>,
    addr: SocketAddr,
}

impl ServerHandle {
    /// How many times the trust store was read from disk.
    pub fn store_reads(&self) -> usize {
        self.store.reads()
    }

    /// The most handshakes that were open at once.
    pub fn peak_handshakes(&self) -> usize {
        self.handshakes.peak()
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
    }
}

pub struct ServerSettings {
    pub listen: String,
    pub store: PathBuf,
    pub agent_exe: PathBuf,
    /// Where each session's directory goes.
    pub sessions: PathBuf,
    pub max_sessions: usize,
    /// How long an unpaired or slow peer may take over its handshake.
    pub setup_timeout: Duration,
    /// The window of the refusal log's limits.
    pub refusal_window: Duration,
}

/// `~/.cache/xcom/sessions`, where the ssh transport keeps its directories too.
pub fn default_sessions_dir() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(Path::new(&home).join(".cache/xcom/sessions"))
}

impl Server {
    pub fn bind(identity: Identity, settings: ServerSettings) -> Result<Self> {
        let addr = settings
            .listen
            .to_socket_addrs()
            .with_context(|| {
                format!(
                    "'{}' is not an address and port, such as 192.0.2.5:7620",
                    settings.listen
                )
            })?
            .next()
            .context("the listen address resolved to nothing")?;
        let listener = TcpListener::bind(addr).with_context(|| {
            format!("cannot listen on {addr}; is another xcom serve running there?")
        })?;
        Ok(Server {
            listener,
            identity,
            policy: StorePolicy::new(settings.store.clone(), Role::Home, None),
            agent_exe: settings.agent_exe,
            sessions_dir: settings.sessions,
            setup_timeout: settings.setup_timeout,
            stopping: Arc::default(),
            sessions: Slots::new(settings.max_sessions),
            handshakes: Admission::new(Limits {
                total: MAX_HANDSHAKES,
                per_source: MAX_HANDSHAKES_PER_SOURCE,
                first_byte: FIRST_BYTE_DEADLINE,
                stalled_after: STALLED_AFTER,
            }),
            refusals: Arc::new(RefusalLog::new(settings.refusal_window)),
            log: Arc::new(|line| eprintln!("xcom serve: {line}")),
        })
    }

    /// Replaces the log, which is stderr by default.
    pub fn with_log(mut self, log: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.log = Arc::new(log);
        self
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    pub fn handle(&self) -> Result<ServerHandle> {
        Ok(ServerHandle {
            stopping: Arc::clone(&self.stopping),
            handshakes: self.handshakes.clone(),
            store: self.policy.cache(),
            addr: self.local_addr()?,
        })
    }

    /// Accepts until stopped. A connection takes a place in the handshake
    /// gate here, before its thread starts, so a burst cannot start more
    /// handshakes than the gate allows. At a limit the gate closes the oldest
    /// connection that has sent nothing, and only when every one has sent
    /// something is the newcomer closed unread.
    pub fn serve(self) {
        let ctx = Arc::new(self);
        Arc::clone(&ctx.refusals).run_timer(Arc::clone(&ctx.log), Arc::clone(&ctx.stopping));
        let mut errors = AcceptErrors::default();
        for tcp in ctx.listener.incoming() {
            if ctx.stopping.load(Ordering::SeqCst) {
                break;
            }
            let tcp = match tcp {
                Ok(tcp) => {
                    errors.clear();
                    tcp
                }
                Err(e) => {
                    errors.failed(&e, &*ctx.log);
                    continue;
                }
            };
            let Some(ticket) = ctx.handshakes.admit(&tcp) else {
                continue;
            };
            let ctx = Arc::clone(&ctx);
            std::thread::spawn(move || ctx.connection(tcp, ticket));
        }
    }

    /// `ticket` frees when the handshake ends, or when this thread unwinds. A
    /// connection that sends nothing is closed quietly: it has said nothing
    /// to log.
    fn connection(&self, tcp: TcpStream, ticket: Ticket) {
        if !ticket.wait_for_first_byte(&tcp, self.setup_timeout) {
            return;
        }
        let peer_addr = tcp.peer_addr().ok();
        let from = peer_addr.map_or_else(|| "?".into(), |a| a.to_string());
        let admitted = self.handshake(tcp, (&from, peer_addr.map(|a| a.ip())));
        let Some((stream, open, peer, name)) = admitted else {
            return;
        };
        // A connection the gate closed while the handshake ended starts no
        // agent: its socket is shut, so the session could not talk anyway.
        if ticket.finish().is_err() {
            return;
        }
        let Some(_session) = self.sessions.take() else {
            let limit = self.sessions.max();
            self.reject(
                stream,
                format!("{limit} sessions are running; the limit is {limit}"),
            );
            return;
        };
        self.session(stream, &open, (peer, &name), &from);
    }

    /// An unpaired or slow peer costs a place and the handshake's work: no
    /// agent, no directory, no file other than one `stat` of the trust store.
    fn handshake(&self, tcp: TcpStream, (from, ip): (&str, Option<IpAddr>)) -> Option<Admitted> {
        let refused = Arc::new(AtomicBool::new(false));
        let policy = Arc::new(self.policy.clone());
        let observer = {
            let (log, limit, refused) = (
                Arc::clone(&self.log),
                Arc::clone(&self.refusals),
                Arc::clone(&refused),
            );
            let (at, policy) = (from.to_string(), Arc::clone(&policy));
            Arc::new(move |r: &Refusal| {
                refused.store(true, Ordering::SeqCst);
                limit.line(&*log, weigh(r, &policy, &at), ip);
            })
        };
        let config = tls::server_config(&self.identity, policy.clone(), observer).ok()?;
        match tls::accept(config, tcp, self.setup_timeout) {
            Ok((stream, open, peer)) => {
                let name = policy.admit(&peer).unwrap_or_default();
                Some((stream, open, peer, name))
            }
            Err(e) => {
                // A refusal has said why already.
                if !refused.load(Ordering::SeqCst) {
                    let line = Weight::Noise(format!("{from}: no session: {e:#}"));
                    self.refusals.line(&*self.log, line, ip);
                }
                None
            }
        }
    }

    fn reject(&self, mut stream: Stream, why: String) {
        let line = Weight::Operator {
            reason: why.clone(),
            line: format!("refused a session: {why}"),
        };
        self.refusals.line(&*self.log, line, None);
        stream.sock.deadline = Instant::now() + REPLY_WINDOW;
        let reply = Reply {
            ok: false,
            error: Some(why),
        };
        let _ = tls::write_message(&mut stream, &reply);
    }

    fn session(&self, mut stream: Stream, open: &Open, (peer, name): (DeviceId, &str), from: &str) {
        stream.sock.deadline = Instant::now() + REPLY_WINDOW;
        let started = start_agent(&self.agent_exe, &self.sessions_dir, open);
        let agent = match started {
            Ok(agent) => agent,
            Err(e) => {
                self.reject(stream, format!("cannot start the agent: {e:#}"));
                return;
            }
        };
        if tls::write_message(
            &mut stream,
            &Reply {
                ok: true,
                error: None,
            },
        )
        .is_err()
        {
            agent.end();
            return;
        }
        (self.log)(&format!(
            "session for {name} ({}) from {from}",
            peer.short()
        ));
        let Agent {
            mut child,
            dir,
            local,
        } = agent;
        let tls::StreamParts { conn, sock } = tls::parts(stream);
        let policy = &self.policy;
        let last = Cell::new(Instant::now());
        let revoked = || {
            if last.get().elapsed() < REVOCATION_CHECK {
                return false;
            }
            last.set(Instant::now());
            // An unreadable store ends no session; it refuses new ones.
            matches!(
                policy.admit(&peer),
                Err(Refusal::NotPaired(_) | Refusal::WrongRole { .. })
            )
        };
        let ending = pump::run(conn, sock, local, &revoked);
        wait_then_kill(&mut child);
        remove_session(&dir);
        match ending {
            Ending::Clean => (self.log)(&format!("session for {name} ended")),
            Ending::Broken(why) => (self.log)(&format!("session for {name} cut: {why}")),
        }
    }
}

type Stream = tls::ServerStream;
type Admitted = (Stream, Open, DeviceId, String);

/// A counted set of places, taken and freed atomically. A `Slot` frees its
/// place when dropped, on every path, a panic included.
#[derive(Clone)]
struct Slots {
    used: Arc<AtomicUsize>,
    max: usize,
}

impl Slots {
    fn new(max: usize) -> Self {
        Slots {
            used: Arc::default(),
            max,
        }
    }

    fn max(&self) -> usize {
        self.max
    }

    /// Takes a place if one is free. The check and the increment are one step.
    fn take(&self) -> Option<Slot> {
        let mut seen = self.used.load(Ordering::SeqCst);
        loop {
            if seen >= self.max {
                return None;
            }
            match self.used.compare_exchange_weak(
                seen,
                seen + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(Slot(Arc::clone(&self.used))),
                Err(now) => seen = now,
            }
        }
    }
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How a refusal reaches the log. A flood of strangers must not hide the
/// refusal an owner needs to see, so the weight of a refusal decides.
enum Weight {
    /// A device the owner paired, or paired once: always logged.
    Known(String),
    /// A fault in this machine's own state: logged once for each reason in a
    /// window, and counted after.
    Operator { reason: String, line: String },
    /// Anyone else, and any failed handshake: limited for each source address.
    Noise(String),
}

fn weigh(refusal: &Refusal, policy: &StorePolicy, at: &str) -> Weight {
    match refusal {
        Refusal::WrongRole { .. } => Weight::Known(format!("{at}: refused: {refusal}")),
        Refusal::NotPaired(id) => match policy.retired_name(id) {
            Some(name) => Weight::Known(format!(
                "{at}: refused revoked device {name} ({}): it was removed from the trust store",
                id.short()
            )),
            None => Weight::Noise(format!("{at}: refused: {refusal}")),
        },
        Refusal::StoreUnusable(_) => Weight::Operator {
            reason: refusal.to_string(),
            line: format!("{at}: refused: {refusal}"),
        },
        Refusal::NotEd25519 | Refusal::NotPinned { .. } => {
            Weight::Noise(format!("{at}: refused: {refusal}"))
        }
    }
}

/// Lines a source may write in one window.
const SOURCE_BURST: usize = 3;

/// Lines that all sources beyond the tracked ones share in one window.
const OVERFLOW_BURST: usize = 10;

/// Source addresses told apart. More merge into one bucket, so the map and
/// the log stay bounded when the flood comes from everywhere.
const MAX_SOURCES: usize = 64;

/// Lines of paired devices in one window before the log holds back the rest.
/// A paired device that loops would reach it; a stranger cannot.
const KNOWN_CEILING: usize = 1000;

#[derive(Default)]
struct Bucket {
    written: usize,
    held_back: usize,
}

struct Counts {
    opened: Instant,
    sources: HashMap<IpAddr, Bucket>,
    overflow: Bucket,
    operator: HashMap<String, usize>,
    known_written: usize,
    known_held_back: usize,
}

impl Counts {
    fn fresh() -> Self {
        Counts {
            opened: Instant::now(),
            sources: HashMap::new(),
            overflow: Bucket::default(),
            operator: HashMap::new(),
            known_written: 0,
            known_held_back: 0,
        }
    }
}

/// The refusal log. Lines of paired devices are not limited by noise. Noise
/// is limited for each source address, in a bounded map. What was held back is
/// said by a timer at the end of the window, so the count arrives even when
/// no other line follows.
pub struct RefusalLog {
    window: Duration,
    state: Mutex<Counts>,
}

type Sink<'a> = &'a (dyn Fn(&str) + Send + Sync);

impl RefusalLog {
    pub fn new(window: Duration) -> Self {
        RefusalLog {
            window,
            state: Mutex::new(Counts::fresh()),
        }
    }

    fn counts(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn line(&self, log: Sink, weight: Weight, source: Option<IpAddr>) {
        match weight {
            Weight::Known(line) => self.known(log, &line),
            Weight::Operator { reason, line } => self.operator(log, (&reason, &line)),
            Weight::Noise(line) => self.noise(log, source, &line),
        }
    }

    fn known(&self, log: Sink, line: &str) {
        let mut counts = self.counts();
        match counts.known_written < KNOWN_CEILING {
            true => {
                counts.known_written += 1;
                log(line);
            }
            false => counts.known_held_back += 1,
        }
    }

    fn operator(&self, log: Sink, (reason, line): (&str, &str)) {
        let mut counts = self.counts();
        match counts.operator.get_mut(reason) {
            Some(held_back) => *held_back += 1,
            None => {
                counts.operator.insert(reason.to_string(), 0);
                log(line);
            }
        }
    }

    fn noise(&self, log: Sink, source: Option<IpAddr>, line: &str) {
        let mut counts = self.counts();
        let tracked = source
            .filter(|ip| counts.sources.contains_key(ip) || counts.sources.len() < MAX_SOURCES);
        let (bucket, burst) = match tracked {
            Some(ip) => (counts.sources.entry(ip).or_default(), SOURCE_BURST),
            None => (&mut counts.overflow, OVERFLOW_BURST),
        };
        match bucket.written < burst {
            true => {
                bucket.written += 1;
                log(line);
            }
            false => bucket.held_back += 1,
        }
    }

    /// At the end of a window, says what it held back and opens the next.
    fn tick(&self, log: Sink) {
        let mut counts = self.counts();
        if counts.opened.elapsed() < self.window {
            return;
        }
        let seconds = self.window.as_secs_f64().round().max(1.0) as u64;
        let mut noisy: Vec<(String, usize)> = counts
            .sources
            .iter()
            .filter(|(_, b)| b.held_back > 0)
            .map(|(ip, b)| (ip.to_string(), b.held_back))
            .collect();
        if counts.overflow.held_back > 0 {
            noisy.push(("other sources".into(), counts.overflow.held_back));
        }
        noisy.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let total: usize = noisy.iter().map(|(_, n)| n).sum();
        if total > 0 {
            let top: Vec<String> = noisy
                .iter()
                .take(3)
                .map(|(a, n)| format!("{a} ({n})"))
                .collect();
            log(&format!(
                "{total} refusals from unpaired or unreadable peers were not logged in the last \
                 {seconds} s; most: {}",
                top.join(", ")
            ));
        }
        for (reason, held_back) in counts.operator.iter().filter(|(_, n)| **n > 0) {
            log(&format!(
                "{held_back} more refusals in the last {seconds} s for the same reason were not \
                 logged: {reason}"
            ));
        }
        if counts.known_held_back > 0 {
            log(&format!(
                "{} refusals of paired devices were not logged in the last {seconds} s",
                counts.known_held_back
            ));
        }
        *counts = Counts::fresh();
    }

    /// Runs `tick` until `stopping`, on its own thread.
    fn run_timer(self: Arc<Self>, log: Arc<dyn Fn(&str) + Send + Sync>, stopping: Arc<AtomicBool>) {
        let step = (self.window / 10).clamp(Duration::from_millis(10), Duration::from_secs(1));
        std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                std::thread::sleep(step);
                self.tick(&*log);
            }
        });
    }
}

/// A started agent and the pipes that carry its frames.
struct Agent {
    child: Child,
    dir: PathBuf,
    local: Local,
}

impl Agent {
    fn end(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        remove_session(&self.dir);
    }
}

/// A paired home still names paths and programs the agent will act on, so
/// each is checked as the ssh path checks it: absolute, and no option.
fn check_open(open: &Open) -> Result<()> {
    if open.transport != tls::TRANSPORT_VERSION {
        bail!(
            "this worker speaks setup version {}, not {}",
            tls::TRANSPORT_VERSION,
            open.transport
        );
    }
    if !(0..=19).contains(&open.nice) {
        bail!("nice {} is outside 0 to 19", open.nice);
    }
    let absolute = |p: &PathBuf| p.is_absolute();
    let paths = open.programs.iter().chain(open.view.iter().flat_map(|v| {
        v.roots
            .iter()
            .chain(v.aliases.iter().flat_map(|(a, b)| [a, b]))
    }));
    if let Some(bad) = paths.clone().find(|p| !absolute(p)) {
        bail!("{} is not an absolute path", bad.display());
    }
    if let Some(view) = &open.view {
        if view.hostname.is_empty() || view.hostname.starts_with('-') {
            bail!("the home hostname is not usable");
        }
    }
    Ok(())
}

fn start_agent(exe: &Path, root: &Path, open: &Open) -> Result<Agent> {
    check_open(open)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = root.join(format!("{}-{nanos}", std::process::id()));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir.join("view"))
        .with_context(|| format!("cannot create {}", dir.display()))?;
    match spawn(exe, open, &dir) {
        Ok((child, local)) => Ok(Agent { child, dir, local }),
        Err(e) => {
            remove_session(&dir);
            Err(e)
        }
    }
}

fn spawn(exe: &Path, open: &Open, dir: &Path) -> Result<(Child, Local)> {
    let view = open.view.as_ref().map(|v| {
        let view = View {
            dir: dir.join("view"),
            roots: v.roots.clone(),
            aliases: v.aliases.clone(),
        };
        let home = HomeIdentity {
            uid: v.uid,
            gid: v.gid,
            hostname: v.hostname.clone(),
            rustup: v.rustup.clone(),
        };
        (view, home)
    });
    let argv = AgentArgv {
        binary: exe.as_os_str(),
        session: dir.as_os_str(),
        view: view.as_ref().map(|(v, h)| (v, h)),
    }
    .build();
    let mut words = niced(open.nice);
    words.extend(argv);
    let mut command = Command::new(&words[0]);
    command.args(&words[1..]);
    if !open.programs.is_empty() {
        let joined: Vec<String> = open
            .programs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        command.env(crate::fingerprint::PLACE_VAR, joined.join(":"));
    }
    if let Some(toolchain) = open.toolchain.as_deref().filter(|t| !t.is_empty()) {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot run {}", exe.display()))?;
    let stdin = child.stdin.take().context("agent has no stdin")?;
    let stdout = child.stdout.take().context("agent has no stdout")?;
    widen_pipe(&stdin);
    widen_pipe(&stdout);
    let local = Local {
        from_app: OwnedFd::from(stdout),
        to_app: OwnedFd::from(stdin),
    };
    Ok((child, local))
}

/// The agent exits when its stdin closes; it gets a while to clean up.
fn wait_then_kill(child: &mut Child) {
    let until = Instant::now() + AGENT_EXIT_WAIT;
    while Instant::now() < until {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Removes this session's directory, and any other that a dead agent left.
/// A directory whose agent never took its lock held no mount.
fn remove_session(dir: &Path) {
    if let Some(root) = dir.parent() {
        sessions::remove_stale(root, Path::new(""));
    }
    if dir.exists() && !dir.join("lock").exists() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_frees_on_drop_and_when_its_thread_panics() {
        let slots = Slots::new(2);
        let (a, b) = (slots.take().unwrap(), slots.take().unwrap());
        assert!(slots.take().is_none());
        drop(a);
        let c = slots.take().unwrap();
        let panicking = std::thread::spawn(move || {
            let _held = c;
            panic!("a handshake thread died");
        });
        assert!(panicking.join().is_err());
        assert!(slots.take().is_some(), "a panic freed its slot");
        drop(b);
    }

    #[test]
    fn many_threads_never_hold_more_slots_than_there_are() {
        let slots = Slots::new(5);
        let at_once = Arc::new(AtomicUsize::new(0));
        let over = Arc::new(AtomicBool::new(false));
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let (slots, at_once, over) = (slots.clone(), at_once.clone(), over.clone());
                std::thread::spawn(move || {
                    for _ in 0..2000 {
                        if let Some(_slot) = slots.take() {
                            if at_once.fetch_add(1, Ordering::SeqCst) + 1 > 5 {
                                over.store(true, Ordering::SeqCst);
                            }
                            at_once.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert!(!over.load(Ordering::SeqCst));
    }

    fn collect() -> (Arc<Mutex<Vec<String>>>, impl Fn(&str) + Send + Sync) {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        (lines, move |l: &str| {
            sink.lock().unwrap().push(l.to_string())
        })
    }

    fn ip(last: u32) -> Option<IpAddr> {
        Some(IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + last)))
    }

    #[test]
    fn noise_from_one_source_is_limited_and_another_source_is_not() {
        let (lines, log) = collect();
        let refusals = RefusalLog::new(Duration::from_secs(60));
        for n in 0..50 {
            refusals.line(&log, Weight::Noise(format!("a {n}")), ip(1));
        }
        refusals.line(&log, Weight::Noise("b".into()), ip(2));
        let lines = lines.lock().unwrap();
        assert_eq!(
            lines.iter().filter(|l| l.starts_with("a ")).count(),
            SOURCE_BURST
        );
        assert!(lines.contains(&"b".to_string()), "{lines:?}");
    }

    #[test]
    fn a_known_device_is_logged_however_much_noise_comes_first() {
        let (lines, log) = collect();
        let refusals = RefusalLog::new(Duration::from_secs(60));
        for n in 0..500 {
            refusals.line(&log, Weight::Noise(format!("noise {n}")), ip(1));
        }
        for n in 0..200 {
            refusals.line(&log, Weight::Known(format!("known {n}")), ip(1));
        }
        let lines = lines.lock().unwrap();
        assert_eq!(lines.iter().filter(|l| l.starts_with("known")).count(), 200);
    }

    #[test]
    fn a_flood_from_everywhere_keeps_the_map_and_the_log_bounded() {
        let (lines, log) = collect();
        let refusals = RefusalLog::new(Duration::from_secs(60));
        for source in 0..5000 {
            for _ in 0..10 {
                refusals.line(&log, Weight::Noise("x".into()), ip(source));
            }
        }
        assert!(refusals.counts().sources.len() <= MAX_SOURCES);
        let written = lines.lock().unwrap().len();
        assert!(
            written <= MAX_SOURCES * SOURCE_BURST + OVERFLOW_BURST,
            "{written}"
        );
    }

    #[test]
    fn the_timer_says_what_it_held_back_and_names_the_loudest_sources() {
        let (lines, log) = collect();
        let refusals = Arc::new(RefusalLog::new(Duration::from_millis(100)));
        for _ in 0..30 {
            refusals.line(&log, Weight::Noise("x".into()), ip(7));
        }
        for _ in 0..10 {
            refusals.line(&log, Weight::Noise("x".into()), ip(8));
        }
        let stopping = Arc::new(AtomicBool::new(false));
        let shared: Arc<dyn Fn(&str) + Send + Sync> = {
            let sink = Arc::clone(&lines);
            Arc::new(move |l: &str| sink.lock().unwrap().push(l.to_string()))
        };
        Arc::clone(&refusals).run_timer(shared, Arc::clone(&stopping));
        std::thread::sleep(Duration::from_millis(400));
        stopping.store(true, Ordering::SeqCst);
        let lines = lines.lock().unwrap();
        let summary = lines
            .iter()
            .find(|l| l.contains("not logged"))
            .expect("a summary");
        assert!(summary.contains("34 refusals"), "{summary}");
        let (first, second) = (
            summary.find("10.0.0.7").unwrap(),
            summary.find("10.0.0.8").unwrap(),
        );
        assert!(
            first < second,
            "the loudest source is named first: {summary}"
        );
    }

    #[test]
    fn a_fault_of_this_machine_is_logged_once_for_each_reason() {
        let (lines, log) = collect();
        let refusals = RefusalLog::new(Duration::from_secs(60));
        for n in 0..100 {
            let weight = Weight::Operator {
                reason: "store unusable".into(),
                line: format!("from {n}: store unusable"),
            };
            refusals.line(&log, weight, ip(n));
        }
        assert_eq!(lines.lock().unwrap().len(), 1);
    }
}
