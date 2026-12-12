//! The file daemon's state and the questions it asks home. The FUSE
//! handlers and the stream reader both work through it.
//!
//! Rule 1, lazy put: a file this worker writes stays here, pending, until
//! something outside its writer could learn of it. It goes home whole
//! before the first of: a frame from its writer leaves the worker
//! (`put_writer`, which the agent calls), another spawn names it
//! (`own_for_caller`), it is renamed (`write`), 2 s pass since its close,
//! or pending bytes pass 1 GB (`sweep`). A file unlinked while pending
//! never crosses.
//!
//! A put runs on whichever thread triggers it, so it could reach the stream
//! after its writer's own unlink or rename of the file and bring the old
//! name back at home. `names` orders them: a put holds it shared, an unlink
//! or rename holds it exclusive across its round trip home.
//!
//! Lock order: `names` first; `own` before `leases`; `nodes` is never held
//! across either; `pending` is never held across a put.

use std::collections::HashMap;
use std::fs::File;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockWriteGuard};
use std::time::{Duration, Instant};

use crate::broker::files::exports::{self, Place};

use super::client::{Call, Client, Effect, Errno};
use super::content::{ContentCache, Filling, Stamp};
use super::lease::{LeaseTable, Lookup};
use super::nodes::{self, Nodes};
use super::own::{Own, OwnFiles, Seed};
use super::wire::{Attr, Entry, FileFrame, Kind, Lease, Listing, Root, Validator};
use crate::protocol::ProcId;

/// A name's attributes and whether a lease stands behind the answer.
pub struct Answer<T> {
    pub value: T,
    pub leased: bool,
}

/// A directory listing kept for one open directory handle.
pub type Snapshot = Vec<(Vec<u8>, u64, Kind)>;

/// An open file: the descriptor reads go to, and the worker's own copy
/// when the file is one it writes.
#[derive(Clone)]
pub struct Handle {
    pub file: Arc<File>,
    pub own: Option<Arc<Own>>,
}

/// Gets after which a changing file is reported as an I/O error.
const GET_ATTEMPTS: usize = 3;

/// A pending file goes home this long after its writer closed it.
pub const PENDING_FOR: Duration = Duration::from_secs(2);

/// Pending bytes above this go home, oldest close first.
const PENDING_BYTES: u64 = 1 << 30;

/// The export roots, for telling a writable path from a read-only one.
struct Roots {
    paths: Vec<Vec<u8>>,
    writable: Vec<bool>,
}

pub struct Shared {
    pub client: Client,
    pub leases: Mutex<LeaseTable>,
    pub nodes: Mutex<Nodes>,
    pub cache: ContentCache,
    pub own: Mutex<OwnFiles>,
    /// Own copies with writes home has not got, by copy id.
    pending: Mutex<HashMap<u64, Arc<Own>>>,
    names: RwLock<()>,
    /// Bytes the content cache and the own copies may hold together.
    cap: u64,
    roots: OnceLock<Roots>,
    files: Mutex<HashMap<u64, Handle>>,
    dirs: Mutex<HashMap<u64, Snapshot>>,
    next_handle: AtomicU64,
}

impl Shared {
    pub fn new(client: Client, (cache, cap): (ContentCache, u64)) -> std::io::Result<Self> {
        let own = OwnFiles::new(&cache.session_dir().join("own"))?;
        Ok(Shared {
            client,
            leases: Mutex::default(),
            nodes: Mutex::new(Nodes::new(nodes::synthetic_dir())),
            cache,
            own: Mutex::new(own),
            pending: Mutex::default(),
            names: RwLock::default(),
            cap,
            roots: OnceLock::new(),
            files: Mutex::default(),
            dirs: Mutex::default(),
            next_handle: AtomicU64::new(1),
        })
    }

    /// The entries of `dir`: from the lease, else from home.
    pub fn entries(&self, dir: &[u8]) -> Result<Answer<Vec<Entry>>, Errno> {
        if let Some(entries) = lock(&self.leases).listing(dir) {
            return Ok(Answer {
                value: entries,
                leased: true,
            });
        }
        let (lease, entries) = self.ask_listing(dir)?;
        Ok(Answer {
            value: entries,
            leased: lease != Lease::None && lock(&self.leases).is_leased(dir),
        })
    }

    /// The attributes of `name` in `dir`; `None` when it does not exist.
    /// A directory listed before is asked one name at a time, so a change
    /// in a large directory never costs its whole listing again.
    pub fn find(&self, dir: &[u8], name: &[u8]) -> Result<Answer<Option<Attr>>, Errno> {
        if let Some(answer) = self.find_own(dir, name) {
            return Ok(answer);
        }
        if let Some(answer) = self.find_leased(dir, name) {
            return Ok(answer);
        }
        let per_name = lock(&self.leases).asks_per_name(dir);
        let found = if per_name {
            self.ask_stat(&nodes::join(dir, name))?
        } else {
            let (_, entries) = self.ask_listing(dir)?;
            entries.into_iter().find(|e| e.name == name).map(|e| e.attr)
        };
        // The reader applied the reply before handing it over, so a second
        // look answers from the lease unless an invalidation came since.
        if let Some(answer) = self.find_leased(dir, name) {
            return Ok(answer);
        }
        Ok(Answer {
            value: found,
            leased: false,
        })
    }

    /// A pending file is answered with no lease, so the kernel keeps
    /// neither its entry nor its attributes and every caller asks here.
    fn find_own(&self, dir: &[u8], name: &[u8]) -> Option<Answer<Option<Attr>>> {
        let own = match self.own_for_caller(&nodes::join(dir, name)) {
            Ok(own) => own?,
            Err(_) => return None,
        };
        let pending = own.is_dirty();
        Some(Answer {
            value: Some(own.attr()),
            leased: !pending && lock(&self.leases).is_leased(dir),
        })
    }

    fn find_leased(&self, dir: &[u8], name: &[u8]) -> Option<Answer<Option<Attr>>> {
        let value = match lock(&self.leases).lookup(dir, name) {
            Lookup::Found(attr) => Some(attr),
            Lookup::Missing => None,
            Lookup::AskHome => return None,
        };
        Some(Answer {
            value,
            leased: true,
        })
    }

    fn ask_listing(&self, dir: &[u8]) -> Result<(Lease, Vec<Entry>), Errno> {
        match self.client.list(dir)?.next()? {
            FileFrame::Listing { listing, .. } => Ok((listing.lease, listing.entries)),
            _ => Err(libc::EIO),
        }
    }

    fn ask_stat(&self, path: &[u8]) -> Result<Option<Attr>, Errno> {
        match self.client.stat(path)?.next() {
            Ok(FileFrame::Attrs { attr, .. }) => Ok(Some(attr)),
            Ok(_) => Err(libc::EIO),
            Err(libc::ENOENT) => Ok(None),
            Err(errno) => Err(errno),
        }
    }

    /// Fails with EROFS unless `path` lies in a writable export. Asks home
    /// for the roots once.
    pub fn ensure_writable(&self, path: &[u8]) -> Result<(), Errno> {
        let roots = self.roots()?;
        match exports::locate(&roots.paths, path)? {
            Place::Inside { root, .. } if roots.writable[root] => Ok(()),
            _ => Err(libc::EROFS),
        }
    }

    fn roots(&self) -> Result<&Roots, Errno> {
        if let Some(roots) = self.roots.get() {
            return Ok(roots);
        }
        let list = match self.client.roots()?.next()? {
            FileFrame::RootList { roots, .. } => roots,
            _ => return Err(libc::EIO),
        };
        let (paths, writable) = list
            .into_iter()
            .map(|Root { path, writable }| (path, writable))
            .unzip();
        Ok(self.roots.get_or_init(|| Roots { paths, writable }))
    }

    /// An open file holding the content home has now, and its validator.
    /// `expected` comes from the listing; a cached copy under it is used.
    pub fn content(&self, path: &[u8], expected: &Validator) -> Result<(File, Validator), Errno> {
        if let Some(file) = self.cache.lookup(path, expected) {
            return Ok((file, *expected));
        }
        let mut last = libc::EIO;
        for _ in 0..GET_ATTEMPTS {
            match self.fetch(path) {
                Err(libc::EAGAIN) => last = libc::EAGAIN,
                other => {
                    self.enforce_cap();
                    return other;
                }
            }
        }
        Err(if last == libc::EAGAIN {
            libc::EIO
        } else {
            last
        })
    }

    fn fetch(&self, path: &[u8]) -> Result<(File, Validator), Errno> {
        let call = self.client.get(path)?;
        let stamp = match call.next()? {
            FileFrame::Content { attr, racy, .. } => Stamp {
                validator: attr.validator,
                racy,
            },
            _ => return Err(libc::EIO),
        };
        let mut filling = self.cache.fill(path, stamp).map_err(errno_of)?;
        receive(&call, &mut filling, stamp.validator.size)?;
        let file = filling.commit().map_err(errno_of)?;
        Ok((file, stamp.validator))
    }

    /// The worker's own copy of `path`, if it writes or wrote that file.
    pub fn own_at(&self, path: &[u8]) -> Option<Arc<Own>> {
        lock(&self.own).get(path)
    }

    /// The own copy of `path` as the current caller may see it: a copy
    /// pending for another writer goes home first, so the caller can learn
    /// of it only once home has it.
    pub fn own_for_caller(&self, path: &[u8]) -> Result<Option<Arc<Own>>, Errno> {
        let Some(own) = self.own_at(path) else {
            return Ok(None);
        };
        let writer = own.lock().writer;
        if own.is_dirty() && (writer.is_none() || writer != self.client.writers.current()) {
            self.put(&own)?;
        }
        Ok(Some(own))
    }

    /// Names in `dir` the current caller must not list: files pending for
    /// another writer.
    pub fn hidden_from_caller(&self, dir: &[u8]) -> Vec<Vec<u8>> {
        let pending: Vec<Arc<Own>> = lock(&self.pending).values().cloned().collect();
        if pending.is_empty() {
            return Vec::new();
        }
        let caller = self.client.writers.current();
        let hidden = pending.into_iter().filter_map(|own| {
            let state = own.lock();
            let path = state.path.as_deref()?;
            let (parent, name) = nodes::split(path)?;
            let theirs = state.writer.is_none() || state.writer != caller;
            (state.dirty && theirs && parent == dir).then(|| name.to_vec())
        });
        hidden.collect()
    }

    /// Makes `path` a file this worker writes, for the current caller.
    pub fn take_over(&self, path: &[u8], seed: Seed<'_>) -> Result<Arc<Own>, Errno> {
        lock(&self.nodes).forget_pages(path);
        let own = lock(&self.own).make(path, seed).map_err(errno_of)?;
        if own.is_dirty() {
            self.note_dirty(&own);
        }
        Ok(own)
    }

    /// The copy has writes home has not got.
    pub fn note_dirty(&self, own: &Arc<Own>) {
        lock(&self.pending).insert(own.id(), Arc::clone(own));
    }

    /// Its writer closed the copy. With no known writer, nobody can tell
    /// who may learn of it, so it goes home now.
    pub fn note_closed(&self, own: &Own) -> Result<(), Errno> {
        let mut state = own.lock();
        if !state.dirty {
            return Ok(());
        }
        if state.writer.is_none() {
            drop(state);
            return self.put(own);
        }
        state.closed_at.get_or_insert_with(Instant::now);
        Ok(())
    }

    /// Sends home every pending file of `writer`, before a frame of its
    /// leaves the worker.
    pub fn put_writer(&self, writer: ProcId) -> Result<(), Errno> {
        let theirs = self.pending_where(|state| state.writer == Some(writer));
        theirs.iter().try_for_each(|own| self.put(own))
    }

    /// Sends home what has been pending past `PENDING_FOR` since its close,
    /// then the oldest closes while pending bytes exceed `PENDING_BYTES`.
    /// Drops copies unlinked while pending: they never cross.
    pub fn sweep(&self) -> Result<(), Errno> {
        lock(&self.pending).retain(|_, own| own.lock().path.is_some());
        let due = self.pending_where(|s| s.closed_at.is_some_and(|t| t.elapsed() >= PENDING_FOR));
        due.iter().try_for_each(|own| self.put(own))?;
        let left = self.pending_where(|_| true);
        let mut bytes: u64 = left.iter().map(|own| own.size()).sum();
        // Keys read once: a key that changes during the sort is not a total
        // order, and the sort panics (seen on a Linux worker).
        let mut left: Vec<(Option<Instant>, Arc<Own>)> = left
            .into_iter()
            .map(|own| {
                let closed = own.lock().closed_at;
                (closed, own)
            })
            .collect();
        left.sort_by_key(|(closed, _)| closed.map(std::cmp::Reverse));
        while bytes > PENDING_BYTES {
            let Some((_, oldest)) = left.pop() else { break };
            bytes = bytes.saturating_sub(oldest.size());
            self.put(&oldest)?;
        }
        Ok(())
    }

    fn pending_where(&self, test: impl Fn(&super::own::OwnState) -> bool) -> Vec<Arc<Own>> {
        let pending = lock(&self.pending);
        let chosen = pending.values().filter(|own| test(&own.lock()));
        chosen.cloned().collect()
    }

    /// Holds every put off while a name changes at home (module comment).
    pub fn changing_names(&self) -> RwLockWriteGuard<'_, ()> {
        self.names.write().unwrap_or_else(|p| p.into_inner())
    }

    /// Puts every pending file at or below `from` before it is renamed.
    /// Call with `changing_names` held.
    pub fn put_before_rename(&self, from: &[u8]) -> Result<(), Errno> {
        let moving =
            self.pending_where(|s| s.path.as_deref().is_some_and(|p| nodes::is_within(p, from)));
        moving.iter().try_for_each(|own| self.put_now(own))
    }

    /// Sends the copy home if it changed since the last put (rule 1).
    pub fn put(&self, own: &Own) -> Result<(), Errno> {
        let _names = self.names.read().unwrap_or_else(|p| p.into_inner());
        self.put_now(own)
    }

    fn put_now(&self, own: &Own) -> Result<(), Errno> {
        let mut state = own.lock();
        let Some(path) = state.path.clone().filter(|_| state.dirty) else {
            return Ok(());
        };
        let file = own.open().map_err(errno_of)?;
        let began = Instant::now();
        let writer = state.writer;
        let bytes = self.client.put(&path, (state.mode, &file), writer)?;
        state.dirty = false;
        state.closed_at = None;
        drop(state);
        self.client
            .writers
            .add_put(writer, (bytes, began.elapsed()));
        lock(&self.pending).remove(&own.id());
        lock(&self.own).note_put(own, bytes);
        self.enforce_cap();
        Ok(())
    }

    /// Keeps the content cache and the own copies under the cap. The cache
    /// gives way first: own copies spare a round trip on every read.
    pub fn enforce_cap(&self) {
        let own_bytes = lock(&self.own).bytes();
        self.cache.trim(self.cap.saturating_sub(own_bytes));
        if own_bytes <= self.cap {
            return;
        }
        let evicted = lock(&self.own).evict_to(self.cap);
        let mut leases = lock(&self.leases);
        for path in evicted {
            if let Some((dir, name)) = nodes::split(&path) {
                leases.forget_name(dir, name);
            }
        }
    }

    /// Applies what a reply means for the lease table, on the reader.
    pub fn apply_effect(&self, effect: Effect, reply: &FileFrame) {
        let mut leases = lock(&self.leases);
        match (effect, reply) {
            (Effect::List { dir }, FileFrame::Listing { listing, .. }) => {
                leases.install(&dir, listing)
            }
            (Effect::Entry { path }, FileFrame::Attrs { attr, .. }) => {
                leases.set(entry(&path), *attr)
            }
            (Effect::Entry { path }, FileFrame::Failed { errno, .. }) if *errno == libc::ENOENT => {
                let (dir, name) = entry(&path);
                leases.remove(dir, name);
            }
            (Effect::NewDir { path }, FileFrame::Attrs { attr, lease, .. }) => {
                leases.set(entry(&path), *attr);
                if *lease != Lease::None {
                    let empty = Listing {
                        lease: *lease,
                        entries: Vec::new(),
                    };
                    leases.install(&path, &empty);
                }
            }
            (Effect::Removed { path }, FileFrame::Done { .. }) => {
                let (dir, name) = entry(&path);
                leases.remove(dir, name);
                leases.drop_subtree(&path);
            }
            (Effect::Moved { from, to }, FileFrame::Attrs { attr, .. }) => {
                let (dir, name) = entry(&from);
                leases.remove(dir, name);
                leases.drop_subtree(&from);
                leases.drop_subtree(&to);
                leases.set(entry(&to), *attr);
            }
            _ => {}
        }
    }

    pub fn add_handle(&self, handle: Handle) -> u64 {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        lock(&self.files).insert(id, handle);
        id
    }

    /// Handle `id`, shared out of the table so its IO holds no lock.
    pub fn handle(&self, id: u64) -> Option<Handle> {
        lock(&self.files).get(&id).cloned()
    }

    /// The own copy behind handle `id`, if it is one.
    pub fn own_of(&self, id: u64) -> Option<Arc<Own>> {
        lock(&self.files).get(&id).and_then(|h| h.own.clone())
    }

    pub fn drop_handle(&self, id: u64) -> Option<Handle> {
        lock(&self.files).remove(&id)
    }

    pub fn add_dir(&self, snapshot: Snapshot) -> u64 {
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        lock(&self.dirs).insert(handle, snapshot);
        handle
    }

    pub fn with_dir<T>(&self, handle: u64, use_dir: impl FnOnce(&Snapshot) -> T) -> Option<T> {
        lock(&self.dirs).get(&handle).map(use_dir)
    }

    pub fn drop_dir(&self, handle: u64) {
        lock(&self.dirs).remove(&handle);
    }
}

/// The directory and name of `path`; the root names nothing in itself.
fn entry(path: &[u8]) -> (&[u8], &[u8]) {
    nodes::split(path).unwrap_or((b"/", b""))
}

fn receive(call: &Call<'_>, filling: &mut Filling<'_>, size: u64) -> Result<(), Errno> {
    let mut got = 0u64;
    while got < size {
        match call.next()? {
            FileFrame::Chunk { bytes, .. } => {
                got += bytes.len() as u64;
                filling.write(&bytes).map_err(errno_of)?;
            }
            _ => return Err(libc::EIO),
        }
    }
    if got == size {
        Ok(())
    } else {
        Err(libc::EIO)
    }
}

pub fn errno_of(e: std::io::Error) -> Errno {
    e.raw_os_error().unwrap_or(libc::EIO)
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;
    use crate::sink::FrameSink;
    use std::io::Write;

    /// A stream the test reads back as the paths of the puts on it.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn puts(&self) -> Vec<String> {
            let bytes = std::mem::take(&mut *lock(&self.0));
            let mut reader = bytes.as_slice();
            let frames = std::iter::from_fn(|| crate::protocol::read_frame(&mut reader).unwrap());
            let puts = frames.filter_map(|f| match f {
                crate::protocol::Frame::File(FileFrame::Put { path, .. }) => {
                    Some(String::from_utf8(path).unwrap())
                }
                _ => None,
            });
            puts.collect()
        }
    }

    fn shared_in(dir: &PrivateDir) -> (Shared, Captured) {
        let captured = Captured::default();
        let client = Client::new(FrameSink::new(captured.clone()), Arc::default());
        let cache = ContentCache::open(dir.path()).unwrap();
        (Shared::new(client, (cache, u64::MAX)).unwrap(), captured)
    }

    /// A closed file of `writer` with one write, as the write path leaves it.
    fn written(shared: &Shared, (path, writer): (&str, Option<ProcId>)) -> Arc<Own> {
        let validator = Validator {
            ino: 1,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        };
        let attr = Attr {
            kind: Kind::File,
            mode: 0o644,
            nlink: 1,
            validator,
        };
        let seed = Seed {
            attr,
            content: None,
            dirty: false,
            writer,
        };
        let own = shared.take_over(path.as_bytes(), seed).unwrap();
        own.write_at(&own.open().unwrap(), (b"bytes", 0)).unwrap();
        shared.note_dirty(&own);
        shared.note_closed(&own).unwrap();
        own
    }

    #[test]
    fn a_writers_frame_puts_only_its_own_pending_files() {
        let dir = PrivateDir::create("shared-test").unwrap();
        let (shared, captured) = shared_in(&dir);
        written(&shared, ("/t/a", Some(1)));
        written(&shared, ("/t/b", Some(2)));
        assert!(captured.puts().is_empty(), "a close alone puts nothing");
        shared.put_writer(1).unwrap();
        assert_eq!(captured.puts(), ["/t/a"]);
        shared.put_writer(1).unwrap();
        assert!(captured.puts().is_empty(), "a file goes home once");
    }

    #[test]
    fn an_unknown_writers_file_goes_home_at_close() {
        let dir = PrivateDir::create("shared-test").unwrap();
        let (shared, captured) = shared_in(&dir);
        written(&shared, ("/t/u", None));
        assert_eq!(captured.puts(), ["/t/u"]);
    }

    #[test]
    fn another_caller_naming_a_pending_file_puts_it_first() {
        let dir = PrivateDir::create("shared-test").unwrap();
        let (shared, captured) = shared_in(&dir);
        written(&shared, ("/t/a", Some(1)));
        assert_eq!(shared.hidden_from_caller(b"/t"), [b"a".to_vec()]);
        assert!(shared.own_for_caller(b"/t/a").unwrap().is_some());
        assert_eq!(captured.puts(), ["/t/a"]);
        assert!(shared.hidden_from_caller(b"/t").is_empty());
    }

    #[test]
    fn the_sweep_puts_a_file_closed_long_enough_and_drops_an_unlinked_one() {
        let dir = PrivateDir::create("shared-test").unwrap();
        let (shared, captured) = shared_in(&dir);
        let old = written(&shared, ("/t/old", Some(1)));
        written(&shared, ("/t/new", Some(1)));
        written(&shared, ("/t/gone", Some(1)));
        old.lock().closed_at = Instant::now().checked_sub(PENDING_FOR);
        lock(&shared.own).unlink(b"/t/gone");
        shared.sweep().unwrap();
        assert_eq!(captured.puts(), ["/t/old"]);
        shared.put_writer(1).unwrap();
        assert_eq!(
            captured.puts(),
            ["/t/new"],
            "the unlinked file never crosses"
        );
    }
}
