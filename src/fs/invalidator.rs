//! Applies kernel invalidations on a thread of its own. The stream reader
//! must never wait on the kernel: an invalidation takes the directory's
//! lock, which a lookup may hold while it waits for a reply only the reader
//! can deliver. A spawn waits instead, on its own thread, until every
//! invalidation queued before its frame is applied (rule 4).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Drop the kernel's entry for `name` in directory node `parent`.
    Entry { parent: u64, name: Vec<u8> },
    /// Drop node `ino`'s attributes and pages.
    Inode { ino: u64 },
}

/// Where jobs go. The daemon gives a `fuser::Notifier`; tests give a log.
pub trait Apply: Send + 'static {
    fn apply(&mut self, job: &Job);
}

pub struct Invalidator {
    jobs: Mutex<Sender<Job>>,
    queued: AtomicU64,
    done: Arc<Progress>,
}

#[derive(Default)]
struct Progress {
    count: Mutex<u64>,
    changed: Condvar,
}

/// The number of jobs that must be applied before a spawn may start.
#[derive(Debug, Clone, Copy)]
pub struct Ticket(u64);

impl Invalidator {
    pub fn start(mut target: impl Apply) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        let done = Arc::new(Progress::default());
        let progress = Arc::clone(&done);
        std::thread::spawn(move || {
            for job in rx {
                target.apply(&job);
                *progress.lock() += 1;
                progress.changed.notify_all();
            }
        });
        Invalidator {
            jobs: Mutex::new(tx),
            queued: AtomicU64::new(0),
            done,
        }
    }

    pub fn push(&self, job: Job) {
        let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        if jobs.send(job).is_ok() {
            self.queued.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub fn ticket(&self) -> Ticket {
        Ticket(self.queued.load(Ordering::SeqCst))
    }

    pub fn wait(&self, ticket: Ticket) {
        let mut count = self.done.lock();
        while *count < ticket.0 {
            count = self
                .done
                .changed
                .wait(count)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

impl Progress {
    fn lock(&self) -> std::sync::MutexGuard<'_, u64> {
        self.count.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Applies jobs slowly and records them.
    struct SlowLog(Arc<Mutex<Vec<Job>>>);

    impl Apply for SlowLog {
        fn apply(&mut self, job: &Job) {
            std::thread::sleep(Duration::from_millis(20));
            self.0.lock().unwrap().push(job.clone());
        }
    }

    #[test]
    fn a_ticket_waits_for_every_job_queued_before_it() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let invalidator = Invalidator::start(SlowLog(Arc::clone(&log)));
        invalidator.push(Job::Inode { ino: 2 });
        invalidator.push(Job::Entry {
            parent: 1,
            name: b"a".to_vec(),
        });
        let ticket = invalidator.ticket();
        invalidator.push(Job::Inode { ino: 9 });
        invalidator.wait(ticket);
        assert!(log.lock().unwrap().len() >= 2);
        assert_eq!(log.lock().unwrap()[0], Job::Inode { ino: 2 });
    }

    #[test]
    fn a_ticket_with_nothing_queued_does_not_wait() {
        let invalidator = Invalidator::start(SlowLog(Arc::default()));
        invalidator.wait(invalidator.ticket());
    }
}
