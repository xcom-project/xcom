//! `xcom fs-session`: the M4a bench harness. It starts one worker command
//! (`xcom fs-worker` locally, or the same through ssh), serves the worker's
//! file requests from the exports, and places every stub that connects to
//! its socket on that worker, draining invalidations before each spawn.
//! The full broker takes this over once M3's sessions land.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{bail, Context, Result};

use crate::protocol::{read_frame, write_frame, Frame, Place, ProcId};
use crate::sink::FrameSink;

use super::exports::{ExportSpec, Exports};
use super::{Faults, FileService, Lost};

pub struct SessionArgs {
    pub exports: Vec<ExportSpec>,
    pub socket: PathBuf,
    pub log: Option<PathBuf>,
    pub faults: Faults,
    pub worker: Vec<OsString>,
}

struct Harness {
    files: Arc<FileService>,
    worker: FrameSink,
    routes: Mutex<HashMap<ProcId, FrameSink>>,
    next_id: AtomicU64,
}

/// Runs until the worker's stream ends. SIGTERM or SIGINT closes the
/// worker's input, which ends the worker and unmounts it.
pub fn run(args: SessionArgs) -> Result<()> {
    let exports = Exports::open(&args.exports)?;
    let mut child = Command::new(&args.worker[0])
        .args(&args.worker[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start {:?}", args.worker[0]))?;
    let stdin = child.stdin.take().context("worker has no stdin")?;
    let mut frames = child.stdout.take().context("worker has no stdout")?;
    crate::fs::worker::widen_pipe(&stdin);
    crate::fs::worker::widen_pipe(&frames);
    let worker = FrameSink::new(stdin);
    match read_frame(&mut frames).context("cannot read the worker's hello")? {
        Some(Frame::Hello(_)) => {}
        other => bail!("expected the worker's hello, got {other:?}"),
    }
    let mut files = FileService::new(exports, worker.clone())?.with_faults(args.faults);
    if let Some(log) = &args.log {
        files = files.log_to(std::fs::File::create(log).context("cannot create the request log")?);
    }
    let files = Arc::new(files);
    files.start_background_drain();
    let harness = Arc::new(Harness {
        files,
        worker: worker.clone(),
        routes: Mutex::default(),
        next_id: AtomicU64::new(1),
    });
    let closer = worker.clone();
    crate::signals::forward(&[libc::SIGINT, libc::SIGTERM], move |_| closer.close())?;
    let listener = UnixListener::bind(&args.socket).context("cannot bind the socket")?;
    serve_stubs(Arc::clone(&harness), listener);
    harness.route_worker_frames(frames);
    let _ = std::fs::remove_file(&args.socket);
    let _ = child.wait();
    Ok(())
}

fn serve_stubs(harness: Arc<Harness>, listener: UnixListener) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let harness = Arc::clone(&harness);
            std::thread::spawn(move || harness.serve_stub(stream));
        }
    });
}

impl Harness {
    fn route_worker_frames(&self, mut frames: ChildStdout) {
        loop {
            match read_frame(&mut frames) {
                Ok(Some(Frame::File(file))) => {
                    if let Err(Lost(message)) = self.files.accept(file) {
                        self.lose(message);
                    }
                }
                Ok(Some(frame @ (Frame::Stdout { id, .. } | Frame::Stderr { id, .. }))) => {
                    self.forward(id, &frame)
                }
                Ok(Some(frame @ (Frame::Exit { id, .. } | Frame::Error { id, .. }))) => {
                    self.end(id, &frame)
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        self.files.abort_puts();
        self.end_all("worker lost while the process ran");
    }

    /// Rule 6: a failed put loses the worker. Every placed process ends
    /// with the reason, and the worker's stream is closed so it stops.
    fn lose(&self, message: String) {
        eprintln!("xcom: fs-session: {message}");
        self.end_all(&message);
        self.worker.close();
    }

    fn end_all(&self, message: &str) {
        let ids: Vec<ProcId> = self.lock_routes().keys().copied().collect();
        for id in ids {
            let message = message.to_string();
            self.end(id, &Frame::Error { id, message });
        }
    }

    fn serve_stub(&self, mut stream: UnixStream) {
        let Ok(Some(Frame::Spawn(mut spawn))) = read_frame(&mut stream) else {
            return;
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let placement = Frame::Placement {
            id,
            place: Place::Remote,
            reason: "fs-session".into(),
            jobserver: String::new(),
        };
        let Ok(reply) = stream.try_clone() else {
            return;
        };
        if write_frame(&mut stream, &placement).is_err() {
            return;
        }
        self.lock_routes().insert(id, FrameSink::new(reply));
        spawn.id = id;
        self.files.drain_before_spawn();
        if let Err(e) = self.worker.send(&Frame::Spawn(spawn)) {
            let message = format!("cannot reach the worker: {e}");
            return self.end(id, &Frame::Error { id, message });
        }
        self.relay_signals(id, stream);
    }

    fn relay_signals(&self, id: ProcId, mut stream: UnixStream) {
        while let Ok(Some(frame)) = read_frame(&mut stream) {
            if let Frame::Signal { signo, .. } = frame {
                let _ = self.worker.send(&Frame::Signal { id, signo });
            }
        }
        if self.lock_routes().contains_key(&id) {
            let signo = libc::SIGKILL;
            let _ = self.worker.send(&Frame::Signal { id, signo });
        }
    }

    fn forward(&self, id: ProcId, frame: &Frame) {
        let stub = self.lock_routes().get(&id).cloned();
        if let Some(stub) = stub {
            let _ = stub.send(frame);
        }
    }

    fn end(&self, id: ProcId, frame: &Frame) {
        let Some(stub) = self.lock_routes().remove(&id) else {
            return;
        };
        let _ = stub.send(frame);
        stub.close();
    }

    fn lock_routes(&self) -> MutexGuard<'_, HashMap<ProcId, FrameSink>> {
        self.routes.lock().unwrap_or_else(|p| p.into_inner())
    }
}
