//! Applies a worker's changes to home's tree, in stream order on the thread
//! that reads the stream (rule 1). Every path is resolved beneath its
//! root's descriptor with no symlink followed, and the last component is
//! acted on through its parent's descriptor (rule 7). Only writable exports
//! take changes; an export root itself cannot be removed or replaced, and
//! neither can a directory that holds another export of a narrower class.
//!
//! A change's own inotify events are not sent back to the worker that made
//! it: the worker already knows, and an `Invalidate` would throw away the
//! content it just wrote. Other workers' services still see them.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, Timespec, Timestamps};

use crate::fs::nodes;
use crate::fs::wire::{FileFrame, Lease, ReqId, SetTime};
use crate::protocol::Frame;

use super::exports::{ExportClass, Place};
use super::journal::Fresh;
use super::limits::MAX_PENDING_PUTS;
use super::watch::{Change, Watcher};
use super::{io_errno, FileService, Lost};
use crate::protocol::ProcId;

/// Names home writes a put into before renaming it into place. Listings
/// and invalidations leave them out, and a worker cannot create them.
const PUT_TEMP_PREFIX: &[u8] = b".xcom-put-";

pub fn is_put_temp(name: &[u8]) -> bool {
    name.starts_with(PUT_TEMP_PREFIX)
}

/// Puts whose chunks are still arriving.
#[derive(Default)]
pub struct Puts {
    pending: Mutex<HashMap<ReqId, Pending>>,
}

/// A put being written to its temporary file. Dropping it unfinished
/// removes the temporary file.
struct Pending {
    path: Vec<u8>,
    dir: OwnedFd,
    name: Vec<u8>,
    temp: Vec<u8>,
    /// Taken and closed before the rename: a close after it would be
    /// reported under the final name, outside the quiet section.
    file: Option<File>,
    mode: u32,
    len: u64,
    writer: Option<ProcId>,
    got: u64,
    /// Time home spent writing, not waiting for chunks.
    busy: Duration,
    done: bool,
}

/// What a change leaves to report once its echo is settled.
enum Outcome {
    /// Reply with this entry's attributes and the lease on it.
    Stat(OwnedFd, Lease),
    /// As `Stat`, for an entry the change itself created: the journal
    /// records it against its writer (rule 6).
    Made(OwnedFd, Lease),
    Done,
}

/// The directory a change acts in, and the name it acts on.
pub(super) struct Parent<'a> {
    pub(super) dir: OwnedFd,
    pub(super) name: &'a [u8],
}

impl FileService {
    /// Applies a namespace change and replies.
    pub(super) fn apply_change(&self, frame: FileFrame) {
        let started = Instant::now();
        let (op, req, path) = describe(&frame);
        let reply = match self.change_quietly(&frame) {
            Ok(reply) => reply,
            Err(errno) => FileFrame::Failed { req, errno },
        };
        let _ = self.sink.send(&Frame::File(reply));
        self.log_request(&path, (op, started.elapsed(), 0));
    }

    /// Runs the change with its echo held back, then states the result
    /// under the same lock (module comment of `files`).
    fn change_quietly(&self, frame: &FileFrame) -> Result<FileFrame, i32> {
        let mut quiet = self.quiet().map_err(io_errno)?;
        let outcome = self.change(frame, &mut quiet.watcher)?;
        quiet.settle(&echo_of(frame)).map_err(io_errno)?;
        self.journal(frame, &outcome)?;
        let req = describe(frame).1;
        match outcome {
            Outcome::Done => Ok(FileFrame::Done { req }),
            Outcome::Stat(fd, lease) | Outcome::Made(fd, lease) => {
                let stat = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
                let attr = self.attr_of(&stat).ok_or(libc::EPERM)?;
                Ok(FileFrame::Attrs { req, attr, lease })
            }
        }
    }

    /// Records the change against its writer, with home's own validator.
    fn journal(&self, frame: &FileFrame, outcome: &Outcome) -> Result<(), i32> {
        let path = describe(frame).2;
        let fd = match outcome {
            Outcome::Done => {
                self.lock_journal().removed(&path);
                return Ok(());
            }
            Outcome::Stat(fd, _) | Outcome::Made(fd, _) => fd,
        };
        let stat = rustix::fs::fstat(fd).map_err(|e| e.raw_os_error())?;
        let attr = super::attr_of(&stat).ok_or(libc::EPERM)?;
        let mut journal = self.lock_journal();
        match (frame, outcome) {
            (FileFrame::Rename { from, to, .. }, _) => journal.renamed((from, to), attr.validator),
            (_, Outcome::Made(..)) => {
                let fresh = Fresh {
                    writer: writer_of(frame),
                    kind: attr.kind,
                    validator: attr.validator,
                };
                journal.made(&path, fresh);
            }
            _ => journal.touched(&path, attr.validator),
        }
        Ok(())
    }

    fn change(&self, frame: &FileFrame, watcher: &mut Watcher) -> Result<Outcome, i32> {
        match frame {
            FileFrame::Create {
                path,
                mode,
                exclusive,
                ..
            } => create(&self.parent(path)?, (*mode, *exclusive)),
            FileFrame::Mkdir { path, mode, .. } => self.mkdir(path, (*mode, watcher)),
            FileFrame::Unlink { path, .. } => remove(&self.parent(path)?, AtFlags::empty()),
            FileFrame::Rmdir { path, .. } => remove(&self.parent(path)?, AtFlags::REMOVEDIR),
            FileFrame::Rename {
                from,
                to,
                noreplace,
                ..
            } => rename((&self.parent(from)?, &self.parent(to)?), *noreplace),
            FileFrame::SetAttr {
                path,
                mode,
                atime,
                mtime,
                ..
            } => set_attr(self.writable_target(path)?, (*mode, [*atime, *mtime])),
            other => {
                eprintln!("xcom: worker sent a file frame home does not take: {other:?}");
                Err(libc::EINVAL)
            }
        }
    }

    /// The writable directory that holds `path`, and its last component.
    /// The path itself must lie inside that same export, so no export root
    /// is ever created, removed or renamed.
    pub(super) fn parent<'a>(&self, path: &'a [u8]) -> Result<Parent<'a>, i32> {
        let (dir, name) = nodes::split(path).ok_or(libc::EBUSY)?;
        if is_put_temp(name) {
            return Err(libc::EPERM);
        }
        // Export roots and the directories above them are home's own layout.
        let root = match self.exports.locate(path)? {
            Place::Inside { root, rel } if !rel.is_empty() => root,
            Place::Inside { .. } | Place::Above { .. } => return Err(libc::EROFS),
            Place::Outside => return Err(self.outside_errno(dir)),
        };
        self.ensure_writable(root)?;
        self.ensure_not_between_exports((root, path))?;
        let rel = match self.exports.locate(dir)? {
            Place::Inside { root: r, rel } if r == root => rel,
            _ => return Err(libc::EBUSY),
        };
        let dir = self
            .exports
            .open_beneath((root, rel), OFlags::RDONLY | OFlags::DIRECTORY)?;
        Ok(Parent { dir, name })
    }

    /// `path` itself, opened without following it, in a writable export.
    fn writable_target(&self, path: &[u8]) -> Result<OwnedFd, i32> {
        match self.exports.locate(path)? {
            Place::Inside { root, rel } => {
                self.ensure_writable(root)?;
                self.ensure_not_between_exports((root, path))?;
                self.exports
                    .open_beneath((root, rel), OFlags::PATH | OFlags::NOFOLLOW)
            }
            Place::Above { .. } => Err(libc::EROFS),
            Place::Outside => Err(libc::ENOENT),
        }
    }

    /// A new name outside every export: read-only when its directory is one
    /// home shows on the way to an export, missing otherwise.
    fn outside_errno(&self, dir: &[u8]) -> i32 {
        match self.exports.locate(dir) {
            Ok(Place::Above { .. }) => libc::EROFS,
            _ => libc::ENOENT,
        }
    }

    /// A directory on the way from a writable export to another one is home's
    /// own layout, like a mount point: it is busy, not read-only.
    fn ensure_not_between_exports(&self, (root, path): (usize, &[u8])) -> Result<(), i32> {
        match self.exports.holds_narrower_root(root, path) {
            true => Err(libc::EBUSY),
            false => Ok(()),
        }
    }

    fn ensure_writable(&self, root: usize) -> Result<(), i32> {
        match self.exports.roots[root].spec.class {
            ExportClass::Writable => Ok(()),
            ExportClass::ReadOnly | ExportClass::Static => Err(libc::EROFS),
        }
    }

    /// Makes the directory and leases it at once: the worker knows it is
    /// empty, so its first lookups need no listing.
    fn mkdir(&self, path: &[u8], (mode, watcher): (u32, &mut Watcher)) -> Result<Outcome, i32> {
        let parent = self.parent(path)?;
        let name = OsStr::from_bytes(parent.name);
        rustix::fs::mkdirat(&parent.dir, name, Mode::from_raw_mode(mode & 0o777))
            .map_err(|e| e.raw_os_error())?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&parent.dir, name, flags, Mode::empty())
            .map_err(|e| e.raw_os_error())?;
        let _ = rustix::fs::fchmod(&fd, Mode::from_raw_mode(mode & 0o777));
        let lease = self.lease_new_dir(&fd, (path, watcher));
        Ok(Outcome::Made(fd, lease))
    }

    fn lease_new_dir(&self, fd: &OwnedFd, (path, watcher): (&[u8], &mut Watcher)) -> Lease {
        if self.faults.no_lease || watcher.watch(fd.as_fd(), path).is_err() {
            return Lease::None;
        }
        // Someone at home may have filled it between the mkdir and the watch.
        match self.read_listing(fd, Lease::Watched) {
            Ok(listing) if listing.entries.is_empty() => Lease::Watched,
            _ => Lease::None,
        }
    }

    /// Takes `Put` and its chunks. A put that home cannot apply loses the
    /// session: the worker is told, and the caller ends every process.
    pub(super) fn receive_put(&self, frame: FileFrame) -> Result<(), Lost> {
        let (req, path, result) = match frame {
            FileFrame::Put {
                req,
                path,
                mode,
                len,
                writer,
            } => {
                let result = self.begin_put(req, (&path, mode, len), writer);
                (req, path, result)
            }
            FileFrame::Chunk { req, bytes } => {
                let (path, result) = self.put_chunk(req, &bytes);
                (req, path, result)
            }
            _ => unreachable!("only puts reach receive_put"),
        };
        result.map_err(|errno| self.put_failed(req, (path, errno)))
    }

    fn begin_put(
        &self,
        req: ReqId,
        (path, mode, len): (&[u8], u32, u64),
        writer: Option<ProcId>,
    ) -> Result<(), i32> {
        let started = Instant::now();
        if self.pending_puts() >= MAX_PENDING_PUTS {
            return Err(libc::EMFILE);
        }
        let parent = self.parent(path)?;
        let temp = put_temp_name(req);
        let flags =
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(
            &parent.dir,
            OsStr::from_bytes(&temp),
            flags,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| e.raw_os_error())?;
        let pending = Pending {
            path: path.to_vec(),
            name: parent.name.to_vec(),
            dir: parent.dir,
            temp,
            file: Some(File::from(fd)),
            mode,
            len,
            writer,
            got: 0,
            busy: started.elapsed(),
            done: false,
        };
        self.lock_puts().insert(req, pending);
        if len == 0 {
            return self.finish_put(req);
        }
        Ok(())
    }

    /// Writes one chunk; applies the put after its last one. Returns the
    /// put's path for the failure report.
    fn put_chunk(&self, req: ReqId, bytes: &[u8]) -> (Vec<u8>, Result<(), i32>) {
        let mut puts = self.lock_puts();
        let Some(pending) = puts.get_mut(&req) else {
            // The rest of a put that already failed.
            return (Vec::new(), Ok(()));
        };
        let started = Instant::now();
        let path = pending.path.clone();
        let written = match &pending.file {
            Some(file) => file.write_all_at(bytes, pending.got),
            None => Err(std::io::ErrorKind::BrokenPipe.into()),
        };
        if let Err(e) = written {
            puts.remove(&req);
            return (path, Err(io_errno(e)));
        }
        pending.got += bytes.len() as u64;
        pending.busy += started.elapsed();
        let complete = pending.got >= pending.len;
        drop(puts);
        let result = if complete {
            self.finish_put(req)
        } else {
            Ok(())
        };
        (path, result)
    }

    /// Sets the mode and renames the temporary file over the final name.
    fn finish_put(&self, req: ReqId) -> Result<(), i32> {
        let Some(mut pending) = self.lock_puts().remove(&req) else {
            return Ok(());
        };
        let started = Instant::now();
        if pending.got != pending.len {
            return Err(libc::EIO);
        }
        let file = pending.file.take().ok_or(libc::EIO)?;
        rustix::fs::fchmod(&file, Mode::from_raw_mode(pending.mode & 0o777))
            .map_err(|e| e.raw_os_error())?;
        drop(file);
        let echo = echo_of_path(&pending.path);
        let mut quiet = self.quiet().map_err(io_errno)?;
        let (temp, name) = (
            OsStr::from_bytes(&pending.temp),
            OsStr::from_bytes(&pending.name),
        );
        rustix::fs::renameat(&pending.dir, temp, &pending.dir, name)
            .map_err(|e| e.raw_os_error())?;
        pending.done = true;
        self.journal_put(&pending)?;
        quiet.settle(&echo).map_err(io_errno)?;
        drop(quiet);
        let busy = pending.busy + started.elapsed();
        self.log_request(&pending.path, ("put", busy, pending.len));
        Ok(())
    }

    fn journal_put(&self, pending: &Pending) -> Result<(), i32> {
        let name = OsStr::from_bytes(&pending.name);
        let stat = rustix::fs::statat(&pending.dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| e.raw_os_error())?;
        let attr = super::attr_of(&stat).ok_or(libc::EPERM)?;
        let fresh = Fresh {
            writer: pending.writer,
            kind: attr.kind,
            validator: attr.validator,
        };
        self.lock_journal().made(&pending.path, fresh);
        Ok(())
    }

    pub(super) fn put_failed(&self, req: ReqId, (path, errno): (Vec<u8>, i32)) -> Lost {
        self.lock_puts().remove(&req);
        let message = format!(
            "home cannot apply the put of {}: {}; the session is lost",
            String::from_utf8_lossy(&path),
            std::io::Error::from_raw_os_error(errno)
        );
        let frame = FileFrame::PutFailed { path, errno };
        let _ = self.sink.send(&Frame::File(frame));
        Lost(message)
    }

    /// Puts begun whose last chunk has not arrived.
    pub(super) fn pending_puts(&self) -> usize {
        self.lock_puts().len()
    }

    /// Drops every unfinished put and its temporary file.
    pub fn abort_puts(&self) {
        self.lock_puts().clear();
    }

    fn lock_puts(&self) -> std::sync::MutexGuard<'_, HashMap<ReqId, Pending>> {
        self.puts.pending.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.done {
            let temp = OsStr::from_bytes(&self.temp);
            let _ = rustix::fs::unlinkat(&self.dir, temp, AtFlags::empty());
        }
    }
}

fn put_temp_name(req: ReqId) -> Vec<u8> {
    let mut name = PUT_TEMP_PREFIX.to_vec();
    name.extend_from_slice(format!("{}-{req}", std::process::id()).as_bytes());
    name
}

/// A regular file at `parent.name`. An exclusive create fails on any
/// existing name; otherwise an existing regular file is taken as it is.
fn create(parent: &Parent<'_>, (mode, exclusive): (u32, bool)) -> Result<Outcome, i32> {
    let name = OsStr::from_bytes(parent.name);
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::from_raw_mode(mode & 0o777);
    match rustix::fs::openat(&parent.dir, name, flags, mode) {
        Ok(fd) => {
            // Home's umask must not change the mode the worker asked for.
            let _ = rustix::fs::fchmod(&fd, mode);
            // Closed here, inside the quiet section, so its close event is
            // held back with the rest of the echo.
            drop(fd);
            Ok(Outcome::Made(open_entry(parent)?, Lease::None))
        }
        Err(e) if e == rustix::io::Errno::EXIST && !exclusive => {
            let fd = open_entry(parent)?;
            Ok(Outcome::Stat(fd, Lease::None))
        }
        Err(e) => Err(e.raw_os_error()),
    }
}

/// The entry at `parent.name` itself, which must be a file or directory.
fn open_entry(parent: &Parent<'_>) -> Result<OwnedFd, i32> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(
        &parent.dir,
        OsStr::from_bytes(parent.name),
        flags,
        Mode::empty(),
    )
    .map_err(|e| e.raw_os_error())?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
    super::attr_of(&stat).ok_or(libc::EPERM)?;
    Ok(fd)
}

fn remove(parent: &Parent<'_>, flags: AtFlags) -> Result<Outcome, i32> {
    rustix::fs::unlinkat(&parent.dir, OsStr::from_bytes(parent.name), flags)
        .map_err(|e| e.raw_os_error())?;
    Ok(Outcome::Done)
}

fn rename((from, to): (&Parent<'_>, &Parent<'_>), noreplace: bool) -> Result<Outcome, i32> {
    let fd = open_entry(from)?;
    let flags = if noreplace {
        RenameFlags::NOREPLACE
    } else {
        RenameFlags::empty()
    };
    let (old, new) = (OsStr::from_bytes(from.name), OsStr::from_bytes(to.name));
    rustix::fs::renameat_with(&from.dir, old, &to.dir, new, flags).map_err(|e| e.raw_os_error())?;
    Ok(Outcome::Stat(fd, Lease::None))
}

/// Mode and times. Setuid and setgid are refused, sticky is dropped (rule 7).
fn set_attr(fd: OwnedFd, (mode, times): (Option<u32>, [SetTime; 2])) -> Result<Outcome, i32> {
    let stat = rustix::fs::fstat(&fd).map_err(|e| e.raw_os_error())?;
    super::attr_of(&stat).ok_or(libc::EPERM)?;
    // An O_PATH descriptor takes neither fchmod nor futimens; its
    // /proc/self/fd link names exactly the inode opened above.
    let proc_path = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&fd));
    if let Some(mode) = mode {
        if mode & (libc::S_ISUID | libc::S_ISGID) != 0 {
            return Err(libc::EPERM);
        }
        rustix::fs::chmod(proc_path.as_str(), Mode::from_raw_mode(mode & 0o777))
            .map_err(|e| e.raw_os_error())?;
    }
    if times != [SetTime::Keep, SetTime::Keep] {
        let stamps = Timestamps {
            last_access: timespec(times[0]),
            last_modification: timespec(times[1]),
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            proc_path.as_str(),
            &stamps,
            AtFlags::empty(),
        )
        .map_err(|e| e.raw_os_error())?;
    }
    Ok(Outcome::Stat(fd, Lease::None))
}

fn timespec(time: SetTime) -> Timespec {
    match time {
        SetTime::Keep => Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        },
        SetTime::Now => Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_NOW,
        },
        SetTime::At(ns) => Timespec {
            tv_sec: ns.div_euclid(1_000_000_000),
            tv_nsec: ns.rem_euclid(1_000_000_000) as _,
        },
    }
}

/// The op name for the log, the request id and the path a change names.
fn describe(frame: &FileFrame) -> (&'static str, ReqId, Vec<u8>) {
    match frame {
        FileFrame::Create { req, path, .. } => ("create", *req, path.clone()),
        FileFrame::Mkdir { req, path, .. } => ("mkdir", *req, path.clone()),
        FileFrame::Unlink { req, path } => ("unlink", *req, path.clone()),
        FileFrame::Rmdir { req, path } => ("rmdir", *req, path.clone()),
        FileFrame::Rename { req, from, .. } => ("rename", *req, from.clone()),
        FileFrame::SetAttr { req, path, .. } => ("setattr", *req, path.clone()),
        _ => ("unknown", 0, Vec::new()),
    }
}

/// The process a create or mkdir names as its writer.
fn writer_of(frame: &FileFrame) -> Option<ProcId> {
    match frame {
        FileFrame::Create { writer, .. } | FileFrame::Mkdir { writer, .. } => *writer,
        _ => None,
    }
}

/// The changes a worker's own change makes inotify report.
fn echo_of(frame: &FileFrame) -> BTreeSet<Change> {
    match frame {
        FileFrame::Rename { from, to, .. } => {
            let mut echo = echo_of_path(from);
            echo.extend(echo_of_path(to));
            echo
        }
        other => echo_of_path(&describe(other).2),
    }
}

/// The entry itself, the directory as a whole if it is one, and the
/// directory's own entry in its parent, whose mtime the change moves.
fn echo_of_path(path: &[u8]) -> BTreeSet<Change> {
    let mut echo = BTreeSet::from([(path.to_vec(), Vec::new())]);
    if let Some((dir, name)) = nodes::split(path) {
        echo.insert((dir.to_vec(), name.to_vec()));
        if let Some((parent, base)) = nodes::split(dir) {
            echo.insert((parent.to_vec(), base.to_vec()));
        }
    }
    echo
}

#[cfg(test)]
mod tests {
    use super::super::exports::{ExportSpec, Exports};
    use super::super::served::Served;
    use super::super::tests::{bytes, service_for, Captured};
    use super::*;
    use crate::fs::wire::Kind;
    use crate::private_dir::PrivateDir;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct Home {
        _dir: PrivateDir,
        out: PathBuf,
        src: PathBuf,
        service: Arc<FileService>,
        captured: Captured,
    }

    /// A writable `out` export and a read-only `src` export.
    fn home() -> Home {
        let dir = PrivateDir::create("apply-test").unwrap();
        let (out, src) = (dir.path().join("out"), dir.path().join("src"));
        std::fs::create_dir(&out).unwrap();
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("lib.rs"), b"fn f() {}").unwrap();
        let ro = format!("{}:ro", src.display());
        let (service, captured) = service_for(&[out.to_str().unwrap(), &ro]);
        Home {
            _dir: dir,
            out,
            src,
            service,
            captured,
        }
    }

    impl Home {
        fn send(&self, frame: FileFrame) -> FileFrame {
            self.service.accept(frame).unwrap();
            let replies = self.captured.take();
            let reply = replies.iter().find(|f| f.reply_to().is_some());
            reply
                .cloned()
                .unwrap_or_else(|| panic!("no reply in {replies:?}"))
        }

        fn put(&self, (path, bytes): (&Path, &[u8])) -> Result<(), Lost> {
            self.put_by(Some(1), (path, bytes))
        }

        fn put_by(
            &self,
            writer: Option<ProcId>,
            (path, bytes): (&Path, &[u8]),
        ) -> Result<(), Lost> {
            let path = super::super::tests::bytes(path);
            let put = FileFrame::Put {
                req: 99,
                path,
                mode: 0o4755,
                len: bytes.len() as u64,
                writer,
            };
            self.service.accept(put)?;
            for chunk in bytes.chunks(3) {
                let chunk = FileFrame::Chunk {
                    req: 99,
                    bytes: chunk.to_vec(),
                };
                self.service.accept(chunk)?;
            }
            Ok(())
        }
    }

    fn create(path: &Path) -> FileFrame {
        create_by(Some(1), path)
    }

    fn create_by(writer: Option<ProcId>, path: &Path) -> FileFrame {
        FileFrame::Create {
            req: 1,
            path: bytes(path),
            mode: 0o644,
            exclusive: true,
            writer,
        }
    }

    fn mkdir_by(writer: Option<ProcId>, path: &Path) -> FileFrame {
        FileFrame::Mkdir {
            req: 4,
            path: bytes(path),
            mode: 0o755,
            writer,
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn create_rename_unlink_apply_in_a_writable_export() {
        let home = home();
        let reply = home.send(create(&home.out.join("a.tmp")));
        assert!(matches!(reply, FileFrame::Attrs { attr, .. } if attr.kind == Kind::File));
        let rename = FileFrame::Rename {
            req: 2,
            from: bytes(&home.out.join("a.tmp")),
            to: bytes(&home.out.join("a")),
            noreplace: false,
        };
        assert!(matches!(home.send(rename), FileFrame::Attrs { .. }));
        assert_eq!(names(&home.out), ["a"]);
        let unlink = FileFrame::Unlink {
            req: 3,
            path: bytes(&home.out.join("a")),
        };
        assert_eq!(home.send(unlink), FileFrame::Done { req: 3 });
        assert!(names(&home.out).is_empty());
    }

    #[test]
    fn a_read_only_export_and_the_roots_refuse_changes() {
        let home = home();
        let failed = |errno| FileFrame::Failed { req: 1, errno };
        assert_eq!(
            home.send(create(&home.src.join("new.rs"))),
            failed(libc::EROFS)
        );
        let rmdir_root = FileFrame::Rmdir {
            req: 1,
            path: bytes(&home.out),
        };
        assert_eq!(home.send(rmdir_root), failed(libc::EROFS));
        let outside = home.out.parent().unwrap().join("elsewhere");
        assert_eq!(home.send(create(&outside)), failed(libc::EROFS));
        assert_eq!(names(&home.src), ["lib.rs"]);
    }

    #[test]
    fn a_worker_cannot_go_through_a_link_home_made() {
        let home = home();
        std::os::unix::fs::symlink(&home.src, home.out.join("link")).unwrap();
        let reply = home.send(create(&home.out.join("link/evil.rs")));
        assert_eq!(
            reply,
            FileFrame::Failed {
                req: 1,
                errno: libc::ELOOP
            }
        );
        let chmod = FileFrame::SetAttr {
            req: 1,
            path: bytes(&home.out.join("link")),
            mode: Some(0o777),
            atime: SetTime::Keep,
            mtime: SetTime::Keep,
        };
        assert_eq!(
            home.send(chmod),
            FileFrame::Failed {
                req: 1,
                errno: libc::EPERM
            }
        );
        assert_eq!(names(&home.src), ["lib.rs"]);
    }

    #[test]
    fn setuid_is_refused_and_plain_modes_apply() {
        let home = home();
        home.send(create(&home.out.join("x")));
        let chmod = |req, mode| FileFrame::SetAttr {
            req,
            path: bytes(&home.out.join("x")),
            mode: Some(mode),
            atime: SetTime::Keep,
            mtime: SetTime::At(1_000_000_000),
        };
        let failed = FileFrame::Failed {
            req: 1,
            errno: libc::EPERM,
        };
        assert_eq!(home.send(chmod(1, 0o4755)), failed);
        assert!(
            matches!(home.send(chmod(2, 0o755)), FileFrame::Attrs { attr, .. }
            if attr.mode == 0o755 && attr.validator.mtime_ns == 1_000_000_000)
        );
    }

    #[test]
    fn a_put_lands_whole_under_its_name_with_no_temporary_left() {
        let home = home();
        home.put((&home.out.join("lib.rlib"), b"0123456789"))
            .unwrap();
        assert_eq!(names(&home.out), ["lib.rlib"]);
        let file = home.out.join("lib.rlib");
        assert_eq!(std::fs::read(&file).unwrap(), b"0123456789");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755, "setuid is masked");
    }

    #[test]
    fn a_put_home_cannot_apply_loses_the_session() {
        let home = home();
        let lost = home.put((&home.src.join("lib.rs"), b"overwrite"));
        assert!(lost.is_err());
        let told = home.captured.take();
        assert!(told.contains(&FileFrame::PutFailed {
            path: bytes(&home.src.join("lib.rs")),
            errno: libc::EROFS,
        }));
        assert_eq!(
            std::fs::read(home.src.join("lib.rs")).unwrap(),
            b"fn f() {}"
        );
    }

    #[test]
    fn the_workers_own_change_is_not_echoed_but_others_are() {
        let home = home();
        home.service
            .serve_dir(super::super::request(7, &bytes(&home.out)));
        home.captured.take();
        home.put((&home.out.join("mine"), b"abc")).unwrap();
        home.service.accept(create(&home.out.join("made"))).unwrap();
        std::fs::write(home.out.join("theirs"), b"x").unwrap();
        home.service.drain_before_spawn();
        let named: Vec<Vec<u8>> = home
            .captured
            .take()
            .into_iter()
            .filter_map(|f| match f {
                FileFrame::Invalidate { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert!(named.contains(&b"theirs".to_vec()), "{named:?}");
        assert!(!named.contains(&b"mine".to_vec()), "{named:?}");
        assert!(!named.contains(&b"made".to_vec()), "{named:?}");
        assert!(!named.iter().any(|n| is_put_temp(n)), "{named:?}");
    }

    #[test]
    fn mkdir_leases_the_new_empty_directory() {
        let home = home();
        let mkdir = mkdir_by(Some(1), &home.out.join("rmeta1"));
        assert!(
            matches!(home.send(mkdir), FileFrame::Attrs { lease: Lease::Watched, attr, .. }
            if attr.kind == Kind::Dir)
        );
        let rmdir = FileFrame::Rmdir {
            req: 5,
            path: bytes(&home.out.join("rmeta1")),
        };
        assert_eq!(home.send(rmdir), FileFrame::Done { req: 5 });
    }

    /// Process 5 put its rmeta and said so, then made a temporary file, a
    /// directory with a file in it and its rlib, and was lost. Process 6
    /// put a file of its own.
    fn lost_mid_build(home: &Home) {
        home.put_by(Some(5), (&home.out.join("a.rmeta"), b"meta"))
            .unwrap();
        home.service.forwarded(5, home.service.journal_seq());
        home.send(create_by(Some(5), &home.out.join("a.tmp0")));
        home.send(mkdir_by(Some(5), &home.out.join("rmetaX")));
        home.send(create_by(Some(5), &home.out.join("rmetaX/full.rmeta")));
        home.put_by(Some(5), (&home.out.join("a.rlib"), b"rlib"))
            .unwrap();
        home.put_by(Some(6), (&home.out.join("b.rlib"), b"other"))
            .unwrap();
    }

    #[test]
    fn before_the_rerun_a_loss_removes_only_what_came_after_the_last_forwarded_frame() {
        let home = home();
        lost_mid_build(&home);
        home.service.fence();
        assert_eq!(home.service.remove_unforwarded(5), 4);
        assert_eq!(names(&home.out), ["a.rmeta", "b.rlib"]);
    }

    #[test]
    fn after_the_rerun_what_it_rewrote_stays() {
        let home = home();
        lost_mid_build(&home);
        home.service.fence();
        home.service.remove_unforwarded(5);
        // The rerun at home writes its outputs again.
        std::fs::write(home.out.join("a.rmeta"), b"meta again").unwrap();
        assert_eq!(home.service.remove_not_rewritten(Some(5)), 0);
        assert_eq!(names(&home.out), ["a.rmeta", "b.rlib"]);
        assert_eq!(
            std::fs::read(home.out.join("a.rmeta")).unwrap(),
            b"meta again"
        );
    }

    #[test]
    fn a_file_the_rerun_left_alone_goes_in_phase_two() {
        let home = home();
        home.put_by(Some(5), (&home.out.join("only-lost"), b"x"))
            .unwrap();
        home.service.forwarded(5, home.service.journal_seq());
        home.service.fence();
        assert_eq!(home.service.remove_unforwarded(5), 0);
        assert_eq!(names(&home.out), ["only-lost"]);
        assert_eq!(home.service.remove_not_rewritten(Some(5)), 1);
        assert!(names(&home.out).is_empty());
    }

    #[test]
    fn a_file_someone_else_rewrote_stays() {
        let home = home();
        home.send(create_by(Some(5), &home.out.join("shared")));
        std::fs::write(home.out.join("shared"), b"home wrote this").unwrap();
        home.service.fence();
        assert_eq!(home.service.remove_unforwarded(5), 0);
        assert_eq!(home.service.remove_not_rewritten(Some(5)), 0);
        assert_eq!(names(&home.out), ["shared"]);
    }

    #[test]
    fn a_fenced_worker_changes_nothing_at_home() {
        let home = home();
        home.service.fence();
        home.service.accept(create(&home.out.join("late"))).unwrap();
        home.put((&home.out.join("late.rlib"), b"late")).unwrap();
        assert!(names(&home.out).is_empty());
        assert!(home.captured.take().is_empty());
    }

    #[test]
    fn a_process_that_ended_leaves_nothing_to_clean() {
        let home = home();
        home.put_by(Some(5), (&home.out.join("done.rlib"), b"x"))
            .unwrap();
        home.service.forget(5);
        assert_eq!(home.service.remove_unforwarded(5), 0);
        assert_eq!(home.service.remove_not_rewritten(Some(5)), 0);
        assert_eq!(names(&home.out), ["done.rlib"]);
    }

    #[test]
    fn a_renamed_file_is_journaled_under_its_new_name() {
        let home = home();
        home.send(create_by(Some(5), &home.out.join("t.tmp")));
        let rename = FileFrame::Rename {
            req: 2,
            from: bytes(&home.out.join("t.tmp")),
            to: bytes(&home.out.join("t.so")),
            noreplace: false,
        };
        home.send(rename);
        home.service.fence();
        assert_eq!(home.service.remove_unforwarded(5), 1);
        assert!(names(&home.out).is_empty());
    }

    /// A writable `work` export above a read-only `work/a/proj` that serves
    /// `lib.rs` only, with `a` between them.
    fn home_with_a_directory_between() -> Home {
        let dir = PrivateDir::create("apply-test").unwrap();
        let (out, src) = (dir.path().join("work"), dir.path().join("work/a/proj"));
        std::fs::create_dir_all(src.join(".git/hooks")).unwrap();
        std::fs::write(src.join("lib.rs"), b"l").unwrap();
        std::fs::write(src.join(".env"), b"TOKEN=1").unwrap();
        let specs = [
            ExportSpec {
                path: out.clone(),
                class: ExportClass::Writable,
                served: None,
            },
            ExportSpec {
                path: src.clone(),
                class: ExportClass::ReadOnly,
                served: Some(Arc::new(Served::of_files([b"lib.rs".to_vec()]))),
            },
        ];
        let captured = Captured::default();
        let sink = crate::sink::FrameSink::new(captured.clone());
        let exports = Exports::open(&specs).unwrap();
        let service = Arc::new(FileService::new(exports, sink).unwrap());
        Home {
            _dir: dir,
            out,
            src,
            service,
            captured,
        }
    }

    #[test]
    fn a_directory_above_a_read_only_export_cannot_be_renamed_to_open_it() {
        let home = home_with_a_directory_between();
        let moved = home.out.join("b");
        let rename = FileFrame::Rename {
            req: 3,
            from: bytes(&home.out.join("a")),
            to: bytes(&moved),
            noreplace: true,
        };
        let busy = FileFrame::Failed {
            req: 3,
            errno: libc::EBUSY,
        };
        assert_eq!(home.send(rename), busy);
        assert!(home.src.join(".env").exists(), "the tree did not move");
        assert!(!moved.exists());
    }

    #[test]
    fn a_directory_above_another_export_takes_no_change_at_all() {
        let home = home_with_a_directory_between();
        let above = home.out.join("a");
        let before = std::fs::metadata(&above).unwrap().permissions().mode();
        let busy = |req| FileFrame::Failed {
            req,
            errno: libc::EBUSY,
        };
        let rmdir = FileFrame::Rmdir {
            req: 1,
            path: bytes(&above),
        };
        let unlink = FileFrame::Unlink {
            req: 2,
            path: bytes(&above),
        };
        let chmod = FileFrame::SetAttr {
            req: 3,
            path: bytes(&above),
            mode: Some(0o000),
            atime: SetTime::Keep,
            mtime: SetTime::Keep,
        };
        let onto = FileFrame::Rename {
            req: 4,
            from: bytes(&home.out.join("other")),
            to: bytes(&above),
            noreplace: false,
        };
        assert_eq!(home.send(rmdir), busy(1));
        assert_eq!(home.send(unlink), busy(2));
        assert_eq!(home.send(chmod), busy(3));
        assert_eq!(home.send(onto), busy(4));
        let after = std::fs::metadata(&above).unwrap().permissions().mode();
        assert_eq!(before, after);
    }

    #[test]
    fn a_directory_above_a_plain_writable_export_still_takes_changes() {
        let dir = PrivateDir::create("apply-test").unwrap();
        let (out, build) = (dir.path().join("t"), dir.path().join("t/build/x"));
        std::fs::create_dir_all(&out).unwrap();
        let (service, captured) = service_for(&[out.to_str().unwrap(), build.to_str().unwrap()]);
        service
            .accept(mkdir_by(Some(1), &out.join("build")))
            .unwrap();
        let made = captured.take();
        assert!(matches!(made[..], [FileFrame::Attrs { .. }]), "{made:?}");
    }

    #[test]
    fn files_no_process_was_named_for_go_in_phase_two() {
        let home = home();
        home.put_by(None, (&home.out.join("unknown"), b"x"))
            .unwrap();
        home.service.fence();
        assert_eq!(home.service.remove_not_rewritten(None), 1);
        assert!(names(&home.out).is_empty());
    }
}
