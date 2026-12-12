//! Which placed process a FUSE caller belongs to (rule 1), and what each
//! one's files cost. The agent registers each process's root pid as it
//! spawns it; a caller is found from its thread's ancestry in `/proc`. A
//! caller with no registered ancestor is unknown, and counts as another
//! spawn to every writer.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::protocol::{FileStats, ProcId};

use super::shared::lock;

/// Ancestors walked at most; a placed process sits a few levels below its
/// root (bwrap, its pid-namespace init, the trampoline's exec).
const MAX_DEPTH: usize = 32;

#[derive(Default)]
pub struct Writers {
    roots: Mutex<HashMap<u32, ProcId>>,
    stats: Mutex<HashMap<ProcId, FileStats>>,
}

/// A home request a caller is waiting on, for the stats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// A listing, stat or content fetch the caches could not answer.
    ColdMiss,
    /// A namespace change, applied at home before it returns.
    Change,
}

impl Writers {
    pub fn register(&self, id: ProcId, pid: u32) {
        lock(&self.roots).insert(pid, id);
        lock(&self.stats).entry(id).or_default();
    }

    /// Forgets the process; returns what its files cost.
    pub fn finish(&self, id: ProcId) -> FileStats {
        lock(&self.roots).retain(|_, v| *v != id);
        lock(&self.stats).remove(&id).unwrap_or_default()
    }

    /// The placed process thread `tid` belongs to, if any.
    pub fn writer_of(&self, tid: u32) -> Option<ProcId> {
        let roots = lock(&self.roots).clone();
        ancestry(tid).find_map(|pid| roots.get(&pid).copied())
    }

    /// The process the current FUSE caller belongs to.
    pub fn current(&self) -> Option<ProcId> {
        caller().and_then(|tid| self.writer_of(tid))
    }

    pub fn add_put(&self, id: Option<ProcId>, (bytes, took): (u64, Duration)) {
        self.update(id, |s| {
            s.put_bytes += bytes;
            s.put_us += took.as_micros() as u64;
        });
    }

    pub fn add_wait(&self, id: Option<ProcId>, (wait, took): (Wait, Duration)) {
        let us = took.as_micros() as u64;
        self.update(id, |s| {
            s.home_requests += 1;
            s.home_wait_us += us;
            if wait == Wait::ColdMiss {
                s.cold_misses += 1;
                s.cold_miss_us += us;
            }
        });
    }

    fn update(&self, id: Option<ProcId>, change: impl FnOnce(&mut FileStats)) {
        let Some(id) = id else { return };
        if let Some(stats) = lock(&self.stats).get_mut(&id) {
            change(stats);
        }
    }
}

/// `tid`, its process, and that process's ancestors, nearest first.
fn ancestry(tid: u32) -> impl Iterator<Item = u32> {
    let mut next = Some(tid);
    std::iter::from_fn(move || {
        let pid = next.filter(|p| *p > 1)?;
        next = parent_of(pid);
        Some(pid)
    })
    .take(MAX_DEPTH)
}

/// The parent of `pid`; for a thread, its process (whose parent comes next).
fn parent_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| -> Option<u32> {
        let line = status.lines().find(|l| l.starts_with(name))?;
        line[name.len()..].trim().parse().ok()
    };
    match field("Tgid:")? {
        tgid if tgid != pid => Some(tgid),
        _ => field("PPid:"),
    }
}

thread_local! {
    static CALLER: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Marks the FUSE request this handler thread serves, until dropped.
pub struct Calling;

pub fn calling(pid: u32) -> Calling {
    CALLER.with(|c| c.set(Some(pid)));
    Calling
}

impl Drop for Calling {
    fn drop(&mut self) {
        CALLER.with(|c| c.set(None));
    }
}

/// The thread id of the FUSE caller this thread serves, if it serves one.
pub fn caller() -> Option<u32> {
    CALLER.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_of_a_child_belongs_to_the_registered_ancestor() {
        let writers = Writers::default();
        let me = std::process::id();
        writers.register(7, me);
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        assert_eq!(writers.writer_of(child.id()), Some(7));
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::gettid() } as u32;
        assert_eq!(writers.writer_of(tid), Some(7));
        writers.finish(7);
        assert_eq!(writers.writer_of(child.id()), None);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn stats_go_to_the_writer_and_end_with_it() {
        let writers = Writers::default();
        writers.register(3, 1_000_000);
        writers.add_put(Some(3), (10, Duration::from_micros(5)));
        writers.add_wait(Some(3), (Wait::ColdMiss, Duration::from_micros(7)));
        writers.add_wait(Some(3), (Wait::Change, Duration::from_micros(1)));
        writers.add_put(None, (99, Duration::ZERO));
        let stats = writers.finish(3);
        assert_eq!((stats.put_bytes, stats.put_us), (10, 5));
        assert_eq!((stats.home_requests, stats.home_wait_us), (2, 8));
        assert_eq!((stats.cold_misses, stats.cold_miss_us), (1, 7));
        assert_eq!(writers.finish(3), FileStats::default());
    }

    #[test]
    fn the_caller_is_set_only_while_a_request_is_served() {
        assert_eq!(caller(), None);
        let guard = calling(42);
        assert_eq!(caller(), Some(42));
        drop(guard);
        assert_eq!(caller(), None);
    }
}
