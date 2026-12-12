//! How a worker's frame stream is carried: a local child, ssh, or TLS. The
//! broker sees a reader and a writer for the frames and a `Carrier` to end
//! the worker with; nothing above this file knows which transport it has.

use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::workers::{LossReason, StartContext, WorkerSpec};
use crate::discover::Route;
use crate::eligibility::HostFilesystem;
use crate::fs::worker::widen_pipe;
use crate::launcher::View;
use crate::pump::{self, PumpHandle};
use crate::remote::{self, RemoteSession, Target};
use crate::tls::{self, HomeView, Identity, Open, TlsEndpoint};

/// How long to wait for the agent's ssh client to show how it ended, once
/// its stream has closed.
const CLIENT_EXIT_WAIT: Duration = Duration::from_millis(500);

/// What ends a worker and says why its stream ended.
pub trait Carrier: Send + Sync {
    /// Why the agent's stream ended.
    fn stream_end_reason(&self) -> LossReason;
    /// Cuts the worker off at once, so an orphan cannot write home.
    fn fence(&self);
    /// True once the worker has ended, as far as this transport can tell.
    fn has_ended(&self) -> bool;
    /// Removes what a worker that has ended left.
    fn shut_down(&self);
    /// Ends a worker that failed to start.
    fn abort(&self);
}

/// A started agent's stream and what ends it.
pub struct Opened {
    pub writer: Box<dyn Write + Send>,
    pub reader: Box<dyn Read + Send>,
    pub carrier: Box<dyn Carrier>,
    /// True when the agent shows home's files, so home serves them.
    pub serves_files: bool,
}

/// Home's TLS identity and trust store, loaded when a run has a TLS worker.
#[derive(Clone)]
pub struct TlsHome {
    pub identity: Identity,
    pub store: std::path::PathBuf,
}

pub fn open(spec: &WorkerSpec, ctx: &StartContext) -> Result<Opened> {
    match spec {
        WorkerSpec::Loopback { .. } => open_loopback(),
        WorkerSpec::Ssh { host } => open_ssh(ctx, &ctx.remote.hand_named(host), host),
        WorkerSpec::Tls { name, endpoint } => open_tls(ctx, endpoint, name),
        WorkerSpec::Admitted(worker) => match &worker.route {
            Route::Ssh(target) => open_ssh(ctx, target, &worker.name),
            Route::Tls(endpoint) => open_tls(ctx, endpoint, &worker.name),
        },
    }
}

/// A child's stdio as a stream. The caller sets `serves_files` if the agent
/// serves home's files, which only the loopback agent does not.
fn from_child(mut child: Child, carrier: impl FnOnce(Child) -> Box<dyn Carrier>) -> Result<Opened> {
    let stdin = child.stdin.take().context("agent has no stdin")?;
    let stdout = child.stdout.take().context("agent has no stdout")?;
    // Puts and content cross in megabytes; the default 64 KiB pipe to ssh
    // makes each wait for ssh to be scheduled once per 64 KiB (M4b).
    widen_pipe(&stdin);
    widen_pipe(&stdout);
    Ok(Opened {
        writer: Box::new(stdin),
        reader: Box::new(stdout),
        carrier: carrier(child),
        serves_files: false,
    })
}

fn open_loopback() -> Result<Opened> {
    let child = spawn_loopback_agent()?;
    from_child(child, |child| {
        Box::new(LocalAgent {
            child: Mutex::new(child),
        })
    })
}

/// The loopback agent leads its own process group, so Ctrl-C at the
/// terminal reaches the broker, which shuts the agent down in order.
fn spawn_loopback_agent() -> Result<Child> {
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().context("cannot find xcom's own executable")?;
    Command::new(exe)
        .args(["worker", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .context("cannot start the loopback agent")
}

fn open_ssh(ctx: &StartContext, target: &Target, name: &str) -> Result<Opened> {
    let agent = remote::start(&ctx.remote, target).with_context(|| format!("worker {name}"))?;
    let session = agent.session;
    let opened = from_child(agent.child, |child| {
        Box::new(SshAgent {
            child: Mutex::new(child),
            session,
        })
    })?;
    Ok(Opened {
        serves_files: true,
        ..opened
    })
}

fn open_tls(ctx: &StartContext, endpoint: &TlsEndpoint, name: &str) -> Result<Opened> {
    let tls = ctx
        .tls
        .as_ref()
        .context("this run has no device identity")?;
    let open = open_message(ctx);
    let established = tls::dial(&tls.identity, &tls.store, endpoint, &open)
        .with_context(|| format!("worker {name}"))?;
    let bridge = pump::bridge(established.conn, established.tcp, Box::new(|| false))
        .context("cannot start the TLS stream")?;
    Ok(Opened {
        writer: Box::new(bridge.writer),
        reader: Box::new(bridge.reader),
        carrier: Box::new(TlsAgent {
            handle: bridge.handle,
        }),
        serves_files: true,
    })
}

/// What the ssh path puts on the agent's command line, as a message.
fn open_message(ctx: &StartContext) -> Open {
    let remote = &ctx.remote;
    let view = View::of_roots(std::path::PathBuf::new(), &remote.roots, &HostFilesystem);
    let home = &remote.home;
    Open {
        transport: tls::TRANSPORT_VERSION,
        view: Some(HomeView {
            uid: home.uid,
            gid: home.gid,
            hostname: home.hostname.clone(),
            rustup: home.rustup.clone(),
            roots: view.roots,
            aliases: view.aliases,
        }),
        programs: remote.programs.clone(),
        nice: remote.agent_nice,
        toolchain: std::env::var("RUSTUP_TOOLCHAIN")
            .ok()
            .filter(|t| !t.is_empty()),
    }
}

struct LocalAgent {
    child: Mutex<Child>,
}

fn lock(child: &Mutex<Child>) -> std::sync::MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(|p| p.into_inner())
}

fn kill(child: &Mutex<Child>) {
    let mut child = lock(child);
    let _ = child.kill();
    let _ = child.wait();
}

impl Carrier for LocalAgent {
    fn stream_end_reason(&self) -> LossReason {
        LossReason::AgentExit
    }

    fn fence(&self) {
        kill(&self.child);
    }

    fn has_ended(&self) -> bool {
        child_has_ended(&self.child)
    }

    fn shut_down(&self) {
        let _ = lock(&self.child).wait();
    }

    fn abort(&self) {
        kill(&self.child);
    }
}

fn child_has_ended(child: &Mutex<Child>) -> bool {
    // An error from `try_wait` means there is no child left to wait for.
    lock(child)
        .try_wait()
        .map_or(true, |status| status.is_some())
}

struct SshAgent {
    child: Mutex<Child>,
    session: RemoteSession,
}

impl SshAgent {
    /// True when the agent's ssh client ended on a signal. The stream's end
    /// can come before the exit status does, so this looks for a moment.
    fn client_was_killed(&self) -> bool {
        let mut child = lock(&self.child);
        let until = Instant::now() + CLIENT_EXIT_WAIT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.signal().is_some(),
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                _ => return false,
            }
        }
    }
}

impl Carrier for SshAgent {
    /// The ssh master died, the ssh client that carried the stream was
    /// killed, or the agent died. A shared master outlives its clients, so a
    /// killed client is the only sign.
    fn stream_end_reason(&self) -> LossReason {
        match !self.session.master_alive() || self.client_was_killed() {
            true => LossReason::SshDead,
            false => LossReason::AgentExit,
        }
    }

    /// The master closes first, so the worker's mounts die and an orphan
    /// cannot write home (M2, M4a); then the agent's local end dies.
    fn fence(&self) {
        self.session.fence();
        kill(&self.child);
    }

    fn has_ended(&self) -> bool {
        child_has_ended(&self.child)
    }

    fn shut_down(&self) {
        let _ = lock(&self.child).wait();
        self.session.close();
    }

    fn abort(&self) {
        kill(&self.child);
        self.session.close();
    }
}

struct TlsAgent {
    handle: PumpHandle,
}

impl Carrier for TlsAgent {
    fn stream_end_reason(&self) -> LossReason {
        // The pump ends a moment after the stream does.
        let until = Instant::now() + CLIENT_EXIT_WAIT;
        while self.handle.ending().is_none() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        match self.handle.ending() {
            Some(pump::Ending::Clean) | None => LossReason::AgentExit,
            Some(pump::Ending::Broken(_)) => LossReason::LinkDead,
        }
    }

    /// Cutting the connection makes the worker close the agent's stdin; the
    /// agent then unmounts and ends.
    fn fence(&self) {
        self.handle.cut();
    }

    fn has_ended(&self) -> bool {
        self.handle.ended()
    }

    fn shut_down(&self) {
        self.handle.finish();
    }

    fn abort(&self) {
        self.handle.cut();
        self.handle.finish();
    }
}
