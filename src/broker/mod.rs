//! `xcom run`: the broker. It starts the workers, serves the stubs on a
//! unix socket, and runs the command with cargo pointed at the stub.

mod carrier;
mod core;
pub mod export_report;
pub mod files;
mod gitfiles;
mod log;
mod pending;
mod policy;
mod roots;
#[cfg(test)]
mod scenario;
mod scope;
mod workers;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};

use self::core::{Broker, BrokerConfig};
use self::log::ProcessLog;
use self::policy::{Facts, Failure, Selection};
pub use self::roots::ExportPolicy;
use self::roots::RootInputs;
use self::workers::{FilesContext, StartContext, WorkerLink, WorkerSpec};
use crate::eligibility::HostFilesystem;
use crate::fingerprint;
use crate::jobserver::{Jobserver, SharedJobserver};
use crate::live::event::{Body, LinkState};
use crate::live::hub::{now_ms, End, Hub, Queued};
use crate::live::render::{self, SummaryFacts};
use crate::live::rundir::{self, RunDir, StartRecord};
use crate::live::state::EXIT_WORKER_PROBLEM;
use crate::live::terminal::{self, Console, Env, LiveView};
use crate::placement::PlaceMode;
use crate::private_dir::PrivateDir;
use crate::remote::{HomeIdentity, RemoteContext};
use crate::ssh::{self, WorkerUser};
use crate::stub::SOCKET_VAR;

pub struct RunArgs {
    /// Workers named by hand. When none, the worker source names them.
    pub workers: Vec<String>,
    /// The worker source command, from the flag, the environment or the
    /// config file; none means the run has no workers.
    pub source: Option<String>,
    pub worker_user: WorkerUser,
    pub place: PlaceMode,
    pub log: Option<PathBuf>,
    /// One line per file request, in FILE.HOST per worker.
    pub file_log: Option<PathBuf>,
    /// Off only for the negative control (`--fault no-rerun`).
    pub rerun_on_loss: bool,
    /// `--fault rerun-placed`: every placed process reruns at home at once.
    pub rerun_every_placed: bool,
    /// Off only for the negative control (`--fault no-cleanup`).
    pub clean_up_lost: bool,
    /// 10 under `--fault niced-services`, else 0.
    pub agent_nice: i32,
    /// A worker's extra time over its local time, as a fraction (rule 5).
    pub slope: f64,
    /// Thread speeds against home's by worker host, replacing the probe.
    pub speeds: Vec<(String, f64)>,
    /// What the run serves beyond the files git tracks.
    pub exports: ExportPolicy,
    /// Programs besides rustc that the run may place, as absolute paths.
    pub programs: Vec<PathBuf>,
    /// A copy of the run's events, as `--events` asks.
    pub events: Option<EventsTo>,
    /// A worker named by hand that cannot be used does not stop the run.
    pub fallback_home: bool,
    /// Any worker problem makes a run whose command succeeded exit 69.
    pub strict: bool,
    /// No live view and no clean summary; problems are still said.
    pub quiet: bool,
    pub command: Vec<OsString>,
}

/// Where `--events` writes its copy of the events.
#[derive(Debug, Clone, PartialEq)]
pub enum EventsTo {
    File(PathBuf),
    /// Standard output, which the command then no longer has: it writes to
    /// standard error instead.
    Stdout,
}

/// How the command ended. The caller applies it after cleanup.
pub enum Ending {
    Code(i32),
    Signal(i32),
}

struct Session {
    broker: Arc<Broker>,
    hub: Arc<Hub>,
    /// `--events -` took standard output, so the command writes to standard
    /// error instead.
    stdout_to_stderr: bool,
    socket: PathBuf,
    poller: Option<pending::Poller>,
    // Dropped last: removing it removes the socket.
    _dir: PrivateDir,
}

pub fn run(args: RunArgs) -> Ending {
    let env = Env::detect(args.quiet);
    let hub = Arc::new(Hub::new(Console::of(&env)));
    let recorder = match Recorder::begin(&hub, &args) {
        Ok(recorder) => recorder,
        Err(failure) => return failure.report(),
    };
    let interrupts = Interrupts::install();
    let session = match Session::start(&args, &hub) {
        Ok(session) => session,
        // A signal during start-up can end the workers first, and with them
        // the start: the run still ends by that signal, not as a failure.
        Err(failure) => {
            let pending = interrupts.pending();
            let code = pending.map_or(failure.code, |signo| 128 + signo);
            if pending.is_none() {
                failure.print();
            }
            recorder.finish(
                &hub,
                End {
                    signal: pending,
                    ..End::before_start(code)
                },
            );
            return pending.map_or(Ending::Code(code), Ending::Signal);
        }
    };
    let (ending, ran, live) = match interrupts.pending() {
        Some(signo) => (Ending::Signal(signo), false, None),
        None => {
            let live = LiveView::start(
                Arc::clone(&hub),
                terminal::choose(&env),
                hub.snapshot().machines.len(),
            );
            let (ending, ran) = session.run_command(&args, &interrupts);
            (ending, ran, Some(live))
        }
    };
    interrupts.command_ended();
    session.stop_polling();
    session
        .broker
        .shut_down_workers(&|| interrupts.is_hurrying());
    if let Some(live) = live {
        live.finish();
    }
    finish_run(&args, &env, (&hub, &recorder), (ending, ran))
}

/// Writes the end of the run, says it, and decides the exit status: the
/// command's, or 69 under `--strict` when a worker had a problem.
fn finish_run(
    args: &RunArgs,
    env: &Env,
    (hub, recorder): (&Arc<Hub>, &Recorder),
    (ending, ran): (Ending, bool),
) -> Ending {
    let (exit, signal) = match (&ending, ran) {
        (Ending::Code(code), true) => (Some(*code), None),
        (Ending::Signal(signo), _) => (None, Some(*signo)),
        (Ending::Code(_), false) => (None, None),
    };
    let problems = hub.problems();
    let fatal = hub.strict_problems();
    let strict_failed = args.strict && exit == Some(0) && fatal > 0;
    let xcom_exit = match (&ending, strict_failed) {
        (_, true) => EXIT_WORKER_PROBLEM,
        (Ending::Code(code), false) => *code,
        (Ending::Signal(signo), false) => 128 + signo,
    };
    recorder.finish(
        hub,
        End {
            ran,
            exit,
            signal,
            xcom_exit,
        },
    );
    let says_summary = ran && (problems > 0 || (env.tty && !args.quiet));
    if says_summary {
        let facts = SummaryFacts {
            strict: args.strict,
            strict_fails: fatal > 0,
            ran,
            width: env.size.filter(|_| env.tty).map(|(_, cols)| cols as usize),
        };
        let style = terminal::style_of(terminal::Mode::Pinned { fancy: env.color() });
        eprint!("{}", render::summary(&hub.snapshot(), &facts, style));
    }
    match strict_failed {
        true => Ending::Code(EXIT_WORKER_PROBLEM),
        false => ending,
    }
}

/// A run that cannot start: what it says, and the status it exits with.
struct StartFailure {
    code: i32,
    text: String,
}

impl StartFailure {
    fn print(&self) {
        eprint!("{}", self.text);
    }

    fn report(self) -> Ending {
        self.print();
        Ending::Code(self.code)
    }
}

impl From<anyhow::Error> for StartFailure {
    fn from(e: anyhow::Error) -> Self {
        StartFailure {
            code: crate::stub::XCOM_FAILED,
            text: format!("xcom: {e:#}\n"),
        }
    }
}

/// The run's record on disk: its directory, and the copy `--events` asks for.
struct Recorder {
    dir: Option<RunDir>,
}

impl Recorder {
    /// Makes the run directory, attaches the sinks and writes `run_started`.
    /// A directory that cannot be made is said once and the run goes on; an
    /// `--events` target that cannot be opened ends the run, because the
    /// caller asked for it.
    fn begin(hub: &Arc<Hub>, args: &RunArgs) -> Result<Recorder, StartFailure> {
        match &args.events {
            Some(EventsTo::File(path)) => {
                let file = std::fs::File::create(path)
                    .with_context(|| format!("cannot create the events file {}", path.display()))?;
                hub.add_sink("events copy", Box::new(Queued::new(file)));
            }
            Some(EventsTo::Stdout) => {
                hub.add_sink("events copy", Box::new(Queued::new(std::io::stdout())))
            }
            None => {}
        }
        let dir = Self::make_dir(hub);
        hub.emit(Body::RunStarted {
            run_id: dir.as_ref().map(|d| d.id().to_string()).unwrap_or_default(),
            pid: std::process::id(),
            argv0: args
                .command
                .first()
                .map(|a| a.to_string_lossy().into_owned())
                .unwrap_or_default(),
            home_slots: self::core::home_slots(),
            workers: selection_of(args).label().into(),
            strict: args.strict,
            fallback_home: args.fallback_home,
        });
        Ok(Recorder { dir })
    }

    fn make_dir(hub: &Arc<Hub>) -> Option<RunDir> {
        let made = rundir::runs_root().and_then(|root| {
            match std::env::var(crate::live::detach::RUN_ENV) {
                Ok(id) => RunDir::reserved(&root, &id),
                Err(_) => RunDir::create(&root, now_ms()),
            }
        });
        let dir = match made {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("xcom: cannot record this run ({e:#}); xcom top will not show it");
                return None;
            }
        };
        let recorded = dir
            .open_events()
            .map_err(anyhow::Error::from)
            .and_then(|file| {
                hub.add_sink("events file", Box::new(file));
                dir.write_start(&StartRecord {
                    v: crate::live::event::EVENT_VERSION,
                    run_id: dir.id().to_string(),
                    pid: std::process::id(),
                    pid_start_ticks: rundir::process_start_ticks(std::process::id()),
                    started_unix_ms: now_ms(),
                    cwd: std::env::current_dir()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    argv: std::env::args_os()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect(),
                    detached: std::env::var_os(crate::live::detach::RUN_ENV).is_some(),
                })
            });
        match recorded {
            Ok(()) => Some(dir),
            Err(e) => {
                eprintln!("xcom: cannot record this run ({e:#}); xcom top will not show it");
                None
            }
        }
    }

    /// Writes `run_ended`, then `summary.json`.
    fn finish(&self, hub: &Arc<Hub>, end: End) {
        let event = hub.end_run(end);
        hub.close();
        if let Some(dir) = &self.dir {
            if let Err(e) = dir.write_summary(&event) {
                eprintln!("xcom: cannot write the run's summary: {e:#}");
            }
        }
    }
}

/// Ctrl-C, a kill or a hangup. Installed before the workers start, so a
/// signal during start-up still ends the run in order, with its
/// directories removed; once the command runs, signals go to it. Once it
/// has ended, a signal hurries the end of the run: workers that have not
/// ended yet are killed.
#[derive(Default)]
struct Interrupts {
    command: AtomicU32,
    pending: AtomicI32,
    command_ended: AtomicBool,
    hurry: AtomicBool,
}

impl Interrupts {
    fn install() -> Arc<Self> {
        let interrupts = Arc::new(Interrupts::default());
        let handler = Arc::clone(&interrupts);
        let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
        if let Err(e) = crate::signals::forward(&signals, move |signo| handler.on_signal(signo)) {
            eprintln!("xcom: cannot handle signals ({e}); Ctrl-C may leave files behind");
        }
        interrupts
    }

    fn on_signal(&self, signo: i32) {
        self.pending.store(signo, Ordering::SeqCst);
        match self.command_ended.load(Ordering::SeqCst) {
            true => self.hurry.store(true, Ordering::SeqCst),
            false => self.forward(signo),
        }
    }

    /// From here on a signal hurries the end of the run, and none goes to
    /// the command, whose pid may be another process's by now.
    fn command_ended(&self) {
        self.command_ended.store(true, Ordering::SeqCst);
        self.command.store(0, Ordering::SeqCst);
    }

    fn is_hurrying(&self) -> bool {
        self.hurry.load(Ordering::SeqCst)
    }

    fn pending(&self) -> Option<i32> {
        Some(self.pending.load(Ordering::SeqCst)).filter(|s| *s != 0)
    }

    /// From here on signals go to `pid`, including one that came just before.
    fn command_started(&self, pid: u32) {
        self.command.store(pid, Ordering::SeqCst);
        if let Some(signo) = self.pending() {
            self.forward(signo);
        }
    }

    fn forward(&self, signo: i32) {
        let pid = self.command.load(Ordering::SeqCst);
        if pid != 0 {
            let _ = crate::signals::send(pid, signo);
        }
    }
}

/// Thread speeds against home's, by worker name.
type Speeds = Vec<(String, f64)>;

/// `--workers auto`: the paired workers that mDNS finds now.
pub const AUTO: &str = "auto";

/// How the run's workers are chosen, from the arguments alone.
fn selection_of(args: &RunArgs) -> Selection {
    match (args.workers.as_slice(), &args.source) {
        ([only], _) if only == AUTO => Selection::Auto { explicit: true },
        ([], Some(_)) => Selection::Source,
        ([], None) if crate::discover::report::has_paired_workers() => {
            Selection::Auto { explicit: false }
        }
        ([], None) => Selection::None,
        _ => Selection::Named,
    }
}

/// A worker source whose first answer said more workers may follow.
struct PendingPlan {
    command: String,
    initial: Vec<crate::discover::source::Candidate>,
}

/// The workers of this run, and what the choice found out on the way.
struct Plan {
    specs: Vec<WorkerSpec>,
    speeds: Speeds,
    selection: Selection,
    /// A device is paired as a worker.
    paired: bool,
    /// Candidates a source or a search offered, admitted or not.
    offered: usize,
    /// Candidates left out before any start, for the lines and the policy.
    misses: Vec<crate::discover::report::Miss>,
    pending: Option<PendingPlan>,
}

struct Discovered {
    admitted: Vec<crate::discover::Admitted>,
    misses: Vec<crate::discover::report::Miss>,
    paired: bool,
    offered: usize,
    pending: Option<PendingPlan>,
}

/// Resolves workers from `--workers auto`, `--source`, or passive paired
/// discovery; returns `None` when workers were named by hand or none apply.
fn discover_plan(args: &RunArgs, dir: &std::path::Path) -> Result<Option<Discovered>> {
    use crate::discover::report;
    match (args.workers.as_slice(), &args.source) {
        ([only], _) if only == AUTO => Ok(Some(discover_auto(dir, true)?)),
        (named, _) if named.iter().any(|w| w == AUTO) => anyhow::bail!(
            "'{AUTO}' finds the paired workers itself, so it cannot be listed with others; \
             use --workers {AUTO} alone, or name every worker"
        ),
        ([], Some(command)) => Ok(Some(discover_source(command, dir)?)),
        ([], None) if report::has_paired_workers() => Ok(Some(discover_auto(dir, false)?)),
        _ => Ok(None),
    }
}

fn discover_auto(dir: &std::path::Path, explicit: bool) -> Result<Discovered> {
    use crate::discover::{report, Candidates};
    let search = report::auto_search()?;
    if explicit && search.nobody_paired {
        search.print_lines();
    }
    let (admitted, unadmitted) =
        report::admitted_for_run(Candidates::Given(search.candidates), dir)?;
    let offered = admitted.len() + unadmitted.len();
    let mut misses = search.misses;
    misses.extend(unadmitted);
    Ok(Discovered {
        admitted,
        misses,
        paired: !search.nobody_paired,
        offered,
        pending: None,
    })
}

fn discover_source(command: &str, dir: &std::path::Path) -> Result<Discovered> {
    use crate::discover::{report, source};
    let listing = source::fetch(command)?;
    if listing.pending {
        return Ok(Discovered {
            admitted: Vec::new(),
            misses: Vec::new(),
            paired: false,
            offered: listing.workers.len(),
            pending: Some(PendingPlan {
                command: command.to_string(),
                initial: listing.workers,
            }),
        });
    }
    let (admitted, misses) = report::admit_source_candidates(&listing.workers, dir)?;
    let offered = admitted.len() + misses.len();
    Ok(Discovered {
        admitted,
        misses,
        paired: false,
        offered,
        pending: None,
    })
}

/// The workers of this run and their speeds. A worker named by hand takes
/// `--speed` and the spin probe; with none named, the source's admitted
/// workers come with the speed the reference compile gave, which `--speed`
/// overrides.
fn worker_plan(args: &RunArgs, dir: &std::path::Path, hub: &Hub) -> Result<Plan> {
    let selection = selection_of(args);
    let Some(found) = discover_plan(args, dir)? else {
        let specs = args.workers.iter().map(|w| WorkerSpec::parse(w));
        return Ok(Plan {
            specs: specs.collect::<Result<_>>()?,
            speeds: args.speeds.clone(),
            selection,
            paired: false,
            offered: 0,
            misses: Vec::new(),
            pending: None,
        });
    };
    if found.pending.is_none() {
        let names: Vec<&str> = found.admitted.iter().map(|w| w.name.as_str()).collect();
        if let Some((host, _)) = args
            .speeds
            .iter()
            .find(|(h, _)| !names.contains(&h.as_str()))
        {
            anyhow::bail!(
                "--speed names '{host}', which is not an admitted worker ({})",
                names.join(", ")
            );
        }
    }
    let measured = found
        .admitted
        .iter()
        .filter_map(|w| Some((w.name.clone(), w.speed?)));
    let speeds = args.speeds.iter().cloned().chain(measured).collect();
    for miss in &found.misses {
        hub.emit(policy::machine_event(&Failure::from(miss.clone())));
    }
    Ok(Plan {
        specs: found
            .admitted
            .into_iter()
            .map(Box::new)
            .map(WorkerSpec::Admitted)
            .collect(),
        speeds,
        selection,
        paired: found.paired,
        offered: found.offered,
        misses: found.misses,
        pending: found.pending,
    })
}

/// A shared master reaches one box whatever host ssh is given, so it serves
/// at most one ssh worker; two would both land on that box. A master that
/// does not answer ends the run: without it no worker is reachable, and a
/// timed run that quietly ran at home would be worthless. Workers from the
/// source have a master each and do not count.
fn check_shared_master(specs: &[WorkerSpec]) -> Result<()> {
    let Some(path) = ssh::control_path_from_env() else {
        return Ok(());
    };
    let hosts: Vec<&str> = specs
        .iter()
        .filter_map(|s| match s {
            WorkerSpec::Ssh { host } => Some(host.as_str()),
            WorkerSpec::Loopback { .. } | WorkerSpec::Tls { .. } | WorkerSpec::Admitted(_) => None,
        })
        .collect();
    if hosts.len() > 1 {
        anyhow::bail!(
            "{} names one master, but {} workers are reached over ssh; use one worker",
            ssh::CONTROL_PATH_ENV,
            hosts.len()
        );
    }
    hosts
        .first()
        .map_or(Ok(()), |host| ssh::Master::require_shared(host, &path))
}

/// Loads or creates this machine's device identity for TLS workers.
pub(super) fn load_tls_home() -> Result<carrier::TlsHome> {
    let (key, created) = crate::device::DeviceKey::load_or_create(&crate::device::key_path()?)?;
    if created {
        eprintln!(
            "xcom: made this machine's device key; its ID is {}",
            key.id()
        );
    }
    Ok(carrier::TlsHome {
        identity: crate::tls::Identity::new(&key)?,
        store: crate::trust::store_path()?,
    })
}

/// This machine's device identity, when a worker is reached over TLS. An
/// ssh-only run never reads or makes the key.
fn tls_home(specs: &[WorkerSpec]) -> Result<Option<carrier::TlsHome>> {
    if !specs.iter().any(WorkerSpec::is_tls) {
        return Ok(None);
    }
    Ok(Some(load_tls_home()?))
}

fn home_fingerprints(specs: &[WorkerSpec], programs: &[PathBuf]) -> BTreeMap<String, String> {
    match specs.is_empty() {
        true => BTreeMap::new(),
        false => {
            let mut all = fingerprint::local();
            all.extend(fingerprint::of_programs(programs));
            all
        }
    }
}

impl Session {
    fn start(args: &RunArgs, hub: &Arc<Hub>) -> Result<Session, StartFailure> {
        let dir = PrivateDir::create("run").context("cannot create the session directory")?;
        let plan = worker_plan(args, dir.path(), hub)?;
        check_shared_master(&plan.specs)?;
        let log = args.log.as_deref().map(ProcessLog::create);
        let log = log.transpose().context("cannot create the log")?;
        let export = export_plan(&args.exports)?;
        let remote = RemoteContext {
            user: args.worker_user,
            known_hosts: ssh::known_hosts_path()?,
            control_path: ssh::control_path_from_env(),
            dir: dir.path().to_path_buf(),
            roots: export.roots.clone(),
            home: HomeIdentity::of_this_process()?,
            agent_nice: args.agent_nice,
            programs: args.programs.clone(),
        };
        let files = FilesContext {
            exports: export.specs,
            log: args.file_log.clone(),
        };
        let tls = tls_home(&plan.specs)?;
        let ctx = StartContext {
            home: home_fingerprints(&plan.specs, &remote.programs),
            remote,
            files,
            tls,
        };
        let started = start_workers(&plan.specs, &ctx, hub);
        decide_start(args, &plan, &started)?;
        started.say_left_out(&plan);
        let (links, frames) = (started.links, started.frames);
        let programs = args.programs.clone();
        let (home_box, shared) = jobservers(dir.path(), &links)?;
        let broker = Arc::new(Broker::new(
            BrokerConfig {
                mode: args.place,
                roots: export.roots,
                writable: export.writable,
                log,
                rerun_on_loss: args.rerun_on_loss,
                rerun_every_placed: args.rerun_every_placed,
                clean_up_lost: args.clean_up_lost,
                home_box,
                shared,
                slope: args.slope,
                speeds: plan.speeds,
                programs,
                hub: Arc::clone(hub),
            },
            links,
        ));
        let watcher = Arc::clone(&broker);
        std::thread::spawn(move || watcher.watch_home_capacity());
        route_worker_frames(&broker, frames, plan.pending.is_some());
        let socket = dir.path().join("broker.sock");
        serve_socket(
            Arc::clone(&broker),
            UnixListener::bind(&socket).context("cannot bind the broker socket")?,
        );
        let poller = plan.pending.map(|pending| {
            pending::Poller::start(pending::PendingState {
                command: pending.command,
                initial: pending.initial,
                ctx,
                broker: Arc::clone(&broker),
                hub: Arc::clone(hub),
            })
        });
        Ok(Session {
            broker,
            hub: Arc::clone(hub),
            stdout_to_stderr: args.events == Some(EventsTo::Stdout),
            socket,
            poller,
            _dir: dir,
        })
    }

    fn stop_polling(&self) {
        if let Some(poller) = &self.poller {
            poller.stop();
        }
    }

    /// Runs the command. The flag is false when it could not be started.
    fn run_command(&self, args: &RunArgs, interrupts: &Interrupts) -> (Ending, bool) {
        let command = &args.command;
        let mut cmd = match self.command_env(command) {
            Ok(cmd) => cmd,
            Err(e) => {
                eprintln!("xcom: {e:#}");
                return (Ending::Code(crate::stub::XCOM_FAILED), false);
            }
        };
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => return (Ending::Code(cannot_run(&command[0], &e)), false),
        };
        self.hub.emit(Body::CommandStarted {
            command_pid: child.id(),
        });
        interrupts.command_started(child.id());
        let ending = match child.wait() {
            Ok(status) => status.code().map_or_else(
                || Ending::Signal(status.signal().unwrap_or(9)),
                Ending::Code,
            ),
            Err(e) => {
                eprintln!("xcom: cannot wait for the command: {e}");
                Ending::Code(crate::stub::XCOM_FAILED)
            }
        };
        (ending, true)
    }

    fn command_env(&self, command: &[OsString]) -> Result<Command> {
        let mut cmd = Command::new(&command[0]);
        let shared = self.broker.shared_makeflags();
        if self.stdout_to_stderr {
            let stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
            cmd.stdout(Stdio::from(stderr));
        }
        cmd.args(&command[1..])
            .env_remove(crate::live::detach::RUN_ENV)
            .env(SOCKET_VAR, &self.socket)
            .env("CARGO_MAKEFLAGS", &shared)
            .env("MAKEFLAGS", &shared)
            .env_remove("MFLAGS");
        match std::env::current_exe() {
            Ok(exe) => {
                warn_if_wrapper_replaced(&exe);
                cmd.env("RUSTC_WRAPPER", exe);
            }
            Err(e) => eprintln!("xcom: cannot find xcom's own path ({e}); rustc runs at home"),
        }
        if std::env::var_os("CARGO_BUILD_JOBS").is_none() {
            cmd.env(
                "CARGO_BUILD_JOBS",
                self.broker.pooled_threads().max(1).to_string(),
            );
        }
        Ok(cmd)
    }
}

/// Home's own jobserver, which the processes placed at home draw from, and
/// the one every cargo shares: a token for each slot of home and of each
/// worker that started (rule 5).
fn jobservers(
    dir: &std::path::Path,
    links: &[WorkerLink],
) -> Result<(Arc<Jobserver>, Arc<SharedJobserver>)> {
    let home_slots = self::core::home_slots();
    let home_box =
        Jobserver::create_by_path(dir, home_slots).context("cannot create home's jobserver")?;
    let workers: u32 = links.iter().map(|l| l.threads).sum();
    let shared = SharedJobserver::create(dir, home_slots + workers)
        .context("cannot create the shared jobserver")?;
    Ok((home_box, Arc::new(shared)))
}

fn export_plan(policy: &ExportPolicy) -> Result<roots::ExportPlan> {
    let inputs = RootInputs::gather(policy)?;
    let plan = roots::plan(&inputs, &HostFilesystem);
    for root in &plan.refused {
        eprintln!(
            "xcom: {} holds your home directory, so no worker sees it; \
             processes that need it run at home (run from a project below home)",
            root.display()
        );
    }
    for shadowing in &plan.shadowing {
        eprintln!("xcom: {}", shadowing.advice());
    }
    if let Some(file) = plan.unplaced.first() {
        anyhow::bail!(
            "--export-file {} is in no directory xcom exports; name a file of this project, \
             or of a path dependency",
            file.display()
        );
    }
    Ok(plan)
}

fn warn_if_wrapper_replaced(exe: &std::path::Path) {
    if let Some(old) = std::env::var_os("RUSTC_WRAPPER").filter(|w| !w.is_empty() && w != exe) {
        eprintln!(
            "xcom: RUSTC_WRAPPER={} is replaced for this run",
            old.to_string_lossy()
        );
    }
}

fn cannot_run(program: &OsString, e: &std::io::Error) -> i32 {
    eprintln!("xcom: cannot run {}: {e}", program.to_string_lossy());
    match e.kind() {
        std::io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

/// What starting the workers gave.
struct StartedWorkers {
    links: Vec<WorkerLink>,
    frames: Vec<Box<dyn Read + Send>>,
    /// Workers that were chosen and did not start.
    failures: Vec<Failure>,
}

impl StartedWorkers {
    /// One line for each worker that is left out and the run goes on
    /// without it.
    fn say_left_out(&self, plan: &Plan) {
        for miss in &plan.misses {
            eprintln!("{}", miss.line);
        }
        for failure in &self.failures {
            eprintln!("xcom: worker {}: {}; left out", failure.name, failure.why);
        }
        if self.links.is_empty() && plan.pending.is_none() {
            eprintln!("xcom: no reachable worker; running everything at home");
        }
    }
}

/// Starts each worker. One that fails is kept as a failure; whether the run
/// goes on without it is `decide_start`'s to say.
fn start_workers(specs: &[WorkerSpec], ctx: &StartContext, hub: &Hub) -> StartedWorkers {
    let mut started = StartedWorkers {
        links: Vec::new(),
        frames: Vec::new(),
        failures: Vec::new(),
    };
    for spec in specs {
        match workers::start(spec, ctx) {
            Ok(worker) => {
                hub.emit(Body::Machine {
                    machine: worker.link.name.clone(),
                    state: LinkState::Connected,
                    transport: Some(spec.transport().into()),
                    slots: Some(worker.link.threads),
                    reason: "started".into(),
                    why: None,
                    fix: None,
                });
                started.links.push(worker.link);
                started.frames.push(worker.frames);
            }
            Err(e) => {
                let failure = policy::classify(spec.name(), &e);
                hub.emit(policy::machine_event(&failure));
                if let WorkerSpec::Admitted(worker) = spec {
                    workers::void_admission(&worker.name, &e);
                }
                started.failures.push(failure);
            }
        }
    }
    started
}

/// Ends the start when a worker problem is one the run must not go past
/// (`policy::stops_run`). The workers that did start are shut down first.
fn decide_start(args: &RunArgs, plan: &Plan, started: &StartedWorkers) -> Result<(), StartFailure> {
    let failures: Vec<Failure> = plan
        .misses
        .iter()
        .cloned()
        .map(Failure::from)
        .chain(started.failures.iter().cloned())
        .collect();
    let facts = Facts {
        selection: plan.selection,
        fallback_home: args.fallback_home,
        paired: plan.paired,
        offered: plan.offered,
        started: started.links.len(),
        pending: plan.pending.is_some(),
        failures: &failures,
    };
    if !policy::stops_run(&facts) {
        return Ok(());
    }
    for link in &started.links {
        link.shut_down(&|| false);
    }
    Err(StartFailure {
        code: EXIT_WORKER_PROBLEM,
        text: policy::refusal_text(&facts),
    })
}

/// One reader thread per worker, and one watch over their heartbeats.
fn route_worker_frames(
    broker: &Arc<Broker>,
    frames: Vec<Box<dyn Read + Send>>,
    watch_for_late: bool,
) {
    if frames.is_empty() && !watch_for_late {
        return;
    }
    for (index, stream) in frames.into_iter().enumerate() {
        let broker = Arc::clone(broker);
        std::thread::spawn(move || broker.route_worker_frames(index, stream));
    }
    let broker = Arc::clone(broker);
    std::thread::spawn(move || broker.watch_heartbeats());
}

fn serve_socket(broker: Arc<Broker>, listener: UnixListener) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let broker = Arc::clone(&broker);
            std::thread::spawn(move || broker.serve_stub(stream));
        }
    });
}
