//! Home's file service for one worker: answers reads on threads of their
//! own, applies the worker's writes in stream order (`apply`), and turns
//! inotify events into `Invalidate` frames that carry the name's new
//! attributes.
//!
//! Ordering (rule 4): a directory is watched before its listing is taken,
//! and the watch, the listing and its reply happen under the same lock the
//! drain takes. A `Stat` reply and every `Invalidate` are also stat'd and
//! sent under that lock. So an event either predates an answer, and the
//! answer shows it, or its `Invalidate` follows the answer on the stream.
//! The broker calls `drain_before_spawn` before each spawn frame, so a new
//! process sees every change made before it was asked for.
//!
//! Withholding: every reply about a path is the one a missing path would
//! get, as if each entry the worker is not shown did not exist. A request
//! the root's list can never serve is answered on the stream's thread,
//! before the filesystem can give another errno; the rest are checked once
//! home has looked. Either way the processes that may have asked are
//! tainted before the reply leaves (`taint`).

mod admit;
mod apply;
mod cleanup;
pub mod exports;
mod journal;
mod limits;
pub mod served;
pub mod session;
mod taint;
pub mod watch;

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, FileType, OFlags, Stat};

use crate::broker::scope::{RunId, THIS_RUN};
use crate::fs::nodes;
use crate::fs::wire::{
    Attr, Entry, FileFrame, Kind, Lease, Listing, Now, ReqId, Root, Validator, CHUNK,
};
use crate::protocol::Frame;
use crate::sink::FrameSink;

pub use self::admit::Admission;
use self::apply::Puts;
use self::exports::{ExportClass, Exports, Place};
use self::journal::Journal;
use self::limits::ReadPool;
pub use self::taint::Askers;
use self::taint::Taints;
use self::watch::{Change, Watcher};

/// Content whose ctime is this recent may be followed by a write that
/// leaves the validator unchanged on a coarse clock (one jiffy is 4 ms at
/// HZ=250). It is marked racy and kept for the session only.
const RACY_WINDOW: Duration = Duration::from_millis(20);

/// The background drain waits this long after the first event, so a burst
/// of writes becomes one invalidation. Correctness comes from the drain
/// before each spawn, not from this one.
const COALESCE: Duration = Duration::from_millis(100);

/// Switches that break the service on purpose, for the negative controls.
#[derive(Debug, Clone, Copy, Default)]
pub struct Faults {
    /// Never send `Invalidate`.
    pub no_invalidate: bool,
    /// Skip every drain: before each spawn and in the background. A
    /// background drain left running races the spawn and hides the fault.
    pub no_drain: bool,
    /// Grant no lease: every call is checked at home.
    pub no_lease: bool,
    /// Report times in whole seconds, as SFTP does.
    pub coarse_validator: bool,
}

/// Home could not apply a worker's write: the session is lost (rule 6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lost(pub String);

/// One request from the worker, and the processes that may have made it.
#[derive(Clone, Copy)]
struct Request<'a> {
    req: ReqId,
    path: &'a [u8],
    askers: &'a Askers,
}

/// Why home does not serve a read. The worker is told `ENOENT` for
/// `Withheld`, as for a missing path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// Home's own answer, which the worker may learn.
    Errno(i32),
    /// Home holds an entry here, or on the way here, that the worker is
    /// not shown.
    Withheld,
}

impl From<i32> for Refused {
    fn from(errno: i32) -> Self {
        Refused::Errno(errno)
    }
}

/// A path inside an export: the root, the path below it, and the path as
/// the worker names it.
#[derive(Clone, Copy)]
struct Spot<'a> {
    root: usize,
    rel: &'a [u8],
    path: &'a [u8],
}

pub struct FileService {
    /// The run whose roots these are. A worker is served only while a
    /// process of it is live there (`admit`).
    run: RunId,
    exports: Exports,
    watcher: Mutex<Watcher>,
    sink: FrameSink,
    faults: Faults,
    log: Option<Mutex<File>>,
    puts: Puts,
    reads: Arc<ReadPool>,
    journal: Mutex<Journal>,
    taints: Mutex<Taints>,
    /// Set when the worker is lost; held while a change is applied, so once
    /// `fence` returns no change of the worker's lands at home.
    fenced: Mutex<bool>,
}

/// The watcher held while home applies a worker's change, so the change's
/// own inotify events can be told apart from everyone else's.
struct Quiet<'a> {
    service: &'a FileService,
    watcher: MutexGuard<'a, Watcher>,
}

impl FileService {
    pub fn new(exports: Exports, sink: FrameSink) -> std::io::Result<Self> {
        Ok(FileService {
            run: THIS_RUN,
            exports,
            watcher: Mutex::new(Watcher::new()?),
            sink,
            faults: Faults::default(),
            log: None,
            puts: Puts::default(),
            reads: Arc::default(),
            journal: Mutex::default(),
            taints: Mutex::default(),
            fenced: Mutex::new(false),
        })
    }

    pub fn with_faults(mut self, faults: Faults) -> Self {
        self.faults = faults;
        self
    }

    /// Writes one line per request: op, microseconds at home, bytes, path.
    pub fn log_to(mut self, file: File) -> Self {
        self.log = Some(Mutex::new(file));
        self
    }

    /// Takes one file frame from the worker, on the thread that reads the
    /// stream. Reads run on threads of their own; writes are applied before
    /// this returns, so the frames that follow on the stream (the writer's
    /// output and exit) reach home after them (rule 1). A fenced worker's
    /// frames are dropped.
    pub fn accept(self: &Arc<Self>, frame: FileFrame) -> Result<(), Lost> {
        self.accept_asked(frame, Askers::new())
    }

    /// `accept`, for a frame that one of `askers` may have sent: the
    /// processes of the run live on the worker as the frame came off its
    /// stream. A read that home withholds taints them.
    pub fn accept_asked(self: &Arc<Self>, frame: FileFrame, askers: Askers) -> Result<(), Lost> {
        let fenced = self.lock_fence();
        if *fenced {
            return Ok(());
        }
        match frame {
            FileFrame::Dir { .. }
            | FileFrame::Get { .. }
            | FileFrame::Stat { .. }
            | FileFrame::Roots { .. } => {
                self.serve_read(frame, askers);
                Ok(())
            }
            FileFrame::Put { .. } | FileFrame::Chunk { .. } => self.receive_put(frame),
            other => {
                self.apply_change(other);
                Ok(())
            }
        }
    }

    /// Queues a read for the pool. Past the pool's bound, which `admit`
    /// refuses as a breach before it gets here, the worker is told `EAGAIN`.
    fn serve_read(self: &Arc<Self>, frame: FileFrame, askers: Askers) {
        if self.answer_unservable(&frame, &askers) {
            return;
        }
        let req = read_req(&frame);
        let service = Arc::clone(self);
        // Release and dist builds abort on a panic (`panic = "abort"`), which
        // ends the run and reruns its work at home through the loss path.
        // Where the panic unwinds, the worker still waits for an answer, so
        // it is told EIO.
        let job = Box::new(move || {
            let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                service.answer_read(&frame, &askers)
            }));
            if answered.is_err() {
                service.send_failed(req, libc::EIO);
            }
        });
        if let Err(not_taken) = self.reads.submit(job) {
            eprintln!("xcom: a read is not taken: {not_taken}");
            self.send_failed(req, libc::EAGAIN);
        }
    }

    fn answer_read(&self, frame: &FileFrame, askers: &Askers) {
        let started = Instant::now();
        let asked = |req, path| Request { req, path, askers };
        let (op, path, bytes) = match frame {
            FileFrame::Dir { req, path } => ("dir", path, self.serve_dir(asked(*req, path))),
            FileFrame::Get { req, path } => ("get", path, self.serve_get(asked(*req, path))),
            FileFrame::Stat { req, path } => ("stat", path, self.serve_stat(asked(*req, path))),
            FileFrame::Roots { req } => ("roots", &Vec::new(), self.serve_roots(*req)),
            other => unreachable!("not a read: {other:?}"),
        };
        self.log_request(path, (op, started.elapsed(), bytes));
    }

    /// Answers a read of a path that the root's list can never serve, at
    /// once and as missing, and taints the askers when home holds something
    /// there. Returns whether it answered.
    fn answer_unservable(&self, frame: &FileFrame, askers: &Askers) -> bool {
        let (op, req, path) = match frame {
            FileFrame::Dir { req, path } => ("dir", *req, path),
            FileFrame::Get { req, path } => ("get", *req, path),
            FileFrame::Stat { req, path } => ("stat", *req, path),
            _ => return false,
        };
        let Some(spot) = self.unservable(path) else {
            return false;
        };
        if self.holds(spot) {
            self.taint(askers, path);
        }
        self.send_failed(req, libc::ENOENT);
        self.log_request(path, (op, Duration::ZERO, 0));
        true
    }

    pub fn drain_before_spawn(&self) {
        // A broken stream ends the session; the spawn that follows fails too.
        if !self.faults.no_drain {
            let _ = self.drain();
        }
    }

    /// Drains in the background, so the queue cannot overflow between spawns.
    pub fn start_background_drain(self: &Arc<Self>) {
        if self.faults.no_drain {
            return;
        }
        let service = Arc::clone(self);
        let fd = self.lock_watcher().readiness();
        std::thread::spawn(move || loop {
            let mut fds = [rustix::event::PollFd::new(
                &*fd,
                rustix::event::PollFlags::IN,
            )];
            if rustix::event::poll(&mut fds, None).is_err() {
                continue;
            }
            std::thread::sleep(COALESCE);
            if service.drain().is_err() {
                return;
            }
        });
    }

    fn drain(&self) -> std::io::Result<()> {
        let mut watcher = self.lock_watcher();
        let changes = watcher.drain();
        self.send_changes(changes, &BTreeSet::new())
    }

    /// Sends an `Invalidate` with home's stat for each change, except the
    /// ones in `echo` (the worker made those itself) and put temporaries.
    /// Runs under the watcher lock.
    fn send_changes(
        &self,
        changes: BTreeSet<Change>,
        echo: &BTreeSet<Change>,
    ) -> std::io::Result<()> {
        if self.faults.no_invalidate {
            return Ok(());
        }
        let wanted = changes
            .into_iter()
            .filter(|c| !echo.contains(c) && !apply::is_put_temp(&c.1));
        let mut withheld = BTreeSet::new();
        for (dir, name) in wanted {
            match self.now_of(&dir, &name) {
                Some(now) => {
                    self.sink
                        .send(&Frame::File(FileFrame::Invalidate { dir, name, now }))?
                }
                None => {
                    withheld.insert(dir);
                }
            }
        }
        // A name the worker may not see is not sent. The directory is, so
        // the worker lists it again and asks about each name from then on.
        for dir in withheld {
            let (name, now) = (Vec::new(), Now::Unknown);
            self.sink
                .send(&Frame::File(FileFrame::Invalidate { dir, name, now }))?;
        }
        Ok(())
    }

    /// What `name` in `dir` is now. A whole directory is `Unknown`. `None`
    /// for a name the worker may not learn of: one it is not shown, and one
    /// gone that it could not have been shown, so a removal does not name a
    /// withheld file either.
    fn now_of(&self, dir: &[u8], name: &[u8]) -> Option<Now> {
        if name.is_empty() {
            return Some(Now::Unknown);
        }
        let path = nodes::join(dir, name);
        if !self.may_name(&path) {
            return None;
        }
        match self.stat_path(&path) {
            Ok(attr) => Some(Now::Is(attr)),
            Err(Refused::Withheld) => None,
            Err(Refused::Errno(libc::ENOENT)) => Some(Now::Gone),
            Err(Refused::Errno(_)) => Some(Now::Unknown),
        }
    }

    /// Whether the worker is shown the entry at `spot`, of this kind. A
    /// directory on the way to another export is, whatever its root lists.
    fn shown(&self, spot: Spot<'_>, kind: Kind) -> bool {
        let Some(served) = &self.exports.roots[spot.root].spec.served else {
            return true;
        };
        served.serves(spot.rel, kind) || (kind == Kind::Dir && self.exports.reaches_root(spot.path))
    }

    /// Whether an entry at `path`, of either kind, could be shown.
    fn may_show(&self, spot: Spot<'_>) -> bool {
        self.shown(spot, Kind::File) || self.shown(spot, Kind::Dir)
    }

    /// The spot of `path` when its root's list can serve nothing there.
    fn unservable<'a>(&self, path: &'a [u8]) -> Option<Spot<'a>> {
        let Ok(Place::Inside { root, rel }) = self.exports.locate(path) else {
            return None;
        };
        let spot = Spot { root, rel, path };
        (!self.may_show(spot)).then_some(spot)
    }

    /// Whether the worker may be told that `path` is gone: an entry there
    /// could be shown, and its name is not secret-shaped unless named.
    fn may_name(&self, path: &[u8]) -> bool {
        let Ok(Place::Inside { root, rel }) = self.exports.locate(path) else {
            return true;
        };
        let Some(served) = &self.exports.roots[root].spec.served else {
            return true;
        };
        served.may_name(rel) || self.exports.reaches_root(path)
    }

    /// Whether home holds anything at `spot`: any answer but `ENOENT`
    /// differs from a missing path's.
    fn holds(&self, spot: Spot<'_>) -> bool {
        let flags = OFlags::PATH | OFlags::NOFOLLOW;
        let found = self.exports.open_beneath((spot.root, spot.rel), flags);
        !matches!(found, Err(libc::ENOENT))
    }

    /// Why opening `spot` failed with `errno`, as the worker may learn it.
    fn refused(&self, spot: Spot<'_>, errno: i32) -> Refused {
        match errno != libc::ENOENT && self.hides(spot) {
            true => Refused::Withheld,
            false => Refused::Errno(errno),
        }
    }

    /// Whether the first entry on the way to `spot` that is not a
    /// directory, or `spot` itself when every entry is one, is withheld. An
    /// open that fails with `ENOTDIR`, `ELOOP` or `EACCES` would otherwise
    /// say that a withheld entry exists.
    fn hides(&self, spot: Spot<'_>) -> bool {
        if self.exports.roots[spot.root].spec.served.is_none() {
            return false;
        }
        let slashes = spot.rel.iter().enumerate().filter(|(_, b)| **b == b'/');
        let ends = slashes.map(|(at, _)| at).chain([spot.rel.len()]);
        for end in ends {
            let rel = &spot.rel[..end];
            let flags = OFlags::PATH | OFlags::NOFOLLOW;
            let Ok(fd) = self.exports.open_beneath((spot.root, rel), flags) else {
                return false;
            };
            let Ok(stat) = rustix::fs::fstat(&fd) else {
                return false;
            };
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                let path = &spot.path[..spot.path.len() - (spot.rel.len() - end)];
                return !self.shown(
                    Spot {
                        root: spot.root,
                        rel,
                        path,
                    },
                    Kind::File,
                );
            }
        }
        !self.shown(spot, Kind::Dir)
    }

    /// The errno the worker is told for `refused`. A withheld path taints
    /// the askers first, and is told `ENOENT`.
    fn told(&self, request: Request<'_>, refused: Refused) -> i32 {
        match refused {
            Refused::Errno(errno) => errno,
            Refused::Withheld => {
                self.taint(request.askers, request.path);
                libc::ENOENT
            }
        }
    }

    /// Opens `spot`; an entry on the way that the worker is not shown
    /// fails as `Withheld`, whatever home's errno.
    fn open_shown(&self, spot: Spot<'_>, flags: OFlags) -> Result<OwnedFd, Refused> {
        let opened = self.exports.open_beneath((spot.root, spot.rel), flags);
        opened.map_err(|errno| self.refused(spot, errno))
    }

    /// Takes the watcher and sends every change queued so far, so only the
    /// caller's own change is left to tell apart.
    fn quiet(&self) -> std::io::Result<Quiet<'_>> {
        let mut watcher = self.lock_watcher();
        let changes = watcher.drain();
        self.send_changes(changes, &BTreeSet::new())?;
        Ok(Quiet {
            service: self,
            watcher,
        })
    }

    /// Replies with a listing; returns 0, the content bytes it sent.
    fn serve_dir(&self, request: Request<'_>) -> u64 {
        let reply = match self.exports.locate(request.path) {
            Ok(Place::Inside { root, rel }) => {
                let path = request.path;
                self.list_inside(request, Spot { root, rel, path });
                return 0;
            }
            Ok(Place::Above { children }) => Ok(self.list_above(request.path, children)),
            Ok(Place::Outside) => Err(libc::ENOENT),
            Err(errno) => Err(errno),
        };
        self.reply_listing(request.req, reply);
        0
    }

    fn list_inside(&self, request: Request<'_>, spot: Spot<'_>) {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY;
        let opened =
            self.open_shown(spot, flags)
                .and_then(|dir| match self.shown(spot, Kind::Dir) {
                    true => Ok(dir),
                    false => Err(Refused::Withheld),
                });
        let dir = match opened {
            Ok(dir) => dir,
            Err(refused) => {
                let errno = self.told(request, refused);
                return self.reply_listing(request.req, Err(errno));
            }
        };
        let listing = |lease| self.read_listing_where(&dir, lease, |n, k| self.lists(spot, n, k));
        if let Some(lease) = self.unwatched_lease(spot.root) {
            return self.reply_listing(request.req, listing(lease));
        }
        // Watch, list and reply under the lock the drain takes (module comment).
        let mut watcher = self.lock_watcher();
        let lease = match watcher.watch(dir.as_fd(), request.path) {
            Ok(()) => Lease::Watched,
            // Out of watches, or a filesystem inotify cannot see: correct
            // and slow, every call checked here.
            Err(_) => Lease::None,
        };
        self.reply_listing(request.req, listing(lease));
    }

    /// Whether the listing of the directory at `dir` shows `name`.
    fn lists(&self, dir: Spot<'_>, name: &[u8], kind: Kind) -> bool {
        let rel = match dir.rel.is_empty() {
            true => name.to_vec(),
            false => [dir.rel, b"/", name].concat(),
        };
        let path = nodes::join(dir.path, name);
        self.shown(
            Spot {
                root: dir.root,
                rel: &rel,
                path: &path,
            },
            kind,
        )
    }

    /// The lease for a directory that is not watched, if it is not.
    fn unwatched_lease(&self, root: usize) -> Option<Lease> {
        if self.exports.roots[root].spec.class == ExportClass::Static {
            return Some(Lease::Static);
        }
        self.faults.no_lease.then_some(Lease::None)
    }

    fn read_listing(&self, dir: &OwnedFd, lease: Lease) -> Result<Listing, i32> {
        self.read_listing_where(dir, lease, |_, _| true)
    }

    /// The listing less the entries `shown` refuses. A listing that leaves
    /// one out has no lease: the worker then asks home about each name, so
    /// home sees a request for a withheld one and taints its askers.
    fn read_listing_where(
        &self,
        dir: &OwnedFd,
        lease: Lease,
        shown: impl Fn(&[u8], Kind) -> bool,
    ) -> Result<Listing, i32> {
        let mut entries = Vec::new();
        let mut left_out = false;
        let names = rustix::fs::Dir::read_from(dir).map_err(|e| e.raw_os_error())?;
        for entry in names {
            let entry = entry.map_err(|e| e.raw_os_error())?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." || apply::is_put_temp(name) {
                continue;
            }
            // A name removed since the read, a symlink or a special file is
            // left out (rule 7).
            let stat = rustix::fs::statat(dir, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW);
            if let Some(attr) = stat.ok().and_then(|s| self.attr_of(&s)) {
                match shown(name, attr.kind) {
                    true => entries.push(Entry {
                        name: name.to_vec(),
                        attr,
                    }),
                    false => left_out = true,
                }
            }
        }
        let lease = if left_out { Lease::None } else { lease };
        Ok(Listing { lease, entries })
    }

    fn list_above(&self, path: &[u8], children: Vec<Vec<u8>>) -> Listing {
        let entries = children.into_iter().map(|name| {
            let child = nodes::join(path, &name);
            let attr = self.root_attr(&child).unwrap_or_else(nodes::synthetic_dir);
            Entry { name, attr }
        });
        Listing {
            lease: Lease::Static,
            entries: entries.collect(),
        }
    }

    /// The attributes of an export root, if `path` is one.
    fn root_attr(&self, path: &[u8]) -> Option<Attr> {
        let root = self.exports.roots.iter().position(|r| r.path == path)?;
        let dir = self
            .exports
            .open_beneath((root, b""), OFlags::RDONLY | OFlags::DIRECTORY);
        let stat = rustix::fs::fstat(dir.ok()?).ok()?;
        self.attr_of(&stat)
    }

    fn send_failed(&self, req: ReqId, errno: i32) {
        let _ = self
            .sink
            .send(&Frame::File(FileFrame::Failed { req, errno }));
    }

    fn reply_listing(&self, req: ReqId, listing: Result<Listing, i32>) {
        let frame = match listing {
            Ok(listing) => FileFrame::Listing { req, listing },
            Err(errno) => FileFrame::Failed { req, errno },
        };
        let _ = self.sink.send(&Frame::File(frame));
    }

    /// Home's attributes for `path`; ENOENT for a symlink or special file,
    /// which xcomfs does not show (rule 7).
    fn stat_path(&self, path: &[u8]) -> Result<Attr, Refused> {
        match self.exports.locate(path)? {
            Place::Inside { root, rel } => {
                let spot = Spot { root, rel, path };
                let fd = self.open_shown(spot, OFlags::PATH | OFlags::NOFOLLOW)?;
                let stat = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
                let attr = self.attr_of(&stat).ok_or(libc::ENOENT)?;
                match self.shown(spot, attr.kind) {
                    true => Ok(attr),
                    false => Err(Refused::Withheld),
                }
            }
            Place::Above { .. } => Ok(self.root_attr(path).unwrap_or_else(nodes::synthetic_dir)),
            Place::Outside => Err(libc::ENOENT.into()),
        }
    }

    /// Replies with one name's attributes, under the drain's lock (module
    /// comment); returns 0.
    fn serve_stat(&self, request: Request<'_>) -> u64 {
        let _watcher = self.lock_watcher();
        let req = request.req;
        let frame = match self.stat_path(request.path) {
            Ok(attr) => FileFrame::Attrs {
                req,
                attr,
                lease: Lease::None,
            },
            Err(refused) => FileFrame::Failed {
                req,
                errno: self.told(request, refused),
            },
        };
        let _ = self.sink.send(&Frame::File(frame));
        0
    }

    fn serve_roots(&self, req: ReqId) -> u64 {
        let roots = self.exports.roots.iter().map(|r| Root {
            path: r.path.clone(),
            writable: r.spec.class == ExportClass::Writable,
        });
        let roots = roots.collect();
        let _ = self
            .sink
            .send(&Frame::File(FileFrame::RootList { req, roots }));
        0
    }

    /// Sends the content; returns the bytes sent.
    fn serve_get(&self, request: Request<'_>) -> u64 {
        match self.send_content(request) {
            Ok(sent) => sent,
            Err(refused) => {
                let req = request.req;
                let errno = self.told(request, refused);
                let _ = self
                    .sink
                    .send(&Frame::File(FileFrame::Failed { req, errno }));
                0
            }
        }
    }

    fn send_content(&self, Request { req, path, .. }: Request<'_>) -> Result<u64, Refused> {
        let spot = match self.exports.locate(path)? {
            Place::Inside { root, rel } => Spot { root, rel, path },
            Place::Above { .. } => return Err(libc::EISDIR.into()),
            Place::Outside => return Err(libc::ENOENT.into()),
        };
        let fd = self.open_shown(spot, OFlags::RDONLY)?;
        let before = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
        let attr = self.attr_of(&before).ok_or(libc::EINVAL)?;
        if !self.shown(spot, attr.kind) {
            return Err(Refused::Withheld);
        }
        if attr.kind == Kind::Dir {
            return Err(libc::EISDIR.into());
        }
        let racy = is_racy(attr.validator.ctime_ns, now_ns());
        self.send_file(FileFrame::Content { req, attr, racy })?;
        let sent = self.send_chunks(req, File::from(fd.try_clone().map_err(io_errno)?))?;
        let after = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
        // Changed while it was read: the worker drops what it got and asks again.
        if sent != attr.validator.size || self.attr_of(&after) != Some(attr) {
            return Err(libc::EAGAIN.into());
        }
        Ok(sent)
    }

    fn send_chunks(&self, req: ReqId, mut file: File) -> Result<u64, i32> {
        let mut buf = vec![0u8; CHUNK];
        let mut sent = 0u64;
        loop {
            let n = match file.read(&mut buf) {
                Ok(0) => return Ok(sent),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(io_errno(e)),
            };
            let bytes = buf[..n].to_vec();
            self.send_file(FileFrame::Chunk { req, bytes })?;
            sent += n as u64;
        }
    }

    fn send_file(&self, frame: FileFrame) -> Result<(), i32> {
        self.sink.send(&Frame::File(frame)).map_err(io_errno)
    }

    fn attr_of(&self, stat: &Stat) -> Option<Attr> {
        let attr = attr_of(stat)?;
        Some(if self.faults.coarse_validator {
            coarse(attr)
        } else {
            attr
        })
    }

    fn log_request(&self, path: &[u8], (op, took, bytes): (&str, Duration, u64)) {
        let Some(log) = &self.log else { return };
        let line = format!(
            "{op}\t{}\t{bytes}\t{}\n",
            took.as_micros(),
            String::from_utf8_lossy(path)
        );
        let mut log = log.lock().unwrap_or_else(|p| p.into_inner());
        let _ = log.write_all(line.as_bytes());
    }

    fn lock_watcher(&self) -> MutexGuard<'_, Watcher> {
        self.watcher.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_journal(&self) -> MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn lock_fence(&self) -> MutexGuard<'_, bool> {
        self.fenced.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Quiet<'_> {
    /// Sends the changes queued since `quiet`, except the caller's echo.
    fn settle(&mut self, echo: &BTreeSet<Change>) -> std::io::Result<()> {
        let changes = self.watcher.drain();
        self.service.send_changes(changes, echo)
    }
}

/// The request id of a read.
fn read_req(frame: &FileFrame) -> ReqId {
    match frame {
        FileFrame::Dir { req, .. }
        | FileFrame::Get { req, .. }
        | FileFrame::Stat { req, .. }
        | FileFrame::Roots { req } => *req,
        other => unreachable!("not a read: {other:?}"),
    }
}

/// A request no live process could have made.
#[cfg(test)]
fn request(req: ReqId, path: &[u8]) -> Request<'_> {
    static NONE: Askers = Askers::new();
    Request {
        req,
        path,
        askers: &NONE,
    }
}

/// Attributes of a regular file or directory; `None` for anything else.
/// Permission bits only: setuid, setgid and sticky are masked (rule 7).
pub fn attr_of(stat: &Stat) -> Option<Attr> {
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => Kind::File,
        FileType::Directory => Kind::Dir,
        _ => return None,
    };
    Some(Attr {
        kind,
        mode: stat.st_mode & 0o777,
        nlink: stat.st_nlink as u32,
        validator: Validator {
            ino: stat.st_ino,
            size: stat.st_size as u64,
            mtime_ns: stat.st_mtime * 1_000_000_000 + stat.st_mtime_nsec as i64,
            ctime_ns: stat.st_ctime * 1_000_000_000 + stat.st_ctime_nsec as i64,
        },
    })
}

/// The validator an SFTP server could give: whole seconds.
pub fn coarse(mut attr: Attr) -> Attr {
    let v = &mut attr.validator;
    v.mtime_ns -= v.mtime_ns.rem_euclid(1_000_000_000);
    v.ctime_ns -= v.ctime_ns.rem_euclid(1_000_000_000);
    attr
}

pub fn is_racy(ctime_ns: i64, now_ns: i64) -> bool {
    now_ns - ctime_ns < RACY_WINDOW.as_nanos() as i64
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn io_errno(e: std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::broker::roots;
    use crate::private_dir::PrivateDir;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    /// A stream the test reads back.
    #[derive(Clone, Default)]
    pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        /// The bytes on the stream since the last take, as the worker reads them.
        pub(crate) fn take_bytes(&self) -> Vec<u8> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }

        pub(crate) fn take(&self) -> Vec<FileFrame> {
            let bytes = std::mem::take(&mut *self.0.lock().unwrap());
            let mut reader = bytes.as_slice();
            let frames = std::iter::from_fn(|| crate::protocol::read_frame(&mut reader).unwrap());
            frames
                .map(|f| match f {
                    Frame::File(file) => file,
                    other => panic!("not a file frame: {other:?}"),
                })
                .collect()
        }
    }

    pub(crate) fn bytes(path: &Path) -> Vec<u8> {
        path.as_os_str().as_bytes().to_vec()
    }

    pub(crate) fn service_for(specs: &[&str]) -> (Arc<FileService>, Captured) {
        let specs: Vec<_> = specs
            .iter()
            .map(|s| exports::ExportSpec::parse(s).unwrap())
            .collect();
        let exports = Exports::open(&specs).unwrap();
        let captured = Captured::default();
        let sink = FrameSink::new(captured.clone());
        (Arc::new(FileService::new(exports, sink).unwrap()), captured)
    }

    /// An export holding `f`, a symlink out of it, a symlink within it, and
    /// a symlinked directory.
    fn export_with_links(dir: &Path) -> (Arc<FileService>, Captured) {
        let root = dir.join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("f"), b"inside").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("escape")).unwrap();
        std::os::unix::fs::symlink("f", root.join("inside")).unwrap();
        std::os::unix::fs::symlink("/etc", root.join("etc")).unwrap();
        service_for(&[root.to_str().unwrap()])
    }

    #[test]
    fn symlinks_are_left_out_of_listings_and_never_followed() {
        let dir = PrivateDir::create("files-test").unwrap();
        let (service, captured) = export_with_links(dir.path());
        let root = bytes(&dir.path().join("root"));
        service.serve_dir(request(1, &root));
        let names: Vec<Vec<u8>> = match &captured.take()[..] {
            [FileFrame::Listing { listing, .. }] => {
                assert_eq!(listing.lease, Lease::Watched);
                listing.entries.iter().map(|e| e.name.clone()).collect()
            }
            other => panic!("expected one listing, got {other:?}"),
        };
        assert_eq!(names, [b"f".to_vec()]);
        for link in ["escape", "inside", "etc/passwd", "etc"] {
            let path = nodes::join(&root, link.as_bytes());
            service.serve_get(request(2, &path));
            let failed = FileFrame::Failed {
                req: 2,
                errno: libc::ELOOP,
            };
            assert_eq!(captured.take(), [failed], "{link}");
        }
    }

    #[test]
    fn a_change_after_the_listing_is_invalidated_with_its_attributes() {
        let dir = PrivateDir::create("files-test").unwrap();
        let (service, captured) = export_with_links(dir.path());
        let root = bytes(&dir.path().join("root"));
        service.serve_dir(request(1, &root));
        captured.take();
        std::fs::write(dir.path().join("root/f"), b"change").unwrap();
        service.drain_before_spawn();
        let stat = std::fs::metadata(dir.path().join("root/f")).unwrap();
        let invalidates: Vec<_> = captured
            .take()
            .into_iter()
            .filter_map(|f| match f {
                FileFrame::Invalidate { dir, name, now } if name == b"f" => Some((dir, now)),
                _ => None,
            })
            .collect();
        assert!(!invalidates.is_empty());
        for (dir, now) in invalidates {
            assert_eq!(dir, root);
            assert!(
                matches!(now, Now::Is(a) if a.validator.size == 6 && a.validator.ino == {
                    use std::os::unix::fs::MetadataExt;
                    stat.ino()
                })
            );
        }
    }

    #[test]
    fn a_stat_names_one_entry_and_hides_links() {
        let dir = PrivateDir::create("files-test").unwrap();
        let (service, captured) = export_with_links(dir.path());
        let root = dir.path().join("root");
        service.serve_stat(request(4, &bytes(&root.join("f"))));
        service.serve_stat(request(5, &bytes(&root.join("inside"))));
        service.serve_stat(request(6, &bytes(&root.join("none"))));
        match &captured.take()[..] {
            [FileFrame::Attrs { req: 4, attr, .. }, FileFrame::Failed {
                req: 5,
                errno: libc::ENOENT,
            }, FileFrame::Failed {
                req: 6,
                errno: libc::ENOENT,
            }] => assert_eq!(attr.validator.size, 6),
            other => panic!("unexpected replies {other:?}"),
        }
    }

    #[test]
    fn content_comes_whole_after_its_validator() {
        let dir = PrivateDir::create("files-test").unwrap();
        let (service, captured) = export_with_links(dir.path());
        let f = bytes(&dir.path().join("root/f"));
        assert_eq!(service.serve_get(request(3, &f)), 6);
        match &captured.take()[..] {
            [FileFrame::Content { attr, .. }, FileFrame::Chunk { bytes, .. }] => {
                assert_eq!(attr.validator.size, 6);
                assert_eq!(bytes, b"inside");
            }
            other => panic!("expected content and one chunk, got {other:?}"),
        }
    }

    #[test]
    fn content_written_moments_ago_is_racy() {
        let ctime = 1_000_000_000_000;
        assert!(is_racy(ctime, ctime + 5_000_000));
        assert!(!is_racy(ctime, ctime + 50_000_000));
    }

    #[test]
    fn a_coarse_validator_cannot_tell_writes_in_one_second_apart() {
        let stat_at = |ns: i64| Validator {
            ino: 1,
            size: 8,
            mtime_ns: ns,
            ctime_ns: ns,
        };
        let attr = |v| Attr {
            kind: Kind::File,
            mode: 0o644,
            nlink: 1,
            validator: v,
        };
        let (a, b) = (attr(stat_at(5_100_000_000)), attr(stat_at(5_900_000_000)));
        assert_ne!(a, b);
        assert_eq!(coarse(a), coarse(b));
    }

    /// A service, the replies it gave, and the root its questions are
    /// about.
    struct Probe {
        service: Arc<FileService>,
        captured: Captured,
        root: PathBuf,
    }

    impl Probe {
        /// A service over `specs`, asked about paths below `root`.
        fn over(root: &Path, specs: &[exports::ExportSpec]) -> Probe {
            let captured = Captured::default();
            let sink = FrameSink::new(captured.clone());
            let exports = Exports::open(specs).unwrap();
            Probe {
                service: Arc::new(FileService::new(exports, sink).unwrap()),
                captured,
                root: root.to_path_buf(),
            }
        }

        /// One read-only export at `root` serving `served`.
        fn serving(root: &Path, served: served::Served) -> Probe {
            let spec = exports::ExportSpec {
                path: root.to_path_buf(),
                class: ExportClass::ReadOnly,
                served: Some(Arc::new(served)),
            };
            Probe::over(root, &[spec])
        }

        /// The service a run with `policy` gives for the repository at
        /// `repo`.
        fn of_run(repo: &Path, policy: &roots::ExportPolicy) -> Probe {
            let inputs = roots::RootInputs {
                cwd: repo.to_path_buf(),
                home: Some("/nobody".into()),
                git_top: Some(repo.to_path_buf()),
                cargo_home: None,
                target_dir: None,
                build_dir: None,
                git_files: Some(roots::served_in(repo, policy)),
                path_deps: Vec::new(),
                named: policy.files.clone(),
            };
            let plan = roots::plan(&inputs, &crate::eligibility::HostFilesystem);
            Probe::over(repo, &plan.specs)
        }

        fn path(&self, rel: &str) -> Vec<u8> {
            match rel.is_empty() {
                true => bytes(&self.root),
                false => bytes(&self.root.join(rel)),
            }
        }

        /// The lease and the names a listing of `rel` holds.
        fn listing(&self, rel: &str) -> (Lease, Vec<String>) {
            self.service.serve_dir(request(1, &self.path(rel)));
            match &self.captured.take()[..] {
                [FileFrame::Listing { listing, .. }] => {
                    let name = |e: &Entry| String::from_utf8_lossy(&e.name).into_owned();
                    let mut names: Vec<String> = listing.entries.iter().map(name).collect();
                    names.sort();
                    (listing.lease, names)
                }
                other => panic!("expected one listing, got {other:?}"),
            }
        }

        fn failure(&self) -> Option<i32> {
            match &self.captured.take()[..] {
                [FileFrame::Failed { errno, .. }] => Some(*errno),
                _ => None,
            }
        }

        /// The errno a listing of `rel` fails with.
        fn list_failure(&self, rel: &str) -> Option<i32> {
            self.service.serve_dir(request(1, &self.path(rel)));
            self.failure()
        }

        /// The errno that a stat and a get of `rel` both fail with; `None`
        /// when they are served.
        fn refusal(&self, rel: &str) -> Option<i32> {
            let path = self.path(rel);
            self.service.serve_stat(request(1, &path));
            let stat = self.failure();
            self.service.serve_get(request(2, &path));
            let get = self.failure();
            assert_eq!(stat, get, "{rel}: stat and get differ");
            stat
        }
    }

    #[test]
    fn the_git_directory_is_neither_listed_nor_readable() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), b"[core]").unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let listed = served::Served::of_files([b"a.txt".to_vec()]);
        for served in [listed, served::Served::everything()] {
            let home = Probe::serving(&root, served);
            assert_eq!(home.listing("").1, ["a.txt"]);
            assert_eq!(home.list_failure(".git"), Some(libc::ENOENT));
            assert_eq!(home.refusal(".git"), Some(libc::ENOENT));
            assert_eq!(home.refusal(".git/config"), Some(libc::ENOENT));
        }
    }

    #[test]
    fn an_unlisted_file_is_hidden_from_listings_and_refused() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("untracked.txt"), b"u").unwrap();
        let home = Probe::serving(&root, served::Served::of_files([b"a.txt".to_vec()]));
        // No lease: the worker must ask home about each name, or a process
        // that looks up the withheld one would go on untainted.
        assert_eq!(home.listing(""), (Lease::None, vec!["a.txt".to_string()]));
        assert_eq!(home.refusal("untracked.txt"), Some(libc::ENOENT));
        assert_eq!(home.refusal("missing.txt"), Some(libc::ENOENT));
        assert_eq!(home.refusal("a.txt"), None);
    }

    #[test]
    fn a_directory_with_nothing_left_out_keeps_its_watch() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let home = Probe::serving(&root, served::Served::of_files([b"a.txt".to_vec()]));
        assert_eq!(
            home.listing(""),
            (Lease::Watched, vec!["a.txt".to_string()])
        );
    }

    #[test]
    fn a_secret_shaped_file_is_refused_unless_it_is_named() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=1").unwrap();
        let listed = || served::Served::of_files([b".env".to_vec()]);
        let home = Probe::serving(&root, listed());
        assert_eq!(home.refusal(".env"), Some(libc::ENOENT));
        let mut named = listed();
        named.name(b".env".to_vec());
        assert_eq!(Probe::serving(&root, named).refusal(".env"), None);
    }

    #[test]
    fn an_export_nested_in_a_root_stays_in_its_listing() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join("ignored/deep/target")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let project = exports::ExportSpec {
            path: root.clone(),
            class: ExportClass::ReadOnly,
            served: Some(Arc::new(served::Served::of_files([b"a.txt".to_vec()]))),
        };
        let writable = |rel: &str| exports::ExportSpec {
            path: root.join(rel),
            class: ExportClass::Writable,
            served: None,
        };
        let specs = [project, writable("target"), writable("ignored/deep/target")];
        let home = Probe::over(&root, &specs);
        assert_eq!(home.listing("").1, ["a.txt", "ignored", "target"]);
        // A directory that only leads to another export lists just that.
        assert_eq!(home.listing("ignored").1, ["deep"]);
    }

    #[test]
    fn a_new_unlisted_file_revokes_its_directory_without_naming_it() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), b"l").unwrap();
        let home = Probe::serving(&root, served::Served::of_files([b"src/lib.rs".to_vec()]));
        assert_eq!(home.listing("src").0, Lease::Watched);
        std::fs::write(root.join("src/untracked.rs"), b"u").unwrap();
        std::fs::write(root.join("src/lib.rs"), b"changed").unwrap();
        home.service.drain_before_spawn();
        let frames = home.captured.take();
        let named = |want: &[u8]| {
            let is =
                |f: &FileFrame| matches!(f, FileFrame::Invalidate { name, .. } if name == want);
            frames.iter().any(is)
        };
        assert!(named(b"lib.rs"), "{frames:?}");
        assert!(!named(b"untracked.rs"), "{frames:?}");
        let whole = FileFrame::Invalidate {
            dir: home.path("src"),
            name: Vec::new(),
            now: Now::Unknown,
        };
        assert!(frames.contains(&whole), "{frames:?}");
    }

    #[test]
    fn a_removed_withheld_file_is_not_named() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), b"l").unwrap();
        std::fs::write(root.join("src/untracked.rs"), b"u").unwrap();
        std::fs::write(root.join("src/.env"), b"TOKEN=1").unwrap();
        let listed = served::Served::of_files([b"src/lib.rs".to_vec(), b"src/.env".to_vec()]);
        for served in [listed, served::Served::everything()] {
            let home = Probe::serving(&root, served);
            home.listing("src");
            std::fs::remove_file(root.join("src/.env")).unwrap();
            std::fs::remove_file(root.join("src/untracked.rs")).ok();
            home.service.drain_before_spawn();
            let frames = home.captured.take();
            let names = |f: &FileFrame| match f {
                FileFrame::Invalidate { name, .. } => {
                    [&b".env"[..], b"untracked.rs"].contains(&&name[..])
                }
                _ => false,
            };
            assert!(!frames.iter().any(names), "{frames:?}");
            std::fs::write(root.join("src/.env"), b"TOKEN=1").unwrap();
        }
    }

    /// Waits until the stream holds a reply, as a read may be answered on
    /// a thread of its own.
    fn reply_on(captured: &Captured) -> Vec<FileFrame> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while captured.0.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        captured.take()
    }

    fn get(req: ReqId, path: Vec<u8>) -> FileFrame {
        FileFrame::Get { req, path }
    }

    #[test]
    fn a_withheld_read_taints_every_asker_and_a_missing_one_none() {
        let (_dir, repo) = fixture_repository();
        let home = Probe::of_run(&repo, &roots::ExportPolicy::default());
        let both = Askers::from([1, 2]);
        home.service
            .accept_asked(get(1, home.path("new.txt")), both)
            .unwrap();
        let failed = FileFrame::Failed {
            req: 1,
            errno: libc::ENOENT,
        };
        assert_eq!(reply_on(&home.captured), std::slice::from_ref(&failed));
        let asked = vec![String::from_utf8(home.path("new.txt")).unwrap()];
        assert_eq!(home.service.take_taint(1), Some(asked.clone()));
        assert_eq!(home.service.take_taint(2), Some(asked));
        assert!(!home.service.is_tainted(1), "a taint is taken once");
        let third = Askers::from([3]);
        home.service
            .accept_asked(get(1, home.path("absent.txt")), third)
            .unwrap();
        assert_eq!(reply_on(&home.captured), [failed]);
        assert!(!home.service.is_tainted(3), "a missing path taints nobody");
    }

    #[test]
    fn a_withheld_file_found_only_by_looking_taints_its_askers() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=1").unwrap();
        let home = Probe::serving(&root, served::Served::everything());
        let path = home.path(".env");
        home.service
            .accept_asked(get(4, path), Askers::from([7]))
            .unwrap();
        let failed = FileFrame::Failed {
            req: 4,
            errno: libc::ENOENT,
        };
        assert_eq!(reply_on(&home.captured), [failed]);
        assert!(home.service.is_tainted(7));
    }

    fn fixture_repository() -> (PrivateDir, PathBuf) {
        let dir = PrivateDir::create("files-test").unwrap();
        let repo = dir.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        crate::broker::gitfiles::fixture::repository(&repo);
        (dir, repo)
    }

    #[test]
    fn a_run_serves_tracked_files_and_hides_untracked_ignored_and_secret_ones() {
        let (_dir, repo) = fixture_repository();
        let home = Probe::of_run(&repo, &roots::ExportPolicy::default());
        assert_eq!(home.listing("").1, [".gitignore", "a.txt", "sub"]);
        for hidden in [
            "new.txt",
            "skip.log",
            "out/x",
            ".env",
            "key.pem",
            ".git/config",
        ] {
            assert_eq!(home.refusal(hidden), Some(libc::ENOENT), "{hidden}");
        }
        for shown in ["a.txt", "sub/b.txt"] {
            assert_eq!(home.refusal(shown), None, "{shown}");
        }
    }

    #[test]
    fn export_untracked_adds_untracked_files_but_not_ignored_or_secret_ones() {
        let (_dir, repo) = fixture_repository();
        let policy = roots::ExportPolicy {
            untracked: true,
            files: Vec::new(),
        };
        let home = Probe::of_run(&repo, &policy);
        assert_eq!(
            home.listing("").1,
            [".gitignore", "a.txt", "new.txt", "sub"]
        );
        for hidden in ["skip.log", ".env", "key.pem"] {
            assert_eq!(home.refusal(hidden), Some(libc::ENOENT), "{hidden}");
        }
    }

    #[test]
    fn a_named_file_is_served_even_when_secret_shaped_or_ignored() {
        let (_dir, repo) = fixture_repository();
        let policy = roots::ExportPolicy {
            untracked: true,
            files: vec![repo.join(".env"), repo.join("skip.log")],
        };
        let home = Probe::of_run(&repo, &policy);
        assert_eq!(home.refusal(".env"), None);
        assert_eq!(home.refusal("skip.log"), None);
        assert_eq!(home.refusal("key.pem"), Some(libc::ENOENT));
    }

    #[test]
    fn a_path_dependency_outside_the_top_level_is_served() {
        let (dir, repo) = fixture_repository();
        let dep = dir.path().canonicalize().unwrap().join("dep");
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(dep.join("src/lib.rs"), b"pub fn f() {}").unwrap();
        std::fs::write(dep.join(".env"), b"TOKEN=1").unwrap();
        let inputs = roots::RootInputs {
            cwd: repo.clone(),
            home: Some("/nobody".into()),
            git_top: Some(repo.clone()),
            cargo_home: None,
            target_dir: None,
            build_dir: None,
            git_files: Some(roots::served_in(&repo, &roots::ExportPolicy::default())),
            path_deps: vec![roots::PathDep {
                dir: dep.clone(),
                files: served::Served::everything(),
            }],
            named: Vec::new(),
        };
        let plan = roots::plan(&inputs, &crate::eligibility::HostFilesystem);
        let home = Probe::over(&dep, &plan.specs);
        assert_eq!(home.refusal("src/lib.rs"), None);
        assert_eq!(home.refusal(".env"), Some(libc::ENOENT));
    }

    impl Probe {
        /// The bytes home sends for a stat, a get and a listing of `rel`,
        /// each asked as request 1: all a worker can compare.
        fn replies(&self, rel: &str) -> [Vec<u8>; 3] {
            let path = self.path(rel);
            self.service.serve_stat(request(1, &path));
            let stat = self.captured.take_bytes();
            self.service.serve_get(request(1, &path));
            let get = self.captured.take_bytes();
            self.service.serve_dir(request(1, &path));
            [stat, get, self.captured.take_bytes()]
        }

        /// Fails for each withheld name whose replies differ from those
        /// of a name that does not exist.
        fn assert_withheld_looks_missing(&self, withheld: &[&str]) {
            let missing = self.replies("no-such-name");
            for rel in withheld {
                let found = self.root.join(rel).symlink_metadata();
                let gone = found.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                assert!(!gone, "{rel}: home holds nothing there");
                assert_eq!(self.replies(rel), missing, "{rel}");
            }
        }
    }

    #[test]
    fn a_withheld_name_and_a_missing_one_get_byte_identical_replies() {
        let (_dir, repo) = fixture_repository();
        std::fs::create_dir(repo.join("notes")).unwrap();
        std::fs::write(repo.join("notes/n.txt"), b"n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", repo.join("link")).unwrap();
        let home = Probe::of_run(&repo, &roots::ExportPolicy::default());
        home.assert_withheld_looks_missing(&[
            "new.txt",
            "skip.log",
            "out",
            "out/x",
            ".env",
            "key.pem",
            ".git",
            ".git/config",
            "notes",
            "notes/n.txt",
            "link",
        ]);
    }

    #[test]
    fn a_secret_shaped_name_in_a_root_outside_git_looks_missing() {
        let dir = PrivateDir::create("files-test").unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=1").unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("id_rsa")).unwrap();
        let home = Probe::serving(&root, served::Served::everything());
        home.assert_withheld_looks_missing(&[".env", ".env/below", "id_rsa", ".git"]);
    }
}
