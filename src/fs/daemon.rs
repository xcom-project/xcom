//! The FUSE side of xcomfs. Reads are answered here from leases and the
//! content cache; writes go through `write`. Writes outside a writable
//! export fail with EROFS.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    KernelConfig, LockOwner, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow,
    WriteFlags,
};

use super::lease;
use super::nodes::{self, Node, ROOT};
use super::shared::{lock, Handle, Shared, Snapshot};
use super::wire::{Attr, Kind};
use super::write::AttrChange;
use super::writers;

/// Largest write the kernel sends in one request.
const MAX_WRITE: u32 = 1 << 20;

enum Resolved {
    Entry { id: u64, attr: Attr, ttl: Duration },
    Missing { ttl: Duration },
}

pub struct XcomFs {
    pub shared: Arc<Shared>,
    /// Files are presented as the daemon's own user, as sshfs `idmap=user`
    /// does, so the namespace's mapped user owns them.
    pub owner: (u32, u32),
}

impl XcomFs {
    pub(super) fn node(&self, ino: INodeNo) -> Option<(Vec<u8>, Attr)> {
        let nodes = lock(&self.shared.nodes);
        nodes.get(ino.0).map(|n: &Node| (n.path.clone(), n.attr))
    }

    pub(super) fn file_attr(&self, id: u64, attr: &Attr) -> FileAttr {
        let v = &attr.validator;
        let mtime = time_of(v.mtime_ns);
        FileAttr {
            ino: INodeNo(id),
            size: v.size,
            blocks: v.size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: time_of(v.ctime_ns),
            crtime: mtime,
            kind: match attr.kind {
                Kind::File => FileType::RegularFile,
                Kind::Dir => FileType::Directory,
            },
            perm: (attr.mode & 0o777) as u16,
            nlink: attr.nlink,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    /// `name` in directory `parent`. A miss in an unleased directory is
    /// ENOENT, which the kernel does not keep.
    fn resolve(&self, parent: INodeNo, name: &[u8]) -> Result<Resolved, i32> {
        let (dir, _) = self.node(parent).ok_or(libc::ENOENT)?;
        let answer = self.shared.find(&dir, name)?;
        let ttl = lease::ttl(answer.leased);
        match answer.value {
            Some(attr) => {
                let path = nodes::join(&dir, name);
                let id = lock(&self.shared.nodes).looked_up(path, attr);
                Ok(Resolved::Entry { id, attr, ttl })
            }
            None if answer.leased => Ok(Resolved::Missing { ttl }),
            None => Err(libc::ENOENT),
        }
    }

    /// A negative entry the kernel may keep for `ttl`.
    fn missing(&self, ttl: Duration, reply: ReplyEntry) {
        let attr = self.file_attr(0, &nodes::synthetic_dir());
        reply.entry(&ttl, &attr, Generation(0));
    }

    /// Current attributes for node `ino`: the worker's own copy, else the
    /// lease, else home.
    pub(super) fn fresh_attr(&self, ino: INodeNo) -> Result<(Attr, bool), i32> {
        let (path, old) = self.node(ino).ok_or(libc::ENOENT)?;
        let Some((dir, name)) = nodes::split(&path) else {
            return Ok((old, true));
        };
        let answer = self.shared.find(dir, name)?;
        match answer.value {
            Some(attr) if nodes::same_file(&attr, &old) => {
                lock(&self.shared.nodes).update(ino.0, attr);
                Ok((attr, answer.leased))
            }
            // Replaced or removed at home: an open descriptor still sees
            // the file it opened, and the kernel asks again next time.
            _ => Ok((old, false)),
        }
    }

    /// The attributes behind an open handle, which outlive the file's
    /// name, and whether the kernel may keep them: not while pending.
    fn handle_attr(&self, fh: Option<FileHandle>) -> Option<(Attr, bool)> {
        let own = self.shared.own_of(fh?.0)?;
        Some((own.attr(), !own.is_dirty()))
    }

    fn snapshot(&self, ino: INodeNo) -> Result<Snapshot, i32> {
        let (path, _) = self.node(ino).ok_or(libc::ENOENT)?;
        let mut entries = self.shared.entries(&path)?.value;
        let hidden = self.shared.hidden_from_caller(&path);
        entries.retain(|e| !hidden.contains(&e.name));
        let nodes = lock(&self.shared.nodes);
        // A listing hands the kernel no reference, so it makes no node;
        // an entry with none shows home's inode number.
        let snapshot = entries.into_iter().map(|e| {
            let id = nodes.id_of(&nodes::join(&path, &e.name));
            (e.name, id.unwrap_or(e.attr.validator.ino), e.attr.kind)
        });
        Ok(snapshot.collect())
    }

    fn open_read(&self, ino: INodeNo) -> Result<(u64, FopenFlags), i32> {
        let (path, _) = self.node(ino).ok_or(libc::ENOENT)?;
        // A read-only descriptor has nothing to put, so its close skips the
        // flush round trip.
        let read_only = FopenFlags::FOPEN_NOFLUSH;
        if let Some(own) = self.shared.own_for_caller(&path)? {
            let file = own.open().map_err(super::shared::errno_of)?;
            let handle = Handle {
                file: Arc::new(file),
                own: Some(own),
            };
            let flags = self.own_page_flags(ino) | read_only;
            return Ok((self.shared.add_handle(handle), flags));
        }
        let (attr, _) = self.fresh_attr(ino)?;
        if attr.kind != Kind::File {
            return Err(libc::EISDIR);
        }
        let (file, served) = self.shared.content(&path, &attr.validator)?;
        let keep = lock(&self.shared.nodes).keep_pages(ino.0, served);
        let flags = if keep {
            FopenFlags::FOPEN_KEEP_CACHE | read_only
        } else {
            read_only
        };
        let handle = Handle {
            file: Arc::new(file),
            own: None,
        };
        Ok((self.shared.add_handle(handle), flags))
    }

    /// Keeps the kernel's pages for an own copy once they are known to come
    /// from this worker's writes; the first open after a takeover drops them.
    pub(super) fn own_page_flags(&self, ino: INodeNo) -> FopenFlags {
        match lock(&self.shared.nodes).keep_pages(ino.0, nodes::OWN_PAGES) {
            true => FopenFlags::FOPEN_KEEP_CACHE,
            false => FopenFlags::empty(),
        }
    }

    fn entry_reply(&self, result: Result<(u64, Attr, Duration), i32>, reply: ReplyEntry) {
        match result {
            Ok((id, attr, ttl)) => reply.entry(&ttl, &self.file_attr(id, &attr), Generation(0)),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn parent_of(&self, ino: INodeNo) -> u64 {
        let nodes = lock(&self.shared.nodes);
        let parent = nodes
            .get(ino.0)
            .and_then(|n| nodes::split(&n.path).map(|(dir, _)| dir.to_vec()));
        parent.and_then(|dir| nodes.id_of(&dir)).unwrap_or(ROOT)
    }
}

impl Filesystem for XcomFs {
    /// O_TRUNC reaches `open`, so a truncating open never copies home's
    /// content first. Large writes cut the requests per output file.
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        let _ = config.add_capabilities(InitFlags::FUSE_ATOMIC_O_TRUNC);
        let _ = config.set_max_write(MAX_WRITE);
        Ok(())
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let _caller = writers::calling(req.pid());
        match self.resolve(parent, name.as_bytes()) {
            Ok(Resolved::Entry { id, attr, ttl }) => {
                reply.entry(&ttl, &self.file_attr(id, &attr), Generation(0))
            }
            Ok(Resolved::Missing { ttl }) => self.missing(ttl, reply),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        lock(&self.shared.nodes).forget(ino.0, nlookup);
    }

    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let _caller = writers::calling(req.pid());
        if let Some((attr, keep)) = self.handle_attr(fh) {
            return reply.attr(&lease::ttl(keep), &self.file_attr(ino.0, &attr));
        }
        match self.fresh_attr(ino) {
            Ok((attr, leased)) => reply.attr(&lease::ttl(leased), &self.file_attr(ino.0, &attr)),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let _caller = writers::calling(req.pid());
        let change = AttrChange {
            mode,
            owner_change: uid.is_some() || gid.is_some(),
            size,
            atime,
            mtime,
            fh: fh.map(|f| f.0),
        };
        match self.set_attr(ino, change) {
            Ok(attr) => reply.attr(&lease::UNLEASED_TTL, &self.file_attr(ino.0, &attr)),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: ReplyEntry,
    ) {
        // Rule 7: no device, fifo or socket nodes.
        reply.error(Errno::EPERM);
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let _caller = writers::calling(req.pid());
        self.entry_reply(self.make_dir(parent, (name.as_bytes(), mode)), reply);
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _caller = writers::calling(req.pid());
        empty_reply(self.remove(parent, (name.as_bytes(), Kind::File)), reply);
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let _caller = writers::calling(req.pid());
        empty_reply(self.remove(parent, (name.as_bytes(), Kind::Dir)), reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        _parent: INodeNo,
        _link_name: &OsStr,
        _target: &Path,
        reply: ReplyEntry,
    ) {
        // Rule 7: home never holds a link a worker made.
        reply.error(Errno::EPERM);
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let _caller = writers::calling(req.pid());
        let from = (parent, name.as_bytes());
        let to = (newparent, newname.as_bytes());
        empty_reply(self.move_entry((from, to), flags), reply);
    }

    fn link(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _newparent: INodeNo,
        _newname: &OsStr,
        reply: ReplyEntry,
    ) {
        // Rule 7: no hard links.
        reply.error(Errno::EPERM);
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let _caller = writers::calling(req.pid());
        let opened = if flags.acc_mode() == OpenAccMode::O_RDONLY {
            self.open_read(ino)
        } else {
            self.open_write(ino, flags.0)
                .map(|handle| (handle, self.own_page_flags(ino)))
        };
        match opened {
            Ok((handle, flags)) => reply.opened(FileHandle(handle), flags),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut buf = vec![0u8; size as usize];
        let read = self
            .shared
            .handle(fh.0)
            .map(|h| h.file.read_at(&mut buf, offset));
        match read {
            Some(Ok(n)) => reply.data(&buf[..n]),
            Some(Err(e)) => reply.error(Errno::from(e)),
            None => reply.error(Errno::EBADF),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.write_at(fh.0, (data, offset)) {
            Ok(n) => reply.written(n),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    /// Every `close` lands here before it returns: the file is now pending.
    fn flush(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let _caller = writers::calling(req.pid());
        empty_reply(self.close_handle(fh.0), reply);
    }

    /// Writes through a mapping that outlived the last close arrive before
    /// this; they leave the file pending again.
    fn release(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let _caller = writers::calling(req.pid());
        if let Err(errno) = self.close_handle(fh.0) {
            eprintln!("xcom: fs-worker: a put at release failed: errno {errno}");
        }
        self.shared.drop_handle(fh.0);
        reply.ok();
    }

    fn fsync(
        &self,
        req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let _caller = writers::calling(req.pid());
        empty_reply(self.put_handle(fh.0), reply);
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let _caller = writers::calling(req.pid());
        match self.snapshot(ino) {
            Ok(snapshot) => {
                let handle = self.shared.add_dir(snapshot);
                reply.opened(FileHandle(handle), FopenFlags::empty());
            }
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let parent = self.parent_of(ino);
        let filled = self.shared.with_dir(fh.0, |snapshot| {
            let dots = [
                (b".".to_vec(), ino.0, Kind::Dir),
                (b"..".to_vec(), parent, Kind::Dir),
            ];
            let all = dots.iter().chain(snapshot.iter());
            for (i, (name, id, kind)) in all.enumerate().skip(offset as usize) {
                let kind = match kind {
                    Kind::File => FileType::RegularFile,
                    Kind::Dir => FileType::Directory,
                };
                if reply.add(INodeNo(*id), i as u64 + 1, kind, OsStr::from_bytes(name)) {
                    break;
                }
            }
        });
        match filled {
            Some(()) => reply.ok(),
            None => reply.error(Errno::EBADF),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.shared.drop_dir(fh.0);
        reply.ok();
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let _caller = writers::calling(req.pid());
        match self.create_file(parent, (name.as_bytes(), mode, flags)) {
            Ok(made) => reply.created(
                &made.ttl,
                &self.file_attr(made.id, &made.attr),
                Generation(0),
                FileHandle(made.handle),
                FopenFlags::empty(),
            ),
            Err(errno) => reply.error(Errno::from_i32(errno)),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        empty_reply(self.allocate(fh.0, (offset, length, mode)), reply);
    }
}

fn empty_reply(result: Result<(), i32>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(errno) => reply.error(Errno::from_i32(errno)),
    }
}

pub(super) fn time_of(ns: i64) -> SystemTime {
    let at = Duration::from_nanos(ns.unsigned_abs());
    if ns >= 0 {
        UNIX_EPOCH + at
    } else {
        UNIX_EPOCH - at
    }
}
