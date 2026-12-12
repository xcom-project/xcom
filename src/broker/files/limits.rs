//! What one worker can make home hold: reads in flight and unfinished
//! puts. A worker that stops reading its stream, or that starts puts and
//! sends no chunks, would otherwise cost home a thread or two descriptors
//! for each frame, until `thread::spawn` panics (release builds abort on
//! a panic) or the descriptors run out.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

/// Threads that answer reads. An honest worker has one read in flight for
/// each of its 8 FUSE handler threads.
pub(super) const READ_THREADS: usize = 16;

/// Reads taken and not yet answered, running or queued. A worker past it
/// is in breach (`too_many_reads`).
pub(super) const MAX_READS_IN_FLIGHT: usize = 256;

/// Puts begun and not finished. A worker past it is in breach
/// (`too_many_puts`). Each holds two descriptors at home.
pub(super) const MAX_PENDING_PUTS: usize = 64;

type Job = Box<dyn FnOnce() + Send>;

/// Why a read was not taken.
#[derive(Debug)]
pub(super) enum NotTaken {
    Full,
    NoThread(std::io::Error),
}

impl std::fmt::Display for NotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotTaken::Full => write!(f, "{MAX_READS_IN_FLIGHT} reads are in flight"),
            NotTaken::NoThread(e) => write!(f, "no thread can start: {e}"),
        }
    }
}

/// A fixed set of threads, started as reads arrive, and the queue they take
/// from. A thread ends when the queue is empty.
#[derive(Default)]
pub(super) struct ReadPool {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    queued: VecDeque<Job>,
    threads: usize,
    in_flight: usize,
}

impl ReadPool {
    pub(super) fn is_full(&self) -> bool {
        self.lock().in_flight >= MAX_READS_IN_FLIGHT
    }

    pub(super) fn submit(self: &Arc<Self>, job: Job) -> Result<(), NotTaken> {
        let mut state = self.lock();
        if state.in_flight >= MAX_READS_IN_FLIGHT {
            return Err(NotTaken::Full);
        }
        state.queued.push_back(job);
        state.in_flight += 1;
        if state.threads < READ_THREADS {
            self.start_thread(&mut state)?;
        }
        Ok(())
    }

    /// Starts a thread for the queue. When none can start and none is
    /// running, nothing would take the job just queued, so it is taken back.
    fn start_thread(self: &Arc<Self>, state: &mut State) -> Result<(), NotTaken> {
        let pool = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("xcom-read".into())
            .spawn(move || pool.answer_until_empty());
        match started {
            Ok(_) => state.threads += 1,
            Err(e) if state.threads == 0 => {
                state.queued.pop_back();
                state.in_flight -= 1;
                return Err(NotTaken::NoThread(e));
            }
            Err(_) => {}
        }
        Ok(())
    }

    fn answer_until_empty(&self) {
        while let Some(job) = self.next_job() {
            // A panicking read must still give back its place and keep its
            // thread, or 16 panics would stall every read of the worker.
            // This holds only where panics unwind: release builds abort.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            self.lock().in_flight -= 1;
        }
    }

    /// The next job; none, and this thread's place given up, when the queue
    /// is empty.
    fn next_job(&self) -> Option<Job> {
        let mut state = self.lock();
        let job = state.queued.pop_front();
        if job.is_none() {
            state.threads -= 1;
        }
        job
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::exports::{ExportSpec, Exports};
    use super::super::tests::{bytes, service_for, Captured};
    use super::super::{Admission, FileService};
    use super::{ReadPool, MAX_PENDING_PUTS, MAX_READS_IN_FLIGHT, READ_THREADS};
    use crate::broker::scope::{Breach, THIS_RUN};
    use crate::fs::wire::FileFrame;
    use crate::private_dir::PrivateDir;
    use crate::sink::FrameSink;

    /// A stream whose reader has stopped reading.
    struct Stalled;

    impl Write for Stalled {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_secs(4));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn threads() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|l| l.starts_with("Threads:")).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    fn fds() -> usize {
        std::fs::read_dir("/proc/self/fd").unwrap().count()
    }

    /// A service over a writable export holding one file `f`, on a stream
    /// nobody reads.
    fn stalled_service(dir: &PrivateDir) -> (Arc<FileService>, std::path::PathBuf) {
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("f"), b"x").unwrap();
        let spec = ExportSpec::parse(out.to_str().unwrap()).unwrap();
        let exports = Exports::open(&[spec]).unwrap();
        let service = FileService::new(exports, FrameSink::new(Stalled)).unwrap();
        (Arc::new(service), out)
    }

    #[test]
    fn reads_on_a_stalled_stream_do_not_each_take_a_thread() {
        let dir = PrivateDir::create("limits").unwrap();
        let (service, out) = stalled_service(&dir);
        let before = threads();
        for req in 0..200u64 {
            let get = FileFrame::Get {
                req,
                path: bytes(&out.join("f")),
            };
            service.accept(get).unwrap();
        }
        std::thread::sleep(Duration::from_millis(300));
        let grown = threads() - before;
        assert!(
            grown <= 20,
            "200 reads on a stalled stream took {grown} threads"
        );
    }

    #[test]
    fn puts_that_never_get_a_chunk_do_not_each_hold_two_descriptors() {
        let dir = PrivateDir::create("limits").unwrap();
        let (service, out) = reading_service(&dir);
        let before = fds();
        let begun = (0..300u64).take_while(|req| service.accept(put(&out, *req)).is_ok());
        let accepted = begun.count();
        let held = fds() - before;
        assert!(accepted < 300, "all 300 puts were accepted");
        assert!(
            held <= 2 * 64 + 8,
            "{accepted} unfinished puts held {held} descriptors"
        );
    }

    /// A service on a stream that is read, over a writable export.
    fn reading_service(dir: &PrivateDir) -> (Arc<FileService>, std::path::PathBuf) {
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let (service, _) = service_for(&[out.to_str().unwrap()]);
        (service, out)
    }

    fn put(out: &std::path::Path, req: u64) -> FileFrame {
        FileFrame::Put {
            req,
            path: bytes(&out.join(format!("p{req}"))),
            mode: 0o644,
            len: 1,
            writer: None,
        }
    }

    #[test]
    fn the_put_past_the_cap_is_a_breach_before_it_holds_anything() {
        let dir = PrivateDir::create("limits").unwrap();
        let (service, out) = reading_service(&dir);
        let live = BTreeSet::from([THIS_RUN]);
        for req in 0..MAX_PENDING_PUTS as u64 {
            let put = put(&out, req);
            assert_eq!(service.admit(&put, &live), Ok(Admission::Serve));
            service.accept(put).unwrap();
        }
        let over = put(&out, 1000);
        assert_eq!(service.admit(&over, &live), Err(Breach::TooManyPuts));
    }

    #[test]
    fn a_put_that_finishes_gives_its_place_back() {
        let dir = PrivateDir::create("limits").unwrap();
        let (service, out) = reading_service(&dir);
        let live = BTreeSet::from([THIS_RUN]);
        for req in 0..MAX_PENDING_PUTS as u64 {
            service.accept(put(&out, req)).unwrap();
        }
        service
            .accept(FileFrame::Chunk {
                req: 0,
                bytes: b"x".to_vec(),
            })
            .unwrap();
        let next = put(&out, 1000);
        assert_eq!(service.admit(&next, &live), Ok(Admission::Serve));
    }

    #[test]
    fn the_read_past_the_bound_is_a_breach() {
        let dir = PrivateDir::create("limits").unwrap();
        let (service, out) = stalled_service(&dir);
        let live = BTreeSet::from([THIS_RUN]);
        let get = |req| FileFrame::Get {
            req,
            path: bytes(&out.join("f")),
        };
        for req in 0..MAX_READS_IN_FLIGHT as u64 {
            assert_eq!(service.admit(&get(req), &live), Ok(Admission::Serve));
            service.accept(get(req)).unwrap();
        }
        let over = get(1000);
        assert_eq!(service.admit(&over, &live), Err(Breach::TooManyReads));
    }

    #[test]
    fn a_read_that_panics_gives_back_its_thread_and_its_place() {
        let pool = Arc::new(ReadPool::default());
        for _ in 0..READ_THREADS {
            pool.submit(Box::new(|| panic!("a read that panics")))
                .unwrap();
        }
        let (done, ran) = std::sync::mpsc::channel();
        pool.submit(Box::new(move || done.send(()).unwrap()))
            .unwrap();
        ran.recv_timeout(Duration::from_secs(5))
            .expect("a read after as many panics as the pool has threads never ran");
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while pool.lock().in_flight > 0 {
            assert!(std::time::Instant::now() < until, "reads still counted");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A stream whose first write panics, as a read's panic would.
    struct PanicsOnFirstWrite {
        panicked: bool,
        then: Captured,
    }

    impl Write for PanicsOnFirstWrite {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !std::mem::replace(&mut self.panicked, true) {
                panic!("a read that panics");
            }
            self.then.write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_read_that_panics_is_answered_with_eio() {
        let dir = PrivateDir::create("limits").unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("f"), b"x").unwrap();
        let spec = ExportSpec::parse(out.to_str().unwrap()).unwrap();
        let captured = Captured::default();
        let stream = PanicsOnFirstWrite {
            panicked: false,
            then: captured.clone(),
        };
        let service = FileService::new(Exports::open(&[spec]).unwrap(), FrameSink::new(stream));
        let service = Arc::new(service.unwrap());
        let get = FileFrame::Get {
            req: 7,
            path: bytes(&out.join("f")),
        };
        service.accept(get).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let frames = captured.take();
            if !frames.is_empty() {
                assert_eq!(
                    frames,
                    [FileFrame::Failed {
                        req: 7,
                        errno: libc::EIO
                    }]
                );
                return;
            }
            assert!(
                std::time::Instant::now() < until,
                "the worker was never answered"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
