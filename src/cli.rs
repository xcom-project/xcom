//! The xcom command line (Linux only; see `main.rs`).

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};

use xcom::broker::files::exports::ExportSpec;
use xcom::broker::files::session::SessionArgs;
use xcom::broker::files::Faults;
use xcom::broker::ExportPolicy;
use xcom::launcher::{
    self, Launcher, NamespaceLauncher, PlainLauncher, SystemRoots, Toolchain, View,
};
use xcom::placement::PlaceMode;
use xcom::ssh::WorkerUser;
use xcom::{
    agent, broker, device_cmd, discover, doctor, doctor_agent, fs, sessions, signals, stub,
};

#[derive(Parser)]
#[command(
    name = "xcom",
    version,
    about = "Place compile processes on other boxes at exec time"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run COMMAND with rustc processes placed across the pool.
    #[command(after_long_help = "\
If the terminal looks broken after xcom was killed with SIGKILL (the live view's \
scroll region stays set, and output scrolls in part of the screen), run `reset`. \
No program can undo that itself after SIGKILL. The next `xcom run` on the same \
terminal also repairs it.")]
    Run {
        /// Workers to pool, comma-separated: host names or addresses,
        /// `tls:HOST[:PORT]`, or `loopback` for an agent on this box
        /// (`loopback:NAME` to run several). A worker that is named and
        /// cannot be used stops the run (see --fallback-home). `auto`
        /// (alone) uses the paired workers that mDNS finds now. With none,
        /// the worker source names them; with no source either, the paired
        /// workers that mDNS finds, if any are paired.
        #[arg(long, value_delimiter = ',')]
        workers: Vec<String>,
        /// The worker source: a command that prints the candidates as
        /// JSON. Default: $XCOM_WORKER_SOURCE, then `worker_source` in
        /// $XDG_CONFIG_HOME/xcom/config.json.
        #[arg(long, value_name = "COMMAND")]
        source: Option<String>,
        /// The user that runs placed processes on a worker: `self`, the ssh
        /// login user, or `agents`, a separate account reached with sudo.
        #[arg(long, value_enum, env = "XCOM_WORKER_USER", default_value_t = WorkerUser::Login)]
        worker_user: WorkerUser,
        #[arg(long, value_enum, default_value_t = PlaceMode::Auto)]
        place: PlaceMode,
        /// Write one JSON line per process to FILE.
        #[arg(long, value_name = "FILE")]
        log: Option<PathBuf>,
        /// Write one line per file request to FILE.HOST: op, microseconds
        /// at home, bytes, path.
        #[arg(long, value_name = "FILE", hide = true)]
        file_log: Option<PathBuf>,
        /// Controls: no-rerun fails a lost worker's processes; rerun-placed
        /// runs every placed process again at home with no worker lost;
        /// no-cleanup leaves a lost process's files at home; niced-services
        /// runs each worker's agent at nice 10, as before rule 5.
        #[arg(long, value_delimiter = ',', hide = true)]
        fault: Vec<String>,
        /// A worker's extra time over its local time, as a fraction: its
        /// placement rate divides by `1 + S`. The default is the slope
        /// fitted on one Rust workspace (bench/m7-report.md).
        #[arg(long, default_value_t = 0.062, value_name = "S", hide = true)]
        slope: f64,
        /// A program besides rustc that this run may place, as an absolute
        /// path; repeat for each, or join with `:` in XCOM_PLACE. It runs
        /// through `$RUSTC_WRAPPER PROGRAM ARGS...`, for example under
        /// `xargs -P N "$RUSTC_WRAPPER" PROGRAM`. It is placed when its
        /// paths lie under the exported roots, it needs no stdin, it writes
        /// only to writable roots, and it is under a root or hashes the same
        /// on the worker.
        #[arg(
            long = "program",
            env = "XCOM_PLACE",
            value_delimiter = ':',
            value_parser = parse_program,
            value_name = "PATH"
        )]
        programs: Vec<PathBuf>,
        /// A worker's thread speed against home's, replacing the spin
        /// probe's score. HOST is the worker as given to --workers.
        #[arg(long, value_parser = parse_speed, value_name = "HOST=RATIO", hide = true)]
        speed: Vec<(String, f64)>,
        /// Write a copy of the run's events to FILE, as NDJSON, or to
        /// standard output with `-`; then the command's standard output goes
        /// to standard error. The run directory always has the events too
        /// (docs/spec/events.md).
        #[arg(long, value_name = "FILE|-")]
        events: Option<String>,
        /// Run at home when a worker that was named cannot be used. By
        /// default such a run does not start, and exits 69.
        #[arg(long)]
        fallback_home: bool,
        /// Exit 69 when a worker had a problem and the command succeeded.
        #[arg(long)]
        strict: bool,
        /// Show no live view and no summary of a clean run. A worker problem
        /// is still said.
        #[arg(short, long)]
        quiet: bool,
        /// Start the run in the background, print its id and exit once the
        /// command has started. Follow it with `xcom top ID`.
        #[arg(long)]
        detach: bool,
        #[command(flatten)]
        exports: ExportArgs,
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        command: Vec<OsString>,
    },
    /// Show a run: its job and its machines. Reads the run's files, so it
    /// works for a run that is live, finished or dead. With no RUN, the
    /// newest live run.
    Top {
        /// A run id, or the start of one.
        #[arg(value_name = "RUN")]
        run: Option<String>,
        /// Print one JSON object for programs instead of a screen for people.
        #[arg(long)]
        json: bool,
    },
    /// Serve the Model Context Protocol on standard input and output, so an
    /// agent can start a run, poll it and read its result. It keeps no state:
    /// every call reads the run directories (docs/mcp.md).
    Mcp,
    /// Run one process where the broker places it. Cargo reaches this as RUSTC_WRAPPER.
    Exec {
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "PROGRAM"
        )]
        argv: Vec<OsString>,
    },
    /// List the workers the source offers, with each one's address, state
    /// and the reason for it.
    Workers {
        /// The worker source; see `xcom run --help`.
        #[arg(long, value_name = "COMMAND")]
        source: Option<String>,
        /// Print one JSON object for programs instead of a table for people.
        #[arg(long)]
        json: bool,
        /// Check every worker again; ignore the admissions that are kept.
        #[arg(long)]
        refresh: bool,
    },
    /// Check that each worker is ready, with the fix for each problem; with
    /// --exports, list what a run started here would export. With neither,
    /// check this machine: its device key, trust store and paired workers,
    /// the xcom on PATH, bubblewrap and FUSE. A worker over TLS
    /// is written `tls:HOST[:PORT]`. With --agent, your own coding agent
    /// then helps you fix what failed.
    Doctor {
        #[arg(conflicts_with = "show_exports", value_name = "HOST")]
        hosts: Vec<String>,
        /// The user that runs placed processes on a worker: `self`, the ssh
        /// login user, or `agents`, a separate account reached with sudo.
        #[arg(long, value_enum, env = "XCOM_WORKER_USER", default_value_t = WorkerUser::Login)]
        worker_user: WorkerUser,
        /// Print one JSON object for programs instead of lines for people.
        #[arg(long)]
        json: bool,
        /// Instead of checking workers, list each root a run started in
        /// this directory would export, and the files it would withhold.
        /// Needs no worker.
        #[arg(long = "exports")]
        show_exports: bool,
        #[command(flatten)]
        exports: ExportArgs,
        /// Then start your coding agent, `claude` or `codex`, in a new
        /// private directory that holds the report and a guide to fixing
        /// xcom, to help you fix what failed. With no name, claude if it is
        /// on PATH, else codex. xcom sends nothing over the network itself.
        /// Put each HOST before --agent.
        #[arg(
            long,
            value_enum,
            value_name = "AGENT",
            num_args = 0..=1,
            conflicts_with_all = ["json", "show_exports"]
        )]
        agent: Option<Option<doctor_agent::AgentCli>>,
    },
    /// Run one command as root once you approve it in a dialog that shows
    /// the exact command. It is for a coding agent, which has no terminal
    /// to type a password in. xcom runs `sudo -A -k -- COMMAND`, and sudo
    /// asks xcom's dialog for the password, which goes to sudo alone. sudo
    /// caches no login, so one approval runs one command. The command reads
    /// xcom's standard input.
    #[command(after_long_help = "\
If a sudoers rule with NOPASSWD covers the command, sudo runs it with no dialog, \
as a typed sudo would. The dialog is zenity, else kdialog, on Linux with DISPLAY or \
WAYLAND_DISPLAY set, and osascript on macOS. With none of them, or a command longer \
than 1000 characters, nothing runs: xcom prints the sudo line to run in your own \
terminal and exits 75. A cancelled dialog or a refused password runs nothing and \
exits 77. Every such case ends with a line that starts `xcom sudo: nothing ran`; \
read that line, since the command's own status can be any number. If sudoers does \
not allow the command, sudo says so itself and exits 1.")]
    Sudo {
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        command: Vec<String>,
    },
    /// Print this machine's device ID, making its key on first use.
    Id {
        /// Print one JSON object for programs instead of the ID alone.
        #[arg(long)]
        json: bool,
    },
    /// Pair this machine with another by comparing a six-digit code on both
    /// screens. On one machine run `xcom pair --accept`; on the other run
    /// `xcom pair` (it finds the first by mDNS) or `xcom pair HOST[:PORT]`
    /// (an address, for networks with no multicast, such as a tailnet).
    Pair(xcom::pair_cmd::PairArgs),
    /// Join the home that printed a line with `xcom pair --token`, which is
    /// how a machine is paired without anyone reading a code on it.
    Join(xcom::join_cmd::JoinArgs),
    /// List the paired devices that mDNS finds on this network now, by
    /// device ID. Devices that are not paired are counted, never named.
    Discover {
        /// Print one JSON object for programs instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Pair devices: list, add or remove the machines this one trusts.
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
    /// Listen for homes and start an agent for each session, over TLS with
    /// device keys. Runs as you; stop it with Ctrl-C.
    Serve {
        /// Where to listen. The default reaches only this machine; give
        /// this machine's LAN address to serve others.
        #[arg(long, default_value = "127.0.0.1:7620", value_name = "ADDR:PORT")]
        listen: String,
        /// Sessions at once; a home normally holds one per run.
        #[arg(long, default_value_t = xcom::serve::DEFAULT_MAX_SESSIONS, value_name = "N")]
        max_sessions: usize,
        /// Print one JSON object for programs when listening.
        #[arg(long)]
        json: bool,
        /// Do not advertise this worker by mDNS. By default a worker that
        /// listens on an address other than loopback does.
        #[arg(long)]
        no_mdns: bool,
    },
    /// Exec PROGRAM with FD closed by that exec, so the agent sees the
    /// exec as end of file. Runs inside a worker's namespace.
    #[command(hide = true)]
    ExecProbe {
        #[arg(long)]
        fd: i32,
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "PROGRAM"
        )]
        argv: Vec<OsString>,
    },
    /// Serve frames on stdin and stdout. Started by `xcom run`.
    #[command(hide = true)]
    Worker {
        #[arg(long, required = true)]
        stdio: bool,
        /// This agent's session directory: locked while the agent runs, and
        /// its stale siblings removed at start.
        #[arg(long, value_name = "DIR")]
        session: Option<PathBuf>,
        #[command(flatten)]
        namespace: NamespaceArgs,
    },
    /// The agent with an xcomfs mount at MOUNT. Started by `xcom fs-session`.
    #[command(hide = true)]
    FsWorker {
        #[arg(long, required = true)]
        stdio: bool,
        #[arg(long, value_name = "MOUNT")]
        mount: PathBuf,
    },
    /// Serve exports to one worker command and place every stub on it (M4a bench).
    #[command(hide = true)]
    FsSession(FsSessionArgs),
}

#[derive(Subcommand)]
enum TrustAction {
    /// Trust a device. A repeat with the same ID changes its name or roles.
    Add {
        /// The device ID, as `xcom id` prints it on the other machine.
        id: String,
        #[arg(long, value_name = "NAME")]
        name: String,
        /// What it may do: `worker` (you may place work on it), `home` (it
        /// may place work on you). Repeat or join with commas.
        #[arg(long, value_enum, required = true, value_delimiter = ',')]
        role: Vec<xcom::trust::Role>,
    },
    /// List the trusted devices.
    List {
        /// Print one JSON object for programs instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Stop trusting a device, by name or ID. Its sessions end.
    Remove {
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
    },
    /// Say where a paired worker can be reached when mDNS does not find it:
    /// over a VPN, or on a network with no multicast. `--workers auto` tries
    /// these addresses, in this order, after the one it last reached it at.
    Set {
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
        /// A host name, an IPv4 or an IPv6 address, with an optional port
        /// (default 7620): `lab-2.example.net`, `192.0.2.10:7621`,
        /// `[2001:db8::7]:7620`. A name is resolved at each run. Repeat for
        /// more; the list replaces the one before.
        #[arg(
            long = "address",
            value_name = "HOST[:PORT]",
            required_unless_present = "no_address"
        )]
        address: Vec<String>,
        /// Forget every declared address.
        #[arg(long, conflicts_with = "address")]
        no_address: bool,
    },
}

/// What a run serves beyond the files git tracks.
#[derive(clap::Args)]
struct ExportArgs {
    /// Also serve the files git neither tracks nor ignores. Secret-shaped
    /// files (.env*, *.pem, *.key, id_*, credentials*) stay refused.
    #[arg(long)]
    export_untracked: bool,
    /// Serve this file even if it is untracked or secret-shaped. Repeat
    /// for each file.
    #[arg(long = "export-file", value_name = "PATH")]
    export_files: Vec<PathBuf>,
}

impl ExportArgs {
    fn policy(self) -> ExportPolicy {
        ExportPolicy {
            untracked: self.export_untracked,
            files: self.export_files,
        }
    }

    fn is_default(&self) -> bool {
        !self.export_untracked && self.export_files.is_empty()
    }
}

#[derive(clap::Args)]
struct FsSessionArgs {
    /// `PATH[:ro|:static]`; repeat for each root.
    #[arg(long = "export", required = true, value_name = "PATH[:ro|:static]")]
    exports: Vec<String>,
    #[arg(long, value_name = "SOCKET")]
    socket: PathBuf,
    /// One line per file request: op, microseconds, bytes, path.
    #[arg(long, value_name = "FILE")]
    log: Option<PathBuf>,
    /// Negative controls: no-invalidate, no-drain, no-lease, coarse-validator.
    #[arg(long, value_delimiter = ',')]
    fault: Vec<String>,
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "WORKER_COMMAND"
    )]
    worker: Vec<OsString>,
}

/// Home's side of a closed namespace, as `xcom run` passes it to an agent.
#[derive(clap::Args)]
struct NamespaceArgs {
    /// Mount xcomfs at DIR, and run each process in a closed namespace
    /// that shows home's files from it.
    #[arg(
        long,
        value_name = "DIR",
        requires_all = ["home_uid", "home_gid", "home_hostname", "home_rustup"]
    )]
    mount: Option<PathBuf>,
    /// One root of the view; repeat for each.
    #[arg(long = "root", value_name = "PATH")]
    roots: Vec<PathBuf>,
    /// LINK is a symlink to the root TARGET inside the namespace, as at home.
    #[arg(long = "alias", num_args = 2, value_names = ["LINK", "TARGET"])]
    aliases: Vec<PathBuf>,
    #[arg(long)]
    home_uid: Option<u32>,
    #[arg(long)]
    home_gid: Option<u32>,
    #[arg(long)]
    home_hostname: Option<String>,
    #[arg(long)]
    home_rustup: Option<PathBuf>,
}

/// Every first word that is a subcommand and not a program to place. A word
/// missing here runs as a program at home (`xcom join` once ran coreutils
/// `join`), so `every_subcommand_is_listed` checks the list against clap.
const SUBCOMMANDS: &[&str] = &[
    "id",
    "pair",
    "join",
    "discover",
    "trust",
    "serve",
    "run",
    "top",
    "mcp",
    "exec",
    "workers",
    "doctor",
    "sudo",
    "worker",
    "exec-probe",
    "fs-worker",
    "fs-session",
    "help",
];

pub fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    if let Some(code) = xcom::sudo::as_askpass(&args) {
        std::process::exit(code)
    }
    let code = match wrapper_argv(&args) {
        Some(argv) => stub::exec(argv),
        None => dispatch(args),
    };
    std::process::exit(code)
}

/// Cargo runs `$RUSTC_WRAPPER /path/to/rustc ARGS...` with no subcommand.
/// Anything that is not a subcommand or an option is that form, also
/// outside a run: a build script may keep RUSTC_WRAPPER and drop XCOM_SOCK,
/// and then the program runs at home.
fn wrapper_argv(args: &[OsString]) -> Option<Vec<OsString>> {
    let first = args.get(1)?.to_str().unwrap_or("/");
    let is_ours = SUBCOMMANDS.contains(&first) || first.starts_with('-');
    (!is_ours).then(|| args[1..].to_vec())
}

fn dispatch(args: Vec<OsString>) -> i32 {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => return report_usage(e),
    };
    match cli.command {
        Commands::Run {
            workers,
            source,
            worker_user,
            place,
            log,
            file_log,
            fault,
            slope,
            programs,
            speed,
            events,
            fallback_home,
            strict,
            quiet,
            detach,
            exports,
            command,
        } => {
            // With no --workers, the broker checks --speed against the
            // names the source gives.
            let checked = run_faults(&fault).and_then(|f| {
                if !workers.is_empty() && workers != [broker::AUTO] {
                    check_speed_hosts(&workers, &speed)?;
                }
                check_slope(slope)?;
                Ok((f, discover::source::configured(source)?))
            });
            let (faults, source) = match checked {
                Ok(checked) => checked,
                Err(e) => {
                    eprintln!("xcom: {e:#}");
                    return stub::XCOM_FAILED;
                }
            };
            let events = events.map(|target| match target.as_str() {
                "-" => broker::EventsTo::Stdout,
                _ => broker::EventsTo::File(PathBuf::from(target)),
            });
            if detach && std::env::var_os(xcom::live::detach::RUN_ENV).is_none() {
                return detached(events.as_ref());
            }
            let run = broker::RunArgs {
                workers,
                source,
                worker_user,
                place,
                log,
                file_log,
                rerun_on_loss: !faults.no_rerun,
                rerun_every_placed: faults.rerun_placed,
                clean_up_lost: !faults.no_cleanup,
                agent_nice: if faults.niced_services { 10 } else { 0 },
                slope,
                speeds: speed,
                exports: exports.policy(),
                programs,
                events,
                fallback_home,
                strict,
                quiet,
                command,
            };
            match broker::run(run) {
                broker::Ending::Code(code) => code,
                broker::Ending::Signal(signo) => signals::reraise(signo),
            }
        }
        Commands::Top { run, json } => xcom::top_cmd::run(xcom::top_cmd::TopArgs { run, json }),
        Commands::Mcp => xcom::mcp::run(),
        Commands::Exec { argv } => stub::exec(argv),
        Commands::Workers {
            source,
            json,
            refresh,
        } => workers_listing(source, (json, refresh)),
        Commands::Doctor {
            show_exports: true,
            json,
            exports,
            ..
        } => doctor::run_exports(&exports.policy(), json),
        Commands::Doctor { exports, .. } if !exports.is_default() => {
            eprintln!("xcom: --export-untracked and --export-file go with doctor --exports");
            stub::XCOM_FAILED
        }
        Commands::Doctor {
            agent: Some(agent),
            hosts,
            worker_user,
            ..
        } => doctor_with_agent(agent, hosts, worker_user),
        Commands::Doctor { hosts, json, .. } if hosts.is_empty() => doctor::run_local(json),
        Commands::Doctor {
            hosts,
            worker_user,
            json,
            ..
        } => doctor::run(&doctor::DoctorArgs {
            hosts,
            user: worker_user,
            json,
        }),
        Commands::Sudo { command } => xcom::sudo::run(&command),
        Commands::Id { json } => exit_code("id", device_cmd::id(json)),
        Commands::Pair(args) => exit_code("pair", xcom::pair_cmd::run(args)),
        Commands::Join(args) => exit_code("join", xcom::join_cmd::run(args)),
        Commands::Discover { json } => exit_code("discover", xcom::discover_cmd::run(json)),
        Commands::Trust { action } => exit_code("trust", trust_action(action)),
        Commands::Serve {
            listen,
            max_sessions,
            json,
            no_mdns,
        } => exit_code(
            "serve",
            device_cmd::serve(device_cmd::ServeArgs {
                listen,
                max_sessions,
                json,
                advertise: !no_mdns,
            }),
        ),
        Commands::ExecProbe { fd, argv } => launcher::exec_probed(fd, &argv),
        Commands::Worker {
            session, namespace, ..
        } => exit_code("worker", serve_worker(session, namespace)),
        Commands::FsWorker { mount, .. } => exit_code(
            "fs-worker",
            fs::worker::serve_stdio(mount, Box::new(PlainLauncher)),
        ),
        Commands::FsSession(args) => exit_code("fs-session", fs_session(args)),
    }
}

/// `xcom run --detach`: the run goes on in a session of its own, and this
/// process answers with its id.
fn detached(events: Option<&broker::EventsTo>) -> i32 {
    if events == Some(&broker::EventsTo::Stdout) {
        eprintln!(
            "xcom: --detach and --events - cannot go together: a detached run has no standard \
             output. Give --events a FILE; the run directory has the events too"
        );
        return stub::XCOM_FAILED;
    }
    let started = xcom::live::rundir::runs_root()
        .and_then(|root| xcom::live::detach::start(&root, std::env::args_os().skip(1).collect()));
    match started {
        Ok(code) => code,
        Err(e) => {
            eprintln!("xcom: {e:#}");
            stub::XCOM_FAILED
        }
    }
}

/// `xcom doctor --agent`: the checks, then the agent with their report. An
/// agent that is not on PATH stops it before any check runs.
fn doctor_with_agent(
    requested: Option<doctor_agent::AgentCli>,
    hosts: Vec<String>,
    user: WorkerUser,
) -> i32 {
    let agent = match doctor_agent::find(requested) {
        Ok(agent) => agent,
        Err(line) => {
            eprintln!("{line}");
            return doctor_agent::NO_AGENT;
        }
    };
    let report = match hosts.is_empty() {
        true => doctor::local_report(),
        false => doctor::hosts_report(&hosts, user),
    };
    print!("{}", report.human());
    agent.start(&doctor_agent::Handoff {
        report_json: serde_json::to_string_pretty(&report).unwrap_or_default(),
        recheck: recheck_argv(hosts, user),
    })
}

/// This xcom's `doctor` with the same hosts and worker user.
fn recheck_argv(hosts: Vec<String>, user: WorkerUser) -> Vec<String> {
    let xcom = std::env::current_exe().map_or("xcom".into(), |p| p.display().to_string());
    let mut argv = vec![xcom, "doctor".into()];
    argv.extend(hosts);
    if user == WorkerUser::Agents {
        argv.extend(["--worker-user".into(), "agents".into()]);
    }
    argv
}

fn trust_action(action: TrustAction) -> anyhow::Result<()> {
    match action {
        TrustAction::Add { id, name, role } => device_cmd::trust_add(device_cmd::TrustAdd {
            id,
            name,
            roles: role,
        }),
        TrustAction::List { json } => device_cmd::trust_list(json),
        TrustAction::Remove { target } => device_cmd::trust_remove(&target),
        TrustAction::Set {
            target, address, ..
        } => device_cmd::trust_set(&target, &address),
    }
}

/// `xcom workers`, from its `--json` and `--refresh` flags.
fn workers_listing(source: Option<String>, (json, refresh): (bool, bool)) -> i32 {
    use discover::report::{Format, WorkersArgs};
    use discover::CachePolicy;
    discover::report::workers_command(WorkersArgs {
        source,
        format: if json {
            Format::Programs
        } else {
            Format::People
        },
        cache: if refresh {
            CachePolicy::Ignore
        } else {
            CachePolicy::Use
        },
    })
}

fn fs_session(args: FsSessionArgs) -> anyhow::Result<()> {
    let exports = args.exports.iter().map(|e| ExportSpec::parse(e));
    broker::files::session::run(SessionArgs {
        exports: exports.collect::<anyhow::Result<_>>()?,
        socket: args.socket,
        log: args.log,
        faults: faults(&args.fault)?,
        worker: args.worker,
    })
}

fn faults(names: &[String]) -> anyhow::Result<Faults> {
    let mut faults = Faults::default();
    for name in names {
        match name.as_str() {
            "no-invalidate" => faults.no_invalidate = true,
            "no-drain" => faults.no_drain = true,
            "no-lease" => faults.no_lease = true,
            "coarse-validator" => faults.coarse_validator = true,
            other => anyhow::bail!("unknown fault '{other}'"),
        }
    }
    Ok(faults)
}

/// The controls `xcom run` takes.
#[derive(Default)]
struct RunFaults {
    no_rerun: bool,
    rerun_placed: bool,
    no_cleanup: bool,
    niced_services: bool,
}

/// An absolute program path for `--program`.
fn parse_program(text: &str) -> Result<PathBuf, String> {
    match xcom::fingerprint::program_problem(text) {
        Some(problem) => Err(problem),
        None => Ok(PathBuf::from(text)),
    }
}

/// `HOST=RATIO` for `--speed`: a worker's thread speed against home's.
fn parse_speed(text: &str) -> Result<(String, f64), String> {
    let (host, ratio) = text
        .split_once('=')
        .ok_or("expected HOST=RATIO, such as 192.0.2.41=0.78")?;
    let ratio: f64 = ratio
        .parse()
        .map_err(|_| format!("'{ratio}' is not a number"))?;
    if host.is_empty() || !ratio.is_finite() || ratio <= 0.0 {
        return Err("expected a host and a ratio above 0, such as 192.0.2.41=0.78".into());
    }
    Ok((host.to_string(), ratio))
}

/// A `--speed` for a host that is not a worker would change nothing and
/// hide a typo.
fn check_speed_hosts(workers: &[String], speeds: &[(String, f64)]) -> anyhow::Result<()> {
    match speeds.iter().find(|(h, _)| !workers.contains(h)) {
        Some((host, _)) => anyhow::bail!(
            "--speed names '{host}', which is not in --workers; give the host as --workers does"
        ),
        None => Ok(()),
    }
}

fn check_slope(slope: f64) -> anyhow::Result<()> {
    if !slope.is_finite() || slope < 0.0 {
        anyhow::bail!("--slope must be 0 or more, not {slope}");
    }
    Ok(())
}

fn run_faults(names: &[String]) -> anyhow::Result<RunFaults> {
    let mut faults = RunFaults::default();
    for name in names {
        match name.as_str() {
            "no-rerun" => faults.no_rerun = true,
            "rerun-placed" => faults.rerun_placed = true,
            "no-cleanup" => faults.no_cleanup = true,
            "niced-services" => faults.niced_services = true,
            other => anyhow::bail!(
                "unknown fault '{other}'; xcom run takes no-rerun, rerun-placed, no-cleanup \
                 and niced-services"
            ),
        }
    }
    Ok(faults)
}

fn exit_code(what: &str, result: anyhow::Result<()>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("xcom: {what}: {e:#}");
            stub::XCOM_FAILED
        }
    }
}

/// An agent with a mount serves files and runs processes in a namespace;
/// one without (loopback) runs them plainly.
fn serve_worker(session: Option<PathBuf>, ns: NamespaceArgs) -> anyhow::Result<()> {
    fs::worker::point_at_fusermount();
    let _claim = session.as_deref().map(claim_session).transpose()?;
    match ns.mount.clone() {
        Some(mount) => fs::worker::serve_stdio(mount.clone(), namespace_launcher(mount, ns)?),
        None => agent::serve_stdio(Box::new(PlainLauncher)),
    }
}

/// Locks this agent's session directory, then removes the directories that
/// earlier agents left behind when they died.
fn claim_session(dir: &std::path::Path) -> anyhow::Result<sessions::Claim> {
    let claim = sessions::claim(dir)
        .with_context(|| format!("cannot lock the session directory {}", dir.display()))?;
    if let Some(root) = dir.parent() {
        for stale in sessions::remove_stale(root, dir) {
            eprintln!("xcom: worker: removed stale session {}", stale.display());
        }
    }
    Ok(claim)
}

fn namespace_launcher(dir: PathBuf, ns: NamespaceArgs) -> anyhow::Result<Box<dyn Launcher>> {
    let missing = |name: &str| format!("--mount needs {name}");
    Ok(Box::new(NamespaceLauncher {
        view: View {
            dir,
            roots: ns.roots,
            aliases: ns
                .aliases
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[link, target]| (link.clone(), target.clone()))
                .collect(),
        },
        home_uid: ns.home_uid.with_context(|| missing("--home-uid"))?,
        home_gid: ns.home_gid.with_context(|| missing("--home-gid"))?,
        home_hostname: ns
            .home_hostname
            .with_context(|| missing("--home-hostname"))?,
        toolchain: Toolchain {
            worker_rustup: launcher::own_rustup()?,
            home_rustup: ns.home_rustup.with_context(|| missing("--home-rustup"))?,
        },
        bwrap: launcher::find_on_path("bwrap")?,
        system: SystemRoots::of_this_box(),
        trampoline: std::env::current_exe().context("cannot find xcom's own executable")?,
    }))
}

/// Help and version go to stdout with 0; a usage error is xcom's own failure.
fn report_usage(e: clap::Error) -> i32 {
    let _ = e.print();
    match e.kind() {
        clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => 0,
        _ => stub::XCOM_FAILED,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_subcommand_is_listed_so_none_runs_as_a_program() {
        use clap::CommandFactory;
        let mut declared: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        let mut listed: Vec<String> = SUBCOMMANDS
            .iter()
            .filter(|word| **word != "help")
            .map(|word| word.to_string())
            .collect();
        declared.sort();
        listed.sort();
        assert_eq!(listed, declared);
    }

    use super::*;

    #[test]
    fn run_help_says_how_to_repair_a_terminal_after_sigkill() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("run")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("SIGKILL") && help.contains("reset"), "{help}");
    }

    #[test]
    fn a_worker_runs_placed_processes_as_the_ssh_login_unless_told_otherwise() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        for name in ["run", "doctor"] {
            let sub = command.find_subcommand_mut(name).unwrap();
            let arg = sub
                .get_arguments()
                .find(|a| a.get_id() == "worker_user")
                .unwrap();
            let default: Vec<_> = arg.get_default_values().iter().collect();
            assert_eq!(default, ["self"], "{name}");
            assert_eq!(
                arg.get_env().and_then(|e| e.to_str()),
                Some("XCOM_WORKER_USER"),
                "{name}"
            );
        }
    }

    #[test]
    fn speed_is_a_host_and_a_positive_ratio() {
        assert_eq!(
            parse_speed("192.0.2.41=0.78"),
            Ok(("192.0.2.41".to_string(), 0.78))
        );
        for bad in ["192.0.2.41", "=0.78", "h=", "h=x", "h=0", "h=-1", "h=inf"] {
            assert!(parse_speed(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_speed_for_a_host_that_is_not_a_worker_is_refused() {
        let workers = vec!["192.0.2.41".to_string()];
        let other = vec![("192.0.2.43".to_string(), 0.78)];
        let err = check_speed_hosts(&workers, &other).unwrap_err();
        assert!(format!("{err}").contains("192.0.2.43"));
        let same = vec![("192.0.2.41".to_string(), 0.78)];
        assert!(check_speed_hosts(&workers, &same).is_ok());
        assert!(check_slope(0.062).is_ok());
        assert!(check_slope(-0.1).is_err());
    }
}
