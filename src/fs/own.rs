//! Files this worker wrote (rule 1). Writes land in a local copy, which
//! stays pending until something outside its writer could learn of it
//! (`shared`); then home gets the whole file. Every process on the worker
//! reads the local copy, so a file written here never crosses the link
//! back. A copy lasts until the file is removed, renamed over, changed at
//! home, or evicted under the cache cap once home has it and nothing holds
//! it open.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::protocol::ProcId;

use super::lru::Lru;
use super::nodes;
use super::wire::{Attr, Kind, Validator};

/// One written file: its local copy and what the worker shows for it.
/// It holds no descriptor: a build writes thousands of files, and only
/// the open handles keep theirs.
pub struct Own {
    backing: PathBuf,
    id: u64,
    state: Mutex<OwnState>,
}

pub struct OwnState {
    /// Home's path; `None` once the name is gone.
    pub path: Option<Vec<u8>>,
    pub mode: u32,
    /// Home's inode when the worker took the file over. It keeps the
    /// kernel's node for the path while the copy lasts.
    pub ino: u64,
    pub mtime_ns: i64,
    /// Written since home last got it.
    pub dirty: bool,
    /// The placed process that writes it; `None` when the writer is unknown.
    pub writer: Option<ProcId>,
    /// When its writer last closed it with unsent writes; a write clears it.
    pub closed_at: Option<Instant>,
}

/// How a copy starts: home's attributes, and whether home's content must
/// be copied in (`None` for a new or truncated file).
pub struct Seed<'a> {
    pub attr: Attr,
    pub content: Option<&'a File>,
    pub dirty: bool,
    pub writer: Option<ProcId>,
}

pub struct OwnFiles {
    dir: PathBuf,
    by_path: HashMap<Vec<u8>, u64>,
    by_id: HashMap<u64, Arc<Own>>,
    /// Bytes of each copy as of its last put.
    lru: Lru<u64>,
    next: u64,
}

impl Own {
    pub fn lock(&self) -> MutexGuard<'_, OwnState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_dirty(&self) -> bool {
        self.lock().dirty
    }

    /// Bytes in the local copy now.
    pub fn size(&self) -> u64 {
        std::fs::metadata(&self.backing).map_or(0, |m| m.len())
    }

    /// Whether home has this copy's content, without waiting: the stream
    /// reader must never block on a put, so a put in progress counts as
    /// unsent.
    pub fn is_clean_now(&self) -> bool {
        self.state.try_lock().is_ok_and(|state| !state.dirty)
    }

    pub fn attr(&self) -> Attr {
        let size = std::fs::metadata(&self.backing).map_or(0, |m| m.len());
        let state = self.lock();
        Attr {
            kind: Kind::File,
            mode: state.mode,
            nlink: 1,
            validator: Validator {
                ino: state.ino,
                size,
                mtime_ns: state.mtime_ns,
                ctime_ns: state.mtime_ns,
            },
        }
    }

    /// Opens the copy for reading and writing.
    pub fn open(&self) -> io::Result<File> {
        File::options().read(true).write(true).open(&self.backing)
    }

    /// Writes through `file`, a descriptor `open` gave.
    pub fn write_at(&self, file: &File, (data, offset): (&[u8], u64)) -> io::Result<usize> {
        let mut state = self.lock();
        file.write_all_at(data, offset)?;
        state.dirty = true;
        state.closed_at = None;
        state.mtime_ns = now_ns();
        Ok(data.len())
    }

    pub fn set_len(&self, len: u64) -> io::Result<()> {
        let mut state = self.lock();
        self.open()?.set_len(len)?;
        state.dirty = true;
        state.closed_at = None;
        state.mtime_ns = now_ns();
        Ok(())
    }

    /// Extends the copy to `len` if it is shorter, as `fallocate` does.
    pub fn reserve(&self, len: u64) -> io::Result<()> {
        if std::fs::metadata(&self.backing)?.len() < len {
            self.set_len(len)?;
        }
        Ok(())
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.backing);
    }
}

impl OwnFiles {
    /// Copies live in `dir`, which belongs to this session.
    pub fn new(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(OwnFiles {
            dir: dir.to_path_buf(),
            by_path: HashMap::new(),
            by_id: HashMap::new(),
            lru: Lru::default(),
            next: 1,
        })
    }

    /// Takes over `path`, replacing any copy it had.
    pub fn make(&mut self, path: &[u8], seed: Seed<'_>) -> io::Result<Arc<Own>> {
        let id = self.next;
        self.next += 1;
        let backing = self.dir.join(id.to_string());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&backing)?;
        if let Some(mut content) = seed.content {
            io::copy(&mut content, &mut file)?;
        }
        let state = OwnState {
            path: Some(path.to_vec()),
            mode: seed.attr.mode,
            ino: seed.attr.validator.ino,
            mtime_ns: if seed.dirty {
                now_ns()
            } else {
                seed.attr.validator.mtime_ns
            },
            dirty: seed.dirty,
            writer: seed.writer,
            closed_at: None,
        };
        drop(file);
        let own = Arc::new(Own {
            backing,
            id,
            state: Mutex::new(state),
        });
        self.unlink(path);
        self.by_path.insert(path.to_vec(), id);
        self.by_id.insert(id, Arc::clone(&own));
        self.lru.set(id, seed.attr.validator.size);
        Ok(own)
    }

    pub fn get(&mut self, path: &[u8]) -> Option<Arc<Own>> {
        let id = *self.by_path.get(path)?;
        self.lru.touch(&id);
        self.by_id.get(&id).cloned()
    }

    /// The name is gone. Descriptors still open keep the copy; a later
    /// close puts nothing.
    pub fn unlink(&mut self, path: &[u8]) -> bool {
        let Some(id) = self.by_path.remove(path) else {
            return false;
        };
        self.lru.remove(&id);
        if let Some(own) = self.by_id.remove(&id) {
            own.lock().path = None;
        }
        true
    }

    /// `from` was renamed to `to`, with everything below it.
    pub fn rename(&mut self, (from, to): (&[u8], &[u8])) {
        self.unlink(to);
        let moved: Vec<(Vec<u8>, u64)> = self
            .by_path
            .iter()
            .filter(|(path, _)| nodes::is_within(path, from))
            .map(|(path, id)| (path.clone(), *id))
            .collect();
        for (old, id) in moved {
            let new = nodes::rebase(&old, (from, to));
            self.by_path.remove(&old);
            if let Some(own) = self.by_id.get(&id) {
                own.lock().path = Some(new.clone());
            }
            self.by_path.insert(new, id);
        }
    }

    /// Records the size home got in a put.
    pub fn note_put(&mut self, own: &Own, bytes: u64) {
        if self.by_id.contains_key(&own.id) {
            self.lru.set(own.id, bytes);
        }
    }

    pub fn bytes(&self) -> u64 {
        self.lru.total()
    }

    /// Drops the least recently used copies that home already has and
    /// nothing holds open, until at most `limit` bytes are left. Returns
    /// their paths: the worker no longer knows what home holds there.
    pub fn evict_to(&mut self, limit: u64) -> Vec<Vec<u8>> {
        let mut evicted = Vec::new();
        for id in self.lru.oldest_first() {
            if self.lru.total() <= limit {
                break;
            }
            let Some(own) = self.by_id.get(&id) else {
                continue;
            };
            let state = own.lock();
            // The map holds one reference; any other is an open handle.
            if state.dirty || Arc::strong_count(own) > 1 {
                continue;
            }
            let path = state.path.clone();
            drop(state);
            if let Some(path) = path {
                self.unlink(&path);
                evicted.push(path);
            }
        }
        evicted
    }
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;
    use std::io::Read;

    fn attr(size: u64) -> Attr {
        Attr {
            kind: Kind::File,
            mode: 0o644,
            nlink: 1,
            validator: Validator {
                ino: 9,
                size,
                mtime_ns: 1,
                ctime_ns: 1,
            },
        }
    }

    fn fresh(attr: Attr) -> Seed<'static> {
        Seed {
            attr,
            content: None,
            dirty: false,
            writer: None,
        }
    }

    fn text(own: &Own) -> String {
        let mut text = String::new();
        own.open().unwrap().read_to_string(&mut text).unwrap();
        text
    }

    #[test]
    fn a_copy_takes_writes_and_follows_renames() {
        let dir = PrivateDir::create("own-test").unwrap();
        let mut files = OwnFiles::new(dir.path()).unwrap();
        let own = files.make(b"/p/d/a.tmp", fresh(attr(0))).unwrap();
        own.write_at(&own.open().unwrap(), (b"hello", 0)).unwrap();
        assert!(own.lock().dirty);
        assert_eq!(own.attr().validator.size, 5);
        files.rename((&b"/p/d"[..], &b"/p/e"[..]));
        assert!(files.get(b"/p/d/a.tmp").is_none());
        let moved = files.get(b"/p/e/a.tmp").unwrap();
        assert_eq!(moved.lock().path.as_deref(), Some(&b"/p/e/a.tmp"[..]));
        assert_eq!(text(&moved), "hello");
    }

    #[test]
    fn an_unlinked_copy_keeps_its_bytes_for_open_handles_only() {
        let dir = PrivateDir::create("own-test").unwrap();
        let mut files = OwnFiles::new(dir.path()).unwrap();
        let own = files.make(b"/p/a", fresh(attr(0))).unwrap();
        own.write_at(&own.open().unwrap(), (b"x", 0)).unwrap();
        assert!(files.unlink(b"/p/a"));
        assert_eq!(own.lock().path, None);
        assert!(files.get(b"/p/a").is_none());
        let backing = own.backing.clone();
        drop(own);
        assert!(!backing.exists(), "the last handle removes the copy");
    }

    /// A build leaves thousands of written files; the bench's 2000-file
    /// directory ran the worker out of descriptors when each copy kept one.
    #[test]
    fn copies_hold_no_descriptors() {
        let open_fds = || std::fs::read_dir("/proc/self/fd").unwrap().count();
        let dir = PrivateDir::create("own-test").unwrap();
        let mut files = OwnFiles::new(dir.path()).unwrap();
        let before = open_fds();
        for i in 0..3000 {
            let path = format!("/p/deps/f{i}");
            files.make(path.as_bytes(), fresh(attr(0))).unwrap();
        }
        assert!(open_fds() < before + 100, "{} descriptors open", open_fds());
    }

    #[test]
    fn eviction_takes_only_clean_copies_nobody_holds() {
        let dir = PrivateDir::create("own-test").unwrap();
        let mut files = OwnFiles::new(dir.path()).unwrap();
        let held = files.make(b"/p/held", fresh(attr(10))).unwrap();
        let dirty = files.make(b"/p/dirty", fresh(attr(10))).unwrap();
        dirty.write_at(&dirty.open().unwrap(), (b"d", 0)).unwrap();
        drop(dirty);
        drop(files.make(b"/p/clean", fresh(attr(10))).unwrap());
        assert_eq!(files.bytes(), 30);
        assert_eq!(files.evict_to(0), [b"/p/clean".to_vec()]);
        assert!(files.get(b"/p/held").is_some());
        assert!(files.get(b"/p/dirty").is_some());
        drop(held);
    }
}
