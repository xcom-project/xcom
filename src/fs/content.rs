//! Whole-file content cache under `~/.cache/xcom/content`, keyed by home's
//! path and validator. Entries persist across sessions, except racy ones:
//! content whose ctime was too recent for the validator to tell a later
//! write apart lives only in this session's directory (git's racy-clean
//! rule, applied to a cache).
//!
//! The cache keeps its bytes under a cap by dropping the least recently
//! used paths, every validator of a path together.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use super::lru::Lru;
use super::wire::Validator;

/// Prefix of a content still being written.
const FILL_PREFIX: &str = ".fill-";
/// Prefix of a session's own directory.
const SESSION_PREFIX: &str = "session-";

/// How home stamped a content: its validator, and whether it is racy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub validator: Validator,
    pub racy: bool,
}

pub struct ContentCache {
    lasting: PathBuf,
    session: PathBuf,
    /// Path directories, oldest use first, with the bytes under each.
    index: Mutex<Lru<PathBuf>>,
}

/// A content being written. `commit` moves it into place.
pub struct Filling<'a> {
    cache: &'a ContentCache,
    file: File,
    temp: PathBuf,
    dest: PathBuf,
    bytes: u64,
}

impl ContentCache {
    pub fn open(root: &Path) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let session = format!("{SESSION_PREFIX}{}-{nanos}", std::process::id());
        let cache = ContentCache {
            lasting: root.join("content"),
            session: root.join(session),
            index: Mutex::default(),
        };
        private_dirs(&cache.lasting)?;
        remove_dead_sessions(root);
        private_dirs(&cache.session)?;
        *cache.lock() = index_of(&cache.lasting);
        Ok(cache)
    }

    /// The default root: `$XDG_CACHE_HOME/xcom`, else `~/.cache/xcom`.
    pub fn default_root() -> Option<PathBuf> {
        let xdg = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
        let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache"));
        xdg.or(home).map(|base| base.join("xcom"))
    }

    /// The session's own directory, removed when the cache is dropped.
    pub fn session_dir(&self) -> &Path {
        &self.session
    }

    pub fn lookup(&self, path: &[u8], v: &Validator) -> Option<File> {
        [&self.lasting, &self.session].iter().find_map(|base| {
            let file = File::open(base.join(entry_key(path, v))).ok()?;
            self.lock().touch(&base.join(path_key(path)));
            Some(file)
        })
    }

    pub fn fill(&self, path: &[u8], stamp: Stamp) -> io::Result<Filling<'_>> {
        let base = if stamp.racy {
            &self.session
        } else {
            &self.lasting
        };
        let dest = base.join(entry_key(path, &stamp.validator));
        let dir = dest.parent().unwrap_or(base);
        private_dirs(dir)?;
        // Newest now, so trimming during the fill does not pick this path.
        self.lock().add(dir.to_path_buf(), 0);
        let temp = dir.join(format!("{FILL_PREFIX}{}-{}", std::process::id(), unique()));
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temp)?;
        Ok(Filling {
            cache: self,
            file,
            temp,
            dest,
            bytes: 0,
        })
    }

    /// Drops every content cached for `path`.
    pub fn evict(&self, path: &[u8]) {
        for base in [&self.lasting, &self.session] {
            let dir = base.join(path_key(path));
            self.lock().remove(&dir);
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn bytes(&self) -> u64 {
        self.lock().total()
    }

    /// Drops the least recently used paths until at most `limit` bytes are
    /// left. A file open elsewhere stays readable after its removal.
    pub fn trim(&self, limit: u64) {
        let mut index = self.lock();
        for dir in index.oldest_first() {
            if index.total() <= limit {
                return;
            }
            index.remove(&dir);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Lru<PathBuf>> {
        self.index.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for ContentCache {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.session);
    }
}

impl Filling<'_> {
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    /// After the rename, the drop finds no temporary file to remove.
    pub fn commit(self) -> io::Result<File> {
        fs::rename(&self.temp, &self.dest)?;
        if let Some(dir) = self.dest.parent() {
            self.cache.lock().add(dir.to_path_buf(), self.bytes);
        }
        self.file.try_clone()
    }
}

impl Drop for Filling<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp);
    }
}

/// The lasting entries a past session left, oldest use first by mtime.
/// Fills a crashed session left behind are removed.
fn index_of(lasting: &Path) -> Lru<PathBuf> {
    let mut found = Vec::new();
    for dir in read_dir_paths(lasting) {
        let mut bytes = 0;
        let mut newest = UNIX_EPOCH;
        for file in read_dir_paths(&dir) {
            let is_fill = file
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(FILL_PREFIX));
            match fs::metadata(&file) {
                Ok(_) if is_fill => drop(fs::remove_file(&file)),
                Ok(meta) => {
                    bytes += meta.len();
                    newest = newest.max(meta.modified().unwrap_or(UNIX_EPOCH));
                }
                Err(_) => {}
            }
        }
        found.push((newest, dir, bytes));
    }
    found.sort();
    let mut index = Lru::default();
    for (_, dir, bytes) in found {
        index.set(dir, bytes);
    }
    index
}

/// Session directories whose process is gone: racy content nobody owns.
fn remove_dead_sessions(root: &Path) {
    for dir in read_dir_paths(root) {
        let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
        let pid = name
            .as_deref()
            .and_then(|n| n.strip_prefix(SESSION_PREFIX))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<i32>().ok());
        let alive = pid
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|pid| {
                !matches!(
                    rustix::process::test_kill_process(pid),
                    Err(rustix::io::Errno::SRCH)
                )
            });
        if pid.is_some() && !alive {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn read_dir_paths(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).collect()
}

fn private_dirs(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn entry_key(path: &[u8], v: &Validator) -> PathBuf {
    Path::new(&path_key(path)).join(validator_key(v))
}

/// FNV-1a over the path bytes. Two paths that collide share a directory,
/// and their entries still differ by validator.
fn path_key(path: &[u8]) -> String {
    let hash = path.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{hash:016x}")
}

fn validator_key(v: &Validator) -> String {
    format!("{:x}-{:x}-{}-{}", v.ino, v.size, v.mtime_ns, v.ctime_ns)
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn v(mtime_ns: i64) -> Validator {
        Validator {
            ino: 3,
            size: 2,
            mtime_ns,
            ctime_ns: mtime_ns,
        }
    }

    fn scratch() -> crate::private_dir::PrivateDir {
        crate::private_dir::PrivateDir::create("content-test").unwrap()
    }

    fn store_at(cache: &ContentCache, (path, validator, racy): (&[u8], Validator, bool)) {
        let stamp = Stamp { validator, racy };
        let mut filling = cache.fill(path, stamp).unwrap();
        let text = format!("v{}", validator.mtime_ns);
        filling.write(text.as_bytes()).unwrap();
        filling.commit().unwrap();
    }

    fn store(cache: &ContentCache, stamp: (Validator, bool)) {
        store_at(cache, (&b"/p/a"[..], stamp.0, stamp.1));
    }

    fn read(file: Option<File>) -> Option<String> {
        let mut text = String::new();
        file?.read_to_string(&mut text).unwrap();
        Some(text)
    }

    #[test]
    fn content_is_served_only_under_its_validator() {
        let dir = scratch();
        let cache = ContentCache::open(dir.path()).unwrap();
        store(&cache, (v(1), false));
        assert_eq!(read(cache.lookup(b"/p/a", &v(1))).as_deref(), Some("v1"));
        assert!(cache.lookup(b"/p/a", &v(2)).is_none());
        assert!(cache.lookup(b"/p/b", &v(1)).is_none());
    }

    #[test]
    fn eviction_drops_every_validator_of_a_path() {
        let dir = scratch();
        let cache = ContentCache::open(dir.path()).unwrap();
        store(&cache, (v(1), false));
        store(&cache, (v(2), true));
        cache.evict(b"/p/a");
        assert!(cache.lookup(b"/p/a", &v(1)).is_none());
        assert!(cache.lookup(b"/p/a", &v(2)).is_none());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn racy_content_does_not_outlive_its_session() {
        let dir = scratch();
        let first = ContentCache::open(dir.path()).unwrap();
        store(&first, (v(1), false));
        store(&first, (v(2), true));
        assert_eq!(read(first.lookup(b"/p/a", &v(2))).as_deref(), Some("v2"));
        drop(first);
        let second = ContentCache::open(dir.path()).unwrap();
        assert_eq!(read(second.lookup(b"/p/a", &v(1))).as_deref(), Some("v1"));
        assert!(second.lookup(b"/p/a", &v(2)).is_none());
        assert_eq!(second.bytes(), 2, "the lasting entry is counted again");
    }

    #[test]
    fn trimming_drops_the_least_recently_used_paths_first() {
        let dir = scratch();
        let cache = ContentCache::open(dir.path()).unwrap();
        store_at(&cache, (&b"/p/old"[..], v(1), false));
        store_at(&cache, (&b"/p/used"[..], v(1), false));
        store_at(&cache, (&b"/p/new"[..], v(1), false));
        assert!(cache.lookup(b"/p/used", &v(1)).is_some());
        assert_eq!(cache.bytes(), 6);
        cache.trim(4);
        assert!(cache.lookup(b"/p/old", &v(1)).is_none());
        assert!(cache.lookup(b"/p/new", &v(1)).is_some());
        assert!(cache.lookup(b"/p/used", &v(1)).is_some());
        assert_eq!(cache.bytes(), 4);
    }

    #[test]
    fn an_unfinished_fill_leaves_nothing() {
        let dir = scratch();
        let cache = ContentCache::open(dir.path()).unwrap();
        let stamp = Stamp {
            validator: v(1),
            racy: false,
        };
        let mut filling = cache.fill(b"/p/a", stamp).unwrap();
        filling.write(b"half").unwrap();
        drop(filling);
        assert!(cache.lookup(b"/p/a", &v(1)).is_none());
        let leftovers = fs::read_dir(cache.lasting.join(path_key(b"/p/a"))).unwrap();
        assert_eq!(leftovers.count(), 0);
    }
}
