//! The admission cache, `$XDG_STATE_HOME/xcom/workers.json`: what `xcom
//! doctor` found for each sourced worker, and for how long that holds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::ssh;

/// A pass holds this long: toolchains on a worker may update nightly, and the
/// Hello check of each session catches the change in between.
pub const PASS_SECS: u64 = 24 * 60 * 60;

/// A failure holds a short while, so a box being fixed is tried again soon
/// and a box that is down is not asked at every run.
pub const FAIL_SECS: u64 = 10 * 60;

/// What an entry was judged against. A change in any of the three voids it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub host_key: String,
    /// sha256 of the xcom binary: the worker runs the same one.
    pub binary: String,
    /// sha256 of home's tool versions.
    pub toolchain: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum Outcome {
    Pass {
        /// Thread speed against home's from the reference compile; none
        /// when it failed and the spin probe is used.
        speed: Option<f64>,
    },
    Fail {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub identity: Identity,
    /// Seconds since the Unix epoch.
    pub at: u64,
    pub outcome: Outcome,
    /// The TLS endpoint that passed the connect-time gate, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tls_route: Option<TlsRoute>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct TlsRoute {
    pub address: String,
    pub port: u16,
    pub connect_us: u64,
}

impl Entry {
    pub fn new(identity: Identity, outcome: Outcome, now: u64) -> Self {
        Entry {
            identity,
            at: now,
            outcome,
            tls_route: None,
        }
    }

    fn lifetime(&self) -> u64 {
        match self.outcome {
            Outcome::Pass { .. } => PASS_SECS,
            Outcome::Fail { .. } => FAIL_SECS,
        }
    }

    /// True while the entry is young enough and describes this worker, this
    /// binary and this home.
    pub fn holds_for(&self, identity: &Identity, now: u64) -> bool {
        &self.identity == identity && now >= self.at && now - self.at < self.lifetime()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    workers: BTreeMap<String, Entry>,
}

impl Cache {
    /// The entry for `name` that still holds.
    pub fn lookup(&self, name: &str, identity: &Identity, now: u64) -> Option<&Entry> {
        self.workers
            .get(name)
            .filter(|entry| entry.holds_for(identity, now))
    }

    pub fn record(&mut self, name: &str, entry: Entry) {
        self.workers.insert(name.to_string(), entry);
    }

    pub fn void(&mut self, name: &str) -> bool {
        self.workers.remove(name).is_some()
    }
}

pub fn cache_path() -> Result<PathBuf> {
    Ok(ssh::state_dir()?.join("workers.json"))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The cache at `path`. A missing, unreadable or foreign file is an empty
/// cache: the cost of losing it is one doctor run per worker.
pub fn load(path: &Path) -> Cache {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static FILE_LOCK: Mutex<()> = Mutex::new(());

/// Writes through a temporary file and a rename, so a run that reads while
/// another writes sees one whole file.
pub fn save(path: &Path, cache: &Cache) -> Result<()> {
    let dir = path.parent().context("the cache path has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("workers.json.{}.{seq}", std::process::id()));
    let text = serde_json::to_string_pretty(cache).context("cannot encode the cache")?;
    std::fs::write(&temp, text).with_context(|| format!("cannot write {}", temp.display()))?;
    std::fs::rename(&temp, path).with_context(|| format!("cannot replace {}", path.display()))
}

/// Records one entry in the cache file without clobbering concurrent updates.
pub fn record_in_file(path: &Path, name: &str, entry: Entry) -> Result<()> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cache = load(path);
    cache.record(name, entry);
    save(path, &cache)
}

/// Drops `name` from the cache file, as a session does when a worker's
/// Hello does not match what was admitted.
pub fn void_in_file(path: &Path, name: &str) -> Result<()> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cache = load(path);
    match cache.void(name) {
        true => save(path, &cache),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            host_key: "ssh-ed25519 AAAA".into(),
            binary: "b1".into(),
            toolchain: "t1".into(),
        }
    }

    fn pass(at: u64) -> Entry {
        Entry::new(identity(), Outcome::Pass { speed: Some(0.78) }, at)
    }

    fn fail(at: u64) -> Entry {
        Entry::new(
            identity(),
            Outcome::Fail {
                reason: "rustc differs".into(),
            },
            at,
        )
    }

    #[test]
    fn a_pass_holds_for_24_hours_and_a_failure_for_10_minutes() {
        let id = identity();
        assert!(pass(1000).holds_for(&id, 1000 + PASS_SECS - 1));
        assert!(!pass(1000).holds_for(&id, 1000 + PASS_SECS));
        assert!(fail(1000).holds_for(&id, 1000 + FAIL_SECS - 1));
        assert!(!fail(1000).holds_for(&id, 1000 + FAIL_SECS));
    }

    #[test]
    fn a_changed_key_binary_or_toolchain_voids_the_entry() {
        let entry = pass(1000);
        let mut other = identity();
        other.host_key = "ssh-ed25519 BBBB".into();
        assert!(!entry.holds_for(&other, 1001));
        let mut other = identity();
        other.binary = "b2".into();
        assert!(!entry.holds_for(&other, 1001));
        let mut other = identity();
        other.toolchain = "t2".into();
        assert!(!entry.holds_for(&other, 1001));
        assert!(entry.holds_for(&identity(), 1001));
    }

    #[test]
    fn an_entry_from_the_future_does_not_hold() {
        assert!(!pass(5000).holds_for(&identity(), 4000));
    }

    #[test]
    fn a_cache_looks_up_by_name_and_voids_by_name() {
        let mut cache = Cache::default();
        cache.record("worker", pass(1000));
        assert!(cache.lookup("worker", &identity(), 1001).is_some());
        assert!(cache.lookup("elsewhere", &identity(), 1001).is_none());
        assert!(cache.void("worker"));
        assert!(!cache.void("worker"));
        assert!(cache.lookup("worker", &identity(), 1001).is_none());
    }

    #[test]
    fn the_file_round_trips_and_a_bad_file_is_an_empty_cache() {
        let dir = crate::private_dir::PrivateDir::create("adm").unwrap();
        let path = dir.path().join("xcom/workers.json");
        let mut cache = Cache::default();
        cache.record("worker", pass(1000));
        cache.record("laptop", fail(1000));
        save(&path, &cache).unwrap();
        let back = load(&path);
        assert_eq!(back.lookup("worker", &identity(), 1001), Some(&pass(1000)));
        assert_eq!(back.lookup("laptop", &identity(), 1001), Some(&fail(1000)));
        void_in_file(&path, "worker").unwrap();
        assert!(load(&path).lookup("worker", &identity(), 1001).is_none());
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).lookup("laptop", &identity(), 1001).is_none());
    }
}
