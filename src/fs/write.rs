//! The write path of xcomfs (rule 1). Namespace changes are one round trip
//! each, applied at home before they return. File content lands in the
//! worker's own copy and stays pending after close; `shared` says when it
//! goes home. A file renamed while it has unsent writes goes home first,
//! then the rename. A file unlinked while pending never goes home.
//!
//! Writes through a shared mapping need no writeback cache: the kernel
//! writes dirty mapped pages back as WRITE requests at `munmap` and at
//! every `close`, before those calls return, and the last ones arrive
//! before `release`. Each marks the copy pending again.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use fuser::{INodeNo, RenameFlags, TimeOrNow};

use super::client::Change;
use super::daemon::XcomFs;
use super::lease;
use super::nodes;
use super::own::{Own, Seed};
use super::shared::{errno_of, lock, Handle};
use super::wire::{Attr, FileFrame, Kind, SetTime};

type Errno = i32;

/// A name in a directory node.
type Named<'a> = (INodeNo, &'a [u8]);

/// A file `create` made and opened.
pub struct Made {
    pub id: u64,
    pub attr: Attr,
    pub ttl: Duration,
    pub handle: u64,
}

/// What a `setattr` asks for.
pub struct AttrChange {
    pub mode: Option<u32>,
    pub owner_change: bool,
    pub size: Option<u64>,
    pub atime: Option<TimeOrNow>,
    pub mtime: Option<TimeOrNow>,
    pub fh: Option<u64>,
}

impl XcomFs {
    /// The directory and the full path of `name` in node `parent`.
    fn child(&self, parent: INodeNo, name: &[u8]) -> Result<(Vec<u8>, Vec<u8>), Errno> {
        let (dir, _) = self.node(parent).ok_or(libc::ENOENT)?;
        let path = nodes::join(&dir, name);
        self.shared.ensure_writable(&path)?;
        Ok((dir, path))
    }

    fn ttl_in(&self, dir: &[u8]) -> Duration {
        lease::ttl(lock(&self.shared.leases).is_leased(dir))
    }

    pub(super) fn create_file(
        &self,
        parent: INodeNo,
        (name, mode, flags): (&[u8], u32, i32),
    ) -> Result<Made, Errno> {
        let (_, path) = self.child(parent, name)?;
        let exclusive = flags & libc::O_EXCL != 0;
        let call = self
            .shared
            .client
            .create(&path, (mode & 0o777, exclusive))?;
        let attr = attrs_of(call.next()?)?;
        drop(call);
        // Only a racing creator at home leaves content in a new file.
        let truncate = flags & libc::O_TRUNC != 0;
        let own = self.take_over(&path, (attr, truncate))?;
        let shown = own.attr();
        let handle = self.add_own_handle(own)?;
        let mut nodes = lock(&self.shared.nodes);
        let id = nodes.looked_up(path, shown);
        // A new file's pages can only come from this worker's writes.
        nodes.keep_pages(id, nodes::OWN_PAGES);
        drop(nodes);
        // The file is about to be pending, so the kernel keeps nothing of it.
        Ok(Made {
            id,
            attr: shown,
            ttl: lease::UNLEASED_TTL,
            handle,
        })
    }

    /// Makes `path` this worker's file, with home's content unless it is
    /// truncated or empty. A truncation is a change home has not seen.
    fn take_over(&self, path: &[u8], (attr, truncate): (Attr, bool)) -> Result<Arc<Own>, Errno> {
        let needs_content = !truncate && attr.validator.size > 0;
        let content = match needs_content {
            true => Some(self.shared.content(path, &attr.validator)?.0),
            false => None,
        };
        let seed = Seed {
            attr,
            content: content.as_ref(),
            dirty: truncate,
            writer: self.shared.client.writers.current(),
        };
        self.shared.take_over(path, seed)
    }

    fn add_own_handle(&self, own: Arc<Own>) -> Result<u64, Errno> {
        let file = own.open().map_err(errno_of)?;
        Ok(self.shared.add_handle(Handle {
            file: Arc::new(file),
            own: Some(own),
        }))
    }

    pub(super) fn open_write(&self, ino: INodeNo, flags: i32) -> Result<u64, Errno> {
        let (path, _) = self.node(ino).ok_or(libc::ENOENT)?;
        self.shared.ensure_writable(&path)?;
        let truncate = flags & libc::O_TRUNC != 0;
        let own = match self.shared.own_for_caller(&path)? {
            Some(own) => {
                own.lock().writer = self.shared.client.writers.current();
                if truncate {
                    own.set_len(0).map_err(errno_of)?;
                    self.shared.note_dirty(&own);
                }
                own
            }
            None => {
                let (attr, _) = self.fresh_attr(ino)?;
                if attr.kind != Kind::File {
                    return Err(libc::EISDIR);
                }
                self.take_over(&path, (attr, truncate))?
            }
        };
        self.add_own_handle(own)
    }

    pub(super) fn write_at(&self, fh: u64, (data, offset): (&[u8], u64)) -> Result<u32, Errno> {
        let handle = self.shared.handle(fh).ok_or(libc::EBADF)?;
        let own = handle.own.ok_or(libc::EBADF)?;
        let written = own
            .write_at(&handle.file, (data, offset))
            .map_err(errno_of)?;
        self.shared.note_dirty(&own);
        Ok(written as u32)
    }

    /// The handle's file was closed: with unsent writes it is now pending.
    pub(super) fn close_handle(&self, fh: u64) -> Result<(), Errno> {
        match self.shared.own_of(fh) {
            Some(own) => self.shared.note_closed(&own),
            None => Ok(()),
        }
    }

    /// Sends the handle's file home now if it has unsent writes.
    pub(super) fn put_handle(&self, fh: u64) -> Result<(), Errno> {
        match self.shared.own_of(fh) {
            Some(own) => self.shared.put(&own),
            None => Ok(()),
        }
    }

    /// `fallocate` mode 0 grows the file; the other modes are refused.
    pub(super) fn allocate(
        &self,
        fh: u64,
        (offset, length, mode): (u64, u64, i32),
    ) -> Result<(), Errno> {
        if mode != 0 {
            return Err(libc::EOPNOTSUPP);
        }
        let own = self.shared.own_of(fh).ok_or(libc::EBADF)?;
        own.reserve(offset + length).map_err(errno_of)?;
        self.shared.note_dirty(&own);
        Ok(())
    }

    pub(super) fn make_dir(
        &self,
        parent: INodeNo,
        (name, mode): (&[u8], u32),
    ) -> Result<(u64, Attr, Duration), Errno> {
        let (dir, path) = self.child(parent, name)?;
        let attr = attrs_of(self.shared.client.mkdir(&path, mode & 0o777)?.next()?)?;
        let id = lock(&self.shared.nodes).looked_up(path, attr);
        Ok((id, attr, self.ttl_in(&dir)))
    }

    /// Unlink or rmdir, by `kind`.
    pub(super) fn remove(&self, parent: INodeNo, (name, kind): (&[u8], Kind)) -> Result<(), Errno> {
        let (_, path) = self.child(parent, name)?;
        let _names = self.shared.changing_names();
        let call = match kind {
            Kind::File => self.shared.client.unlink(&path)?,
            Kind::Dir => self.shared.client.rmdir(&path)?,
        };
        match call.next()? {
            FileFrame::Done { .. } => {}
            _ => return Err(libc::EIO),
        }
        lock(&self.shared.own).unlink(&path);
        lock(&self.shared.nodes).unlink(&path);
        Ok(())
    }

    pub(super) fn move_entry(
        &self,
        (from, to): (Named<'_>, Named<'_>),
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return Err(libc::EINVAL);
        }
        let (_, from) = self.child(from.0, from.1)?;
        let (_, to) = self.child(to.0, to.1)?;
        // Put, then rename: home renames the content the worker wrote.
        let _names = self.shared.changing_names();
        self.shared.put_before_rename(&from)?;
        let noreplace = flags.contains(RenameFlags::RENAME_NOREPLACE);
        attrs_of(self.shared.client.rename((&from, &to), noreplace)?.next()?)?;
        lock(&self.shared.own).rename((&from, &to));
        lock(&self.shared.nodes).rename((&from, &to));
        Ok(())
    }

    pub(super) fn set_attr(&self, ino: INodeNo, change: AttrChange) -> Result<Attr, Errno> {
        if change.owner_change {
            return Err(libc::EPERM);
        }
        if change
            .mode
            .is_some_and(|m| m & (libc::S_ISUID | libc::S_ISGID) != 0)
        {
            return Err(libc::EPERM);
        }
        let (path, _) = self.node(ino).ok_or(libc::ENOENT)?;
        let own = change.fh.and_then(|fh| self.shared.own_of(fh));
        let mut own = own.or_else(|| self.shared.own_at(&path));
        if let Some(size) = change.size {
            self.shared.ensure_writable(&path)?;
            let target = match own.take() {
                Some(own) => own,
                None => self.take_over_node(ino, size == 0)?,
            };
            target.set_len(size).map_err(errno_of)?;
            self.shared.note_dirty(&target);
            own = Some(target);
        }
        let home = self.set_at_home(&path, (&change, own.as_deref()))?;
        match (own, home) {
            (Some(own), _) => Ok(own.attr()),
            (None, Some(attr)) => {
                lock(&self.shared.nodes).update(ino.0, attr);
                Ok(attr)
            }
            (None, None) => Ok(self.fresh_attr(ino)?.0),
        }
    }

    fn take_over_node(&self, ino: INodeNo, truncate: bool) -> Result<Arc<Own>, Errno> {
        let (path, _) = self.node(ino).ok_or(libc::ENOENT)?;
        let (attr, _) = self.fresh_attr(ino)?;
        if attr.kind != Kind::File {
            return Err(libc::EISDIR);
        }
        self.take_over(&path, (attr, truncate))
    }

    /// Mode and times are set at home, one round trip. Times on a file with
    /// unsent writes go after its put, which would otherwise reset them.
    fn set_at_home(
        &self,
        path: &[u8],
        (change, own): (&AttrChange, Option<&Own>),
    ) -> Result<Option<Attr>, Errno> {
        let wire = Change {
            mode: change.mode.map(|m| m & 0o777),
            atime: set_time(change.atime),
            mtime: set_time(change.mtime),
        };
        if wire.mode.is_none() && wire.atime == SetTime::Keep && wire.mtime == SetTime::Keep {
            return Ok(None);
        }
        self.shared.ensure_writable(path)?;
        if let Some(own) = own.filter(|_| wire.mtime != SetTime::Keep) {
            self.shared.put(own)?;
        }
        let attr = attrs_of(self.shared.client.set_attr(path, wire)?.next()?)?;
        if let Some(own) = own {
            let mut state = own.lock();
            state.mode = attr.mode;
            if wire.mtime != SetTime::Keep {
                state.mtime_ns = attr.validator.mtime_ns;
            }
        }
        Ok(Some(attr))
    }
}

fn attrs_of(reply: FileFrame) -> Result<Attr, Errno> {
    match reply {
        FileFrame::Attrs { attr, .. } => Ok(attr),
        _ => Err(libc::EIO),
    }
}

fn set_time(time: Option<TimeOrNow>) -> SetTime {
    match time {
        None => SetTime::Keep,
        Some(TimeOrNow::Now) => SetTime::Now,
        Some(TimeOrNow::SpecificTime(at)) => {
            let ns = match at.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i64,
                Err(e) => -(e.duration().as_nanos() as i64),
            };
            SetTime::At(ns)
        }
    }
}
