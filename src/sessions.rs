//! Session directories on a worker, under `~/.cache/xcom/sessions`. A live
//! agent holds a lock on `lock` in its own directory for as long as it runs,
//! so a directory whose lock is free belongs to an agent that died: killed,
//! fenced, or cut off with its mount still in place. The next agent on the
//! box removes it, unmounting first, and never descends into a mount.

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use rustix::fs::{flock, FlockOperation};

const LOCK: &str = "lock";

/// A directory with no lock file was made by a session whose agent never
/// started. Its home side may still be starting the agent, so it is left
/// alone this long.
const UNCLAIMED_GRACE: Duration = Duration::from_secs(3600);

/// The lock on this agent's own session directory, held until drop.
pub struct Claim {
    _lock: File,
}

/// Takes the lock on `dir`, which must be this agent's own directory.
///
/// `lock` appears already locked: it is locked under a private name and then
/// linked into place. Created and then locked, it would stand free for an
/// instant, and an agent of another run sweeping the same root would take it
/// for a dead session's and remove the directory.
pub fn claim(dir: &Path) -> io::Result<Claim> {
    let private = dir.join(format!("{LOCK}.{}", std::process::id()));
    let lock = File::options()
        .create_new(true)
        .write(true)
        .open(&private)?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    let linked = std::fs::hard_link(&private, dir.join(LOCK));
    std::fs::remove_file(&private)?;
    match linked {
        Ok(()) => Ok(Claim { _lock: lock }),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => claim_existing(dir),
        Err(e) => Err(e),
    }
}

/// Locks a `lock` that is already in place. One that exists was linked in
/// locked, so it has no free instant.
fn claim_existing(dir: &Path) -> io::Result<Claim> {
    let lock = File::options().write(true).open(dir.join(LOCK))?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    Ok(Claim { _lock: lock })
}

/// Removes every stale sibling of `own` under `root`. Returns the
/// directories removed, and prints why any stale one was kept.
pub fn remove_stale(root: &Path, own: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let siblings = entries.flatten().map(|e| e.path()).filter(|p| p != own);
    siblings.filter(|dir| remove_if_stale(dir)).collect()
}

fn remove_if_stale(dir: &Path) -> bool {
    let Some(_held) = stale_lock(dir) else {
        return false;
    };
    for mount in mounts_under(dir) {
        unmount(&mount);
    }
    let left = mounts_under(dir);
    if !left.is_empty() {
        eprintln!(
            "xcom: worker: keeping stale {}: cannot unmount {}",
            dir.display(),
            left[0].display()
        );
        return false;
    }
    std::fs::remove_dir_all(dir).is_ok()
}

/// What makes `dir` stale: its lock, now held by this agent, or no lock
/// file and an age past the grace. `None` while it may be in use.
fn stale_lock(dir: &Path) -> Option<Option<File>> {
    match File::open(dir.join(LOCK)) {
        Ok(lock) => flock(&lock, FlockOperation::NonBlockingLockExclusive)
            .ok()
            .map(|()| Some(lock)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            older_than(dir, UNCLAIMED_GRACE).then_some(None)
        }
        Err(_) => None,
    }
}

fn older_than(dir: &Path, age: Duration) -> bool {
    let modified = std::fs::symlink_metadata(dir).map(|m| m.mtime());
    let Ok(modified) = modified else { return false };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    now - modified > age.as_secs() as i64
}

/// Mount points at or below `dir`, from this process's mount table.
fn mounts_under(dir: &Path) -> Vec<PathBuf> {
    let table = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    mount_points(&table)
        .into_iter()
        .filter(|m| m.starts_with(dir))
        .collect()
}

/// The mount point column of a mount table, with `\040`-style escapes undone.
fn mount_points(table: &str) -> Vec<PathBuf> {
    table
        .lines()
        .filter_map(|line| line.split(' ').nth(1))
        .map(|field| PathBuf::from(unescape(field)))
        .collect()
}

fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes.get(i + 1..i + 4).filter(|_| bytes[i] == b'\\');
        match octal.and_then(|o| u8::from_str_radix(std::str::from_utf8(o).ok()?, 8).ok()) {
            Some(byte) => {
                out.push(byte);
                i += 4;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A lazy unmount: a dead daemon's mount answers nothing, so a plain one
/// can hang or fail.
fn unmount(mount: &Path) {
    let fusermount = std::env::var_os("FUSERMOUNT_PATH").unwrap_or_else(|| "fusermount3".into());
    let _ = Command::new(fusermount)
        .args(["-u", "-z", "--"])
        .arg(mount)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;

    #[test]
    fn mount_points_are_read_and_unescaped() {
        let table = "proc /proc proc rw 0 0\n\
                     xcomfs /home/agents/.cache/xcom/sessions/1-2/view fuse.xcom rw 0 0\n\
                     tmpfs /a\\040b tmpfs rw 0 0\n";
        assert_eq!(
            mount_points(table),
            [
                PathBuf::from("/proc"),
                "/home/agents/.cache/xcom/sessions/1-2/view".into(),
                "/a b".into()
            ]
        );
    }

    #[test]
    fn a_free_lock_is_stale_and_a_held_one_is_not() {
        let root = PrivateDir::create("sessions-test").unwrap();
        let (live, dead, fresh) = (
            root.path().join("1-1"),
            root.path().join("2-2"),
            root.path().join("3-3"),
        );
        for dir in [&live, &dead, &fresh] {
            std::fs::create_dir_all(dir.join("view")).unwrap();
        }
        let own = root.path().join("4-4");
        std::fs::create_dir(&own).unwrap();
        let _live = claim(&live).unwrap();
        drop(claim(&dead).unwrap());
        assert_eq!(remove_stale(root.path(), &own), std::slice::from_ref(&dead));
        assert!(live.exists() && fresh.exists() && own.exists());
        assert!(!dead.exists());
    }

    #[test]
    fn a_sweep_never_takes_a_directory_while_its_agent_claims_it() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        // Agents of other runs on the box sweep the same root at any moment.
        // Each directory is removed while still held, so a sweeper never finds
        // a stale one to unmount and keeps its passes fast.
        const SWEEPERS: usize = 4;
        const CLAIMS: usize = 2000;
        let root = PrivateDir::create("sessions-test").unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..SWEEPERS {
                scope.spawn(|| {
                    while !stop.load(Relaxed) {
                        remove_stale(root.path(), Path::new(""));
                    }
                });
            }
            for n in 0..CLAIMS {
                let dir = root.path().join(format!("1-{n}"));
                std::fs::create_dir(&dir).unwrap();
                let claimed = claim(&dir);
                let survived = dir.join(LOCK).exists();
                let _ = std::fs::remove_dir_all(&dir);
                stop.store(claimed.is_err() || !survived, Relaxed);
                assert!(
                    claimed.is_ok(),
                    "claim {n} lost its lock to a sweep: {:?}",
                    claimed.err()
                );
                assert!(survived, "a sweep removed live directory {n}");
            }
            stop.store(true, Relaxed);
        });
    }

    #[test]
    fn a_second_claim_on_a_live_directory_fails() {
        let dir = PrivateDir::create("sessions-test").unwrap();
        let _first = claim(dir.path()).unwrap();
        assert!(claim(dir.path()).is_err());
    }
}
