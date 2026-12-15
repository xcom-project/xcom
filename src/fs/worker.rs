//! The agent with the xcomfs mount beside it: `xcom worker --mount DIR`,
//! which runs each process in a namespace that shows the mount, and the
//! bench's `xcom fs-worker --mount DIR`, which runs them plainly. The mount
//! shows home's absolute paths under DIR.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use fuser::{BackgroundSession, Config, INodeNo, MountOption, Notifier, SessionACL};

use crate::agent::{self, Extension};
use crate::launcher::Launcher;
use crate::protocol::{FileStats, Frame, ProcId};
use crate::sink::FrameSink;

use super::client::Client;
use super::content::ContentCache;
use super::daemon::XcomFs;
use super::invalidator::{Apply, Invalidator, Job};
use super::nodes;
use super::shared::{lock, Shared};
use super::wire::{FileFrame, Now};
use super::writers::Writers;

/// FUSE handler threads. A handler waiting on home must not stall a stat
/// answered from a lease.
const HANDLER_THREADS: usize = 8;

/// How often pending files are checked against their time and size limits.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// fusermount3 is only setuid through NixOS's wrapper.
const NIXOS_FUSERMOUNT: &str = "/run/wrappers/bin/fusermount3";

/// Bytes the content cache and the worker's own copies may hold together.
const CACHE_MAX_VAR: &str = "XCOM_CACHE_MAX_BYTES";
const CACHE_MAX_DEFAULT: u64 = 4 << 30;

pub fn serve_stdio(mount: PathBuf, launcher: Box<dyn Launcher>) -> Result<()> {
    point_at_fusermount();
    raise_fd_limit();
    widen_pipe(rustix::stdio::stdout());
    let cap = cache_cap()?;
    let start: agent::ExtensionStart = Box::new(move |sink| {
        let extension: Arc<dyn Extension> = Arc::new(FsExtension::mount(&mount, (sink, cap))?);
        Ok(extension)
    });
    agent::serve_stdio_with(launcher, Some(start))
}

/// The fusermount3 a mount uses: FUSERMOUNT_PATH, else NixOS's setuid
/// wrapper, else the name, found on PATH.
pub fn fusermount() -> PathBuf {
    if let Some(path) = std::env::var_os("FUSERMOUNT_PATH") {
        return path.into();
    }
    match Path::new(NIXOS_FUSERMOUNT).exists() {
        true => NIXOS_FUSERMOUNT.into(),
        false => "fusermount3".into(),
    }
}

/// Runs before any thread starts, so setting the variable is sound.
pub fn point_at_fusermount() {
    if std::env::var_os("FUSERMOUNT_PATH").is_none() && Path::new(NIXOS_FUSERMOUNT).exists() {
        std::env::set_var("FUSERMOUNT_PATH", NIXOS_FUSERMOUNT);
    }
}

/// Every open file of every placed process is a descriptor here too, and
/// the soft limit (often 1024) is far below what a parallel build holds.
fn raise_fd_limit() {
    use rustix::process::{getrlimit, setrlimit, Resource};
    let mut limit = getrlimit(Resource::Nofile);
    if limit.current < limit.maximum {
        limit.current = limit.maximum;
        if let Err(e) = setrlimit(Resource::Nofile, limit) {
            eprintln!("xcom: fs-worker: cannot raise the open file limit: {e}");
        }
    }
}

/// The frame stream's pipe to sshd. A put writes megabytes into it before
/// `close` returns; at the default 64 KiB each put waits for sshd to be
/// scheduled once per 64 KiB, which on a loaded worker cost more than the
/// link (M4b tax split). Not a pipe, or over the limit: left as it is.
pub fn widen_pipe(fd: impl std::os::fd::AsFd) {
    let _ = rustix::pipe::fcntl_setpipe_size(fd, PIPE_BYTES);
}

/// The unprivileged ceiling of `/proc/sys/fs/pipe-max-size` by default.
const PIPE_BYTES: usize = 1 << 20;

fn cache_cap() -> Result<u64> {
    match std::env::var(CACHE_MAX_VAR) {
        Ok(text) => text
            .parse()
            .with_context(|| format!("{CACHE_MAX_VAR}='{text}' is not a byte count")),
        Err(_) => Ok(CACHE_MAX_DEFAULT),
    }
}

struct FsExtension {
    shared: Arc<Shared>,
    invalidator: Arc<Invalidator>,
    session: Mutex<Option<BackgroundSession>>,
}

impl FsExtension {
    fn mount(mount: &Path, (sink, cap): (FrameSink, u64)) -> Result<Self> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(mount)
            .with_context(|| format!("cannot create mount point {}", mount.display()))?;
        let root =
            ContentCache::default_root().context("neither XDG_CACHE_HOME nor HOME is set")?;
        let cache = ContentCache::open(&root)
            .with_context(|| format!("cannot open the content cache in {}", root.display()))?;
        let client = Client::new(sink, Arc::new(Writers::default()));
        let shared = Shared::new(client, (cache, cap))
            .with_context(|| format!("cannot prepare the session's files in {}", root.display()))?;
        let shared = Arc::new(shared);
        shared.enforce_cap();
        start_sweep(Arc::downgrade(&shared));
        let fs = XcomFs {
            shared: Arc::clone(&shared),
            owner: (
                rustix::process::geteuid().as_raw(),
                rustix::process::getegid().as_raw(),
            ),
        };
        let session = fuser::spawn_mount(fs, mount, &mount_config())
            .with_context(|| format!("cannot mount xcomfs on {}", mount.display()))?;
        let invalidator = Arc::new(Invalidator::start(KernelCache(session.notifier())));
        Ok(FsExtension {
            shared,
            invalidator,
            session: Mutex::new(Some(session)),
        })
    }

    /// Home says `name` in `dir` changed. Runs on the stream reader, so the
    /// lease table changes before the next frame; the kernel side is queued.
    /// The worker made none of these changes itself: home holds those back.
    fn invalidate(&self, (dir, name): (&[u8], &[u8]), now: Now) {
        if !name.is_empty() {
            self.drop_own_copy(&nodes::join(dir, name));
        }
        let revoked = lock(&self.shared.leases).update((dir, name), now);
        for (stale, _) in &revoked.stale {
            self.shared.cache.evict(&nodes::join(dir, stale));
        }
        if !name.is_empty() {
            self.shared.cache.evict(&nodes::join(dir, name));
        }
        let mut nodes = lock(&self.shared.nodes);
        let Some(parent) = nodes.id_of(dir) else {
            return;
        };
        for name in revoked
            .same_file
            .into_iter()
            .chain(revoked.names.iter().cloned())
        {
            let path = nodes::join(dir, &name);
            nodes.forget_pages(&path);
            if let Some(ino) = nodes.id_of(&path) {
                self.invalidator.push(Job::Inode { ino });
            }
        }
        for name in revoked.names {
            self.invalidator.push(Job::Entry { parent, name });
        }
    }

    /// Someone at home changed a file this worker wrote. A copy home
    /// already has gives way; one with unsent writes is kept, and its put
    /// at close wins, as the last writer does on a local disk.
    fn drop_own_copy(&self, path: &[u8]) {
        let mut own = lock(&self.shared.own);
        let clean = own.get(path).is_some_and(|copy| copy.is_clean_now());
        if clean {
            own.unlink(path);
        }
    }

    fn on_reply(&self, frame: FileFrame) {
        let Some(req) = frame.reply_to() else { return };
        let effect = self.shared.client.effect_of(req);
        self.shared.apply_effect(effect, &frame);
        self.shared.client.deliver(req, frame);
    }
}

impl Extension for FsExtension {
    fn on_frame(&self, frame: Frame) {
        match frame {
            Frame::File(FileFrame::Invalidate { dir, name, now }) => {
                self.invalidate((&dir, &name), now)
            }
            Frame::File(FileFrame::PutFailed { path, errno }) => {
                // Rule 6: home ends the session; every later call fails.
                eprintln!(
                    "xcom: worker: home could not apply {}: {}; the session is lost",
                    String::from_utf8_lossy(&path),
                    std::io::Error::from_raw_os_error(errno)
                );
                self.shared.client.close();
            }
            Frame::File(file) => self.on_reply(file),
            other => eprintln!("xcom: worker: ignoring unexpected frame {other:?}"),
        }
    }

    fn spawn_gate(&self) -> Box<dyn FnOnce() + Send> {
        let ticket = self.invalidator.ticket();
        let invalidator = Arc::clone(&self.invalidator);
        Box::new(move || invalidator.wait(ticket))
    }

    fn on_spawned(&self, id: ProcId, pid: u32) {
        self.shared.client.writers.register(id, pid);
    }

    /// A put that fails has closed the session; the frame then fails too.
    fn before_frame(&self, id: ProcId) {
        let _ = self.shared.put_writer(id);
    }

    fn on_ended(&self, id: ProcId) -> FileStats {
        self.shared.client.writers.finish(id)
    }

    /// No reply can come any more: fail every waiting call, then unmount.
    fn on_stream_end(&self) {
        self.shared.client.close();
        drop(lock(&self.session).take());
    }
}

/// Puts pending files whose time or size is up, until the session ends.
fn start_sweep(shared: std::sync::Weak<Shared>) {
    std::thread::spawn(move || loop {
        std::thread::sleep(SWEEP_EVERY);
        let Some(shared) = shared.upgrade() else {
            return;
        };
        if shared.client.is_closed() {
            return;
        }
        let _ = shared.sweep();
    });
}

fn mount_config() -> Config {
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("xcomfs".into()),
        MountOption::Subtype("xcom".into()),
        MountOption::NoSuid,
        MountOption::NoDev,
        MountOption::NoAtime,
        MountOption::DefaultPermissions,
    ];
    config.acl = SessionACL::Owner;
    config.n_threads = Some(HANDLER_THREADS);
    config.clone_fd = true;
    config
}

/// Applies jobs through the session's notifier, never from a handler.
struct KernelCache(Notifier);

impl Apply for KernelCache {
    fn apply(&mut self, job: &Job) {
        // ENOENT means the kernel held nothing to drop.
        let _ = match job {
            Job::Entry { parent, name } => self
                .0
                .inval_entry(INodeNo(*parent), OsStr::from_bytes(name)),
            Job::Inode { ino } => self.0.inval_inode(INodeNo(*ino), 0, 0),
        };
    }
}
