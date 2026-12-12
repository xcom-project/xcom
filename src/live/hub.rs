//! Where the broker reports. Each event gets its number and time, is folded
//! into the run's state, and is written to every sink: the run directory's
//! events file, and the copy `--events` asks for.

use std::io::{self, Write};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::event::{Body, Event, Summary, EVENT_VERSION};
use super::state::{RunState, Snapshot};
use super::terminal::Console;

struct Sink {
    label: &'static str,
    out: Box<dyn Write + Send>,
}

struct Inner {
    seq: u64,
    state: RunState,
    sinks: Vec<Sink>,
}

/// How a run ended, from the caller's side.
pub struct End {
    pub ran: bool,
    pub exit: Option<i32>,
    pub signal: Option<i32>,
    pub xcom_exit: i32,
}

impl End {
    /// A run that ended before its command started, with xcom's own status.
    pub fn before_start(xcom_exit: i32) -> End {
        End {
            ran: false,
            exit: None,
            signal: None,
            xcom_exit,
        }
    }
}

/// Lines a queued sink holds before it gives up. A copy of the events must
/// never stall the broker: a stalled reader would hold up the thread that
/// reads a worker's heartbeats, and the worker would be declared lost.
const QUEUE_LINES: usize = 8192;

/// How long closing a queued sink waits for its thread to finish writing.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// A writer that hands each line to a thread of its own, so the caller never
/// waits on the destination. When the destination falls `QUEUE_LINES` behind,
/// the write fails and the hub drops the sink with a warning.
pub struct Queued {
    tx: Option<SyncSender<Vec<u8>>>,
    /// A write failed: the destination is stalled or gone, so closing does
    /// not wait for it.
    failed: bool,
    done: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Queued {
    pub fn new(mut out: impl Write + Send + 'static) -> Queued {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_LINES);
        let (finished, done) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            for line in rx {
                if out.write_all(&line).and_then(|()| out.flush()).is_err() {
                    break;
                }
            }
            let _ = finished.send(());
        });
        Queued {
            tx: Some(tx),
            failed: false,
            done,
            thread: Some(thread),
        }
    }
}

impl Write for Queued {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(tx) = &self.tx else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        let sent = match tx.try_send(buf.to_vec()) {
            Ok(()) => return Ok(buf.len()),
            Err(TrySendError::Full(_)) => {
                io::Error::other(format!("the reader is {QUEUE_LINES} lines behind"))
            }
            Err(TrySendError::Disconnected(_)) => io::ErrorKind::BrokenPipe.into(),
        };
        self.failed = true;
        Err(sent)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Queued {
    /// Lets the thread write what is queued, for at most `CLOSE_WAIT`; a
    /// reader that has stopped reading does not hold the run.
    fn drop(&mut self) {
        self.tx.take();
        if self.failed {
            return;
        }
        if self.done.recv_timeout(CLOSE_WAIT).is_ok() {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

pub struct Hub {
    inner: Mutex<Inner>,
    console: Console,
}

impl Hub {
    pub fn new(console: Console) -> Self {
        Hub {
            inner: Mutex::new(Inner {
                seq: 0,
                state: RunState::default(),
                sinks: Vec::new(),
            }),
            console,
        }
    }

    /// A hub with no sink, for code that has nobody to tell.
    pub fn silent() -> Self {
        Hub::new(Console {
            color: false,
            cursor: false,
        })
    }

    pub fn console(&self) -> &Console {
        &self.console
    }

    /// Every event from now on is also written to `out`. `label` names the
    /// sink in the one warning that its failure gets.
    pub fn add_sink(&self, label: &'static str, out: Box<dyn Write + Send>) {
        self.lock().sinks.push(Sink { label, out });
    }

    /// Writes what is queued to the sinks and lets them go. Call once, at
    /// the end of the run.
    pub fn close(&self) {
        let sinks = std::mem::take(&mut self.lock().sinks);
        drop(sinks);
    }

    pub fn emit(&self, body: Body) {
        self.emit_at(now_ms(), body);
    }

    pub fn emit_at(&self, ts_ms: u64, body: Body) {
        let mut inner = self.lock();
        inner.record(ts_ms, body);
    }

    pub fn snapshot(&self) -> Snapshot {
        self.lock().state.snapshot(now_ms(), true)
    }

    pub fn problems(&self) -> u32 {
        self.lock().state.problems()
    }

    /// The problems `--strict` fails a run for (`RunState::strict_problems`).
    pub fn strict_problems(&self) -> u32 {
        self.lock().state.strict_problems()
    }

    /// Writes `run_ended` with the state as it stands and returns it.
    pub fn end_run(&self, end: End) -> Event {
        let mut inner = self.lock();
        let now = now_ms();
        let snapshot = inner.state.snapshot(now, true);
        let summary: Summary = inner.state.summary(now);
        let body = Body::RunEnded {
            ran: end.ran,
            exit: end.exit,
            signal: end.signal,
            xcom_exit: end.xcom_exit,
            elapsed_ms: snapshot.elapsed_ms,
            problems: snapshot.problems,
            summary,
        };
        inner.record(now, body)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Inner {
    fn record(&mut self, ts_ms: u64, body: Body) -> Event {
        self.seq += 1;
        let event = Event {
            v: EVENT_VERSION,
            seq: self.seq,
            ts_ms,
            body,
        };
        self.state.apply(&event);
        let mut line =
            serde_json::to_string(&event).unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"));
        line.push('\n');
        self.sinks
            .retain_mut(|sink| match sink.out.write_all(line.as_bytes()) {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("xcom: cannot write the {}: {e}; it stops here", sink.label);
                    false
                }
            });
        event
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A sink the test can read back.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lines_are_numbered_without_gaps_and_reach_every_sink() {
        let (a, b) = (Shared::default(), Shared::default());
        let hub = Hub::silent();
        hub.add_sink("one", Box::new(a.clone()));
        hub.add_sink("two", Box::new(b.clone()));
        hub.emit(Body::CommandStarted { command_pid: 1 });
        hub.emit(Body::CommandStarted { command_pid: 2 });
        let text = String::from_utf8(a.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            String::from_utf8(b.0.lock().unwrap().clone()).unwrap()
        );
        let seqs: Vec<u64> = text
            .lines()
            .map(|l| crate::live::event::parse_line(l).unwrap().seq)
            .collect();
        assert_eq!(seqs, [1, 2]);
    }

    #[test]
    fn a_broken_sink_is_dropped_and_the_others_go_on() {
        let good = Shared::default();
        let hub = Hub::silent();
        hub.add_sink("copy", Box::new(Broken));
        hub.add_sink("file", Box::new(good.clone()));
        hub.emit(Body::CommandStarted { command_pid: 1 });
        hub.emit(Body::CommandStarted { command_pid: 2 });
        assert_eq!(
            good.0
                .lock()
                .unwrap()
                .iter()
                .filter(|b| **b == b'\n')
                .count(),
            2
        );
        assert_eq!(hub.lock().sinks.len(), 1);
    }

    #[test]
    fn a_queued_sink_gets_every_line_by_the_time_the_hub_closes() {
        let out = Shared::default();
        let hub = Hub::silent();
        hub.add_sink("copy", Box::new(Queued::new(out.clone())));
        for pid in 0..100 {
            hub.emit(Body::CommandStarted { command_pid: pid });
        }
        hub.close();
        assert_eq!(
            out.0
                .lock()
                .unwrap()
                .iter()
                .filter(|b| **b == b'\n')
                .count(),
            100
        );
    }

    #[test]
    fn a_queued_sink_whose_reader_stalls_never_blocks_the_hub() {
        struct Stalled(std::sync::mpsc::Receiver<()>);
        impl Write for Stalled {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (release, stalled) = mpsc::channel();
        let hub = Hub::silent();
        hub.add_sink("copy", Box::new(Queued::new(Stalled(stalled))));
        let started = std::time::Instant::now();
        for pid in 0..(QUEUE_LINES as u32 + 10) {
            hub.emit(Body::CommandStarted { command_pid: pid });
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the hub waited for the reader"
        );
        assert_eq!(
            hub.lock().sinks.len(),
            0,
            "a sink that fell behind is dropped"
        );
        drop(release);
    }

    #[test]
    fn the_end_event_carries_the_state_it_was_made_from() {
        let hub = Hub::silent();
        hub.emit(Body::RunStarted {
            run_id: "r".into(),
            pid: 1,
            argv0: "make".into(),
            home_slots: 2,
            workers: "none".into(),
            strict: false,
            fallback_home: false,
        });
        let event = hub.end_run(End {
            ran: true,
            exit: Some(0),
            signal: None,
            xcom_exit: 0,
        });
        let Body::RunEnded {
            summary, problems, ..
        } = event.body
        else {
            panic!("not run_ended")
        };
        assert_eq!(problems, 0);
        assert_eq!(summary.machines[0].name, "home");
        assert_eq!(event.seq, 2);
    }
}
