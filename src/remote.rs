//! A worker reached over ssh: xcom's own binary pushed into a cache keyed
//! by its sha256, a per-session directory, and the agent started as the
//! worker user with its stdio as the frame stream. The agent mounts xcomfs
//! in the session directory and shows it to each process as home's tree.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};

use crate::eligibility::HostFilesystem;
use crate::fingerprint;
use crate::launcher::View;
use crate::push::{push_binary, run_script, CACHE};
use crate::ssh::{Endpoint, Master, WorkerUser};

pub use crate::push::own_binary_hash;

/// Who and where home is, as a placed process must see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeIdentity {
    pub uid: u32,
    pub gid: u32,
    pub hostname: String,
    /// Home's `RUSTUP_HOME`, where cargo's toolchain paths point.
    pub rustup: PathBuf,
}

impl HomeIdentity {
    pub fn of_this_process() -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        let rustup = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(&home).join(".rustup"));
        let uname = rustix::system::uname();
        Ok(HomeIdentity {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
            hostname: uname.nodename().to_string_lossy().into_owned(),
            rustup,
        })
    }
}

/// How to reach one worker over ssh and who runs its processes.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub endpoint: Endpoint,
    pub user: WorkerUser,
}

/// What every remote worker of a run shares. `user`, `known_hosts` and
/// `control_path` are the defaults of a worker named by hand; a sourced
/// worker brings its own `Target`.
#[derive(Clone)]
pub struct RemoteContext {
    pub user: WorkerUser,
    pub known_hosts: PathBuf,
    /// The master every worker shares, from `XCOM_SSH_CONTROL_PATH`.
    pub control_path: Option<PathBuf>,
    /// Home directory for control sockets and ssh logs.
    pub dir: PathBuf,
    /// Every exported root, in each form home writes it.
    pub roots: Vec<PathBuf>,
    pub home: HomeIdentity,
    /// The agent's niceness: 0, except under the control `niced-services`,
    /// which puts it back at M5's 10 to measure what rule 5 changed.
    pub agent_nice: i32,
    /// The programs besides rustc that the run may place; the worker hashes
    /// them for home to compare.
    pub programs: Vec<PathBuf>,
}

/// A started remote agent and everything that must be closed after it.
pub struct RemoteAgent {
    pub session: RemoteSession,
    pub child: Child,
}

/// The master and the worker-side session directory.
pub struct RemoteSession {
    master: Master,
    user: WorkerUser,
    dir: String,
    /// The agent binary on the worker.
    binary: String,
}

impl RemoteSession {
    /// Removes the session directory and closes the master. Call after the
    /// agent has exited. After a fence the directory stays on the worker,
    /// for the next session's agent to remove. `rm` stays on this
    /// filesystem, so a mount left in the directory is never entered.
    pub fn close(&self) {
        if self.master.is_closed() {
            return;
        }
        let rm = self.as_user(&["rm", "-rf", "--one-file-system", "--", &self.dir]);
        if let Err(e) = self.master.run(&rm) {
            eprintln!(
                "xcom: cannot remove {} on {}: {e:#}",
                self.dir, self.master.host
            );
        }
        self.master.close();
    }

    /// Closes xcom's own master at once: every channel on it ends, the
    /// agent's stream and the worker's mounts with it. A shared master stays
    /// open; the caller then kills the agent's ssh client, which ends its channel.
    pub fn fence(&self) {
        self.master.close();
    }

    pub fn master_alive(&self) -> bool {
        self.master.is_alive()
    }

    fn as_user<'a>(&self, argv: &[&'a str]) -> Vec<&'a OsStr> {
        let prefix = self.user.prefix().iter().map(OsString::as_os_str);
        prefix.chain(argv.iter().map(|w| OsStr::new(*w))).collect()
    }
}

impl RemoteContext {
    /// A worker named by hand: the pinned keys and the shared master.
    pub fn hand_named(&self, host: &str) -> Target {
        Target {
            endpoint: Endpoint {
                host: host.to_string(),
                known_hosts: self.known_hosts.clone(),
                control_path: self.control_path.clone(),
                login: None,
                port: None,
            },
            user: self.user,
        }
    }
}

pub fn start(ctx: &RemoteContext, target: &Target) -> Result<RemoteAgent> {
    let user = target.user;
    let master = Master::open(&target.endpoint, &ctx.dir)?;
    let binary = push_binary(&master, user)?;
    let dir = make_session_dir(&master, user)?;
    let session = RemoteSession {
        master,
        user,
        dir,
        binary,
    };
    let view = View::of_roots(
        PathBuf::from(&session.dir).join("view"),
        &ctx.roots,
        &HostFilesystem,
    );
    let argv = AgentArgv {
        binary: OsStr::new(&session.binary),
        session: OsStr::new(&session.dir),
        view: Some((&view, &ctx.home)),
    };
    let mut command = with_programs(&ctx.programs);
    command.extend(niced(ctx.agent_nice));
    command.extend(argv.build());
    // A session that fails to start removes its directory on the worker.
    match spawn_agent(&session, &command) {
        Ok(child) => Ok(RemoteAgent { session, child }),
        Err(e) => {
            session.close();
            Err(e)
        }
    }
}

fn spawn_agent(session: &RemoteSession, argv: &[OsString]) -> Result<Child> {
    // The agent and its file daemon run at nice 0: every frame and every
    // write waits on them. Each placed process runs at its stub's niceness
    // (rule 5), which keeps placed work behind the worker's owners.
    let mut words: Vec<&OsStr> = session
        .user
        .prefix()
        .iter()
        .map(OsString::as_os_str)
        .collect();
    words.extend(argv.iter().map(OsString::as_os_str));
    session
        .master
        .command(&words)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("cannot start the agent over ssh")
}

/// `nice -n N` to put before a command, or nothing at 0.
pub fn niced(nice: i32) -> Vec<OsString> {
    match nice {
        0 => Vec::new(),
        n => vec!["nice".into(), "-n".into(), n.to_string().into()],
    }
}

/// `env XCOM_PLACE=P1:P2` to put before a command, or nothing with no programs.
fn with_programs(programs: &[PathBuf]) -> Vec<OsString> {
    if programs.is_empty() {
        return Vec::new();
    }
    let joined: Vec<String> = programs.iter().map(|p| p.display().to_string()).collect();
    vec![
        "env".into(),
        format!("{}={}", fingerprint::PLACE_VAR, joined.join(":")).into(),
    ]
}

/// The agent's command line: `xcom worker --stdio`, its session directory,
/// and the namespace it runs processes in, when it has a view of home.
pub struct AgentArgv<'a> {
    pub binary: &'a OsStr,
    pub session: &'a OsStr,
    pub view: Option<(&'a View, &'a HomeIdentity)>,
}

impl AgentArgv<'_> {
    pub fn build(&self) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec![self.binary.into(), "worker".into(), "--stdio".into()];
        argv.extend(["--session".into(), self.session.into()]);
        let Some((view, home)) = self.view else {
            return argv;
        };
        argv.extend(["--mount".into(), view.dir.clone().into()]);
        for root in &view.roots {
            argv.extend(["--root".into(), root.into()]);
        }
        for (link, target) in &view.aliases {
            argv.extend(["--alias".into(), link.into(), target.into()]);
        }
        argv.extend(["--home-uid".into(), home.uid.to_string().into()]);
        argv.extend(["--home-gid".into(), home.gid.to_string().into()]);
        argv.extend(["--home-hostname".into(), home.hostname.clone().into()]);
        argv.extend(["--home-rustup".into(), home.rustup.clone().into()]);
        argv
    }
}

/// A fresh directory for this session, private to the worker user.
fn make_session_dir(master: &Master, user: WorkerUser) -> Result<String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let id = format!("{}-{}", std::process::id(), nanos);
    let script = format!(
        "set -e; umask 077; d=\"{CACHE}/sessions/{id}\"; mkdir -p \"$d/view\"; printf %s \"$d\""
    );
    let dir = run_script(master, user, &script).context("cannot create the session directory")?;
    if !dir.starts_with('/') || !dir.ends_with(&id) {
        bail!("the worker reported session directory '{dir}'");
    }
    Ok(dir)
}
