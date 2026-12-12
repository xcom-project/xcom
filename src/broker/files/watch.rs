//! inotify watches on leased directories, and the invalidations their
//! events mean for a worker.

use std::collections::{BTreeSet, HashMap};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;

use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

use crate::fs::nodes;

/// One invalidation: `name` in `dir`, or all of `dir` when `name` is empty.
pub type Change = (Vec<u8>, Vec<u8>);

/// One inotify event, copied out of the read buffer.
pub struct Event {
    pub wd: i32,
    pub flags: ReadFlags,
    pub name: Vec<u8>,
}

pub struct Watcher {
    fd: Arc<OwnedFd>,
    dirs: HashMap<i32, Vec<Vec<u8>>>,
    buf: Vec<MaybeUninit<u8>>,
}

/// Every event that changes what a listing or a content would say. A
/// write through a shared mapping is reported only at close.
fn mask() -> WatchFlags {
    WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::MODIFY
        | WatchFlags::ATTRIB
        | WatchFlags::CLOSE_WRITE
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::ONLYDIR
}

impl Watcher {
    pub fn new() -> std::io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        Ok(Watcher {
            fd: Arc::new(fd),
            dirs: HashMap::new(),
            buf: vec![MaybeUninit::uninit(); 64 * 1024],
        })
    }

    /// The descriptor to poll for readiness, outside the caller's lock.
    pub fn readiness(&self) -> Arc<OwnedFd> {
        Arc::clone(&self.fd)
    }

    /// Watches the directory open at `dir`, known to the worker as `path`.
    /// Watching the descriptor, not the path, means a rename between the
    /// open and the watch cannot redirect it.
    pub fn watch(&mut self, dir: BorrowedFd<'_>, path: &[u8]) -> std::io::Result<()> {
        let proc_path = format!("/proc/self/fd/{}", dir.as_raw_fd());
        let wd = inotify::add_watch(self.fd.as_fd(), proc_path, mask())?;
        let paths = self.dirs.entry(wd).or_default();
        if !paths.iter().any(|p| p == path) {
            paths.push(path.to_vec());
        }
        Ok(())
    }

    /// Reads every queued event and returns the changes they mean.
    pub fn drain(&mut self) -> BTreeSet<Change> {
        let mut events = Vec::new();
        let mut reader = inotify::Reader::new(self.fd.as_fd(), &mut self.buf);
        loop {
            match reader.next() {
                Ok(event) => events.push(Event {
                    wd: event.wd(),
                    flags: event.events(),
                    name: event
                        .file_name()
                        .map_or(Vec::new(), |n| n.to_bytes().to_vec()),
                }),
                Err(Errno::INTR) => {}
                Err(_) => break,
            }
        }
        let mut changes = BTreeSet::new();
        for event in &events {
            changes.extend(self.apply(event));
        }
        changes
    }

    fn apply(&mut self, event: &Event) -> Vec<Change> {
        if event.flags.contains(ReadFlags::QUEUE_OVERFLOW) {
            return self
                .dirs
                .values()
                .flatten()
                .map(|d| (d.clone(), Vec::new()))
                .collect();
        }
        let paths = self.dirs.get(&event.wd).cloned().unwrap_or_default();
        let gone = ReadFlags::IGNORED | ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF;
        if event.flags.intersects(gone) {
            // The watch now follows an inode at a path it no longer names.
            let _ = inotify::remove_watch(self.fd.as_fd(), event.wd);
            self.dirs.remove(&event.wd);
        }
        paths
            .iter()
            .flat_map(|dir| changes_for(dir, event))
            .collect()
    }
}

/// The changes one event means. Creating, removing or renaming an entry
/// also changes the directory's own mtime, which its parent's listing holds.
pub fn changes_for(dir: &[u8], event: &Event) -> Vec<Change> {
    let (flags, name) = (event.flags, event.name.as_slice());
    let entry_set =
        ReadFlags::CREATE | ReadFlags::DELETE | ReadFlags::MOVED_FROM | ReadFlags::MOVED_TO;
    let mut changes = vec![(dir.to_vec(), name.to_vec())];
    if name.is_empty() || flags.intersects(entry_set) {
        if let Some((parent, base)) = nodes::split(dir) {
            changes.push((parent.to_vec(), base.to_vec()));
        }
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(dir: &str, name: &str) -> Change {
        (dir.as_bytes().to_vec(), name.as_bytes().to_vec())
    }

    fn event(flags: ReadFlags, name: &str) -> Event {
        Event {
            wd: 1,
            flags,
            name: name.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_content_change_touches_only_the_entry() {
        let got = changes_for(b"/p/src", &event(ReadFlags::MODIFY, "a.rs"));
        assert_eq!(got, [change("/p/src", "a.rs")]);
    }

    #[test]
    fn a_new_entry_also_changes_the_directory_in_its_parent() {
        let got = changes_for(b"/p/src", &event(ReadFlags::CREATE, "b.rs"));
        assert_eq!(got, [change("/p/src", "b.rs"), change("/p", "src")]);
    }

    #[test]
    fn an_event_on_the_directory_itself_drops_all_of_it() {
        let got = changes_for(b"/p/src", &event(ReadFlags::DELETE_SELF, ""));
        assert_eq!(got, [change("/p/src", ""), change("/p", "src")]);
    }

    #[test]
    fn the_root_has_no_parent_to_tell() {
        assert_eq!(
            changes_for(b"/", &event(ReadFlags::CREATE, "x")),
            [change("/", "x")]
        );
    }
}
