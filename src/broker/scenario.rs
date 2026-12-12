//! Runs the broker scenarios in `conformance/scenarios/broker/` against the
//! real broker core. The harness plays every agent and every stub over
//! in-memory streams. `docs/spec/scenarios.md` defines the files.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::core::{Broker, BrokerConfig};
use super::files::exports::{ExportClass, ExportSpec, Exports};
use super::files::served::Served;
use super::files::FileService;
use super::workers::{LossReason, WorkerLink};
use crate::jobserver::{Jobserver, SharedJobserver};
use crate::placement::PlaceMode;
use crate::private_dir::PrivateDir;
use crate::protocol::{decode, read_frame, write_frame, Frame, Place, Spawn};
use crate::sink::FrameSink;

mod wire {
    pub use xcom_proto::file::*;
    pub use xcom_proto::*;
}

/// The JSON form of a frame, shared with the codec's golden vectors.
#[path = "../../crates/xcom-proto/tests/support/cases.rs"]
mod cases;

/// How long an outcome may take to show. A correct broker answers in
/// milliseconds; only a broken one waits this long.
const SETTLE: Duration = Duration::from_secs(3);

/// Frames a broker sends an agent on its own schedule. No scenario pins them.
const UNPINNED: [&str; 3] = ["Probe", "Heartbeat", "File/Invalidate"];

/// Where the worker sees the two exports (`docs/spec/scenarios.md`, "File").
const WRITABLE_EXPORT: &str = "/xcom-scenario/w";
const READ_ONLY_EXPORT: &str = "/xcom-scenario/ro";

fn scenario_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("conformance/scenarios/broker")
}

/// Runs one scenario file and panics with every outcome it missed.
fn run(name: &str) {
    let path = scenario_dir().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let doc: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    assert_eq!(
        doc["name"], name,
        "{path:?}: name differs from the file name"
    );
    let mut world = World::new(&doc["workers"]);
    for step in doc["steps"].as_array().expect("a steps array") {
        world.step(step);
    }
    let failures = world.check(&doc["outcome"]);
    world.tear_down();
    assert!(
        failures.is_empty(),
        "scenario {name} missed its outcome:\n  {}",
        failures.join("\n  ")
    );
}

/// The broker under test and the parties the harness plays.
struct World {
    root: PathBuf,
    broker: Arc<Broker>,
    agents: Vec<Agent>,
    stubs: BTreeMap<String, Stub>,
    hub: Arc<crate::live::hub::Hub>,
    _dirs: [PrivateDir; 2],
}

impl World {
    fn new(workers: &Value) -> Self {
        Self::in_mode(workers, PlaceMode::Remote)
    }

    fn in_mode(workers: &Value, mode: PlaceMode) -> Self {
        let export = PrivateDir::create("scenario-export").expect("an export directory");
        let jobs = PrivateDir::create("scenario-jobs").expect("a jobserver directory");
        let root = export
            .path()
            .canonicalize()
            .expect("a canonical export root");
        let names: Vec<&str> = workers
            .as_array()
            .expect("a workers array")
            .iter()
            .map(|w| w.as_str().expect("a worker name"))
            .collect();
        fill_exports(&root);
        let (links, agents, feeds) = agents_for(&names, &root);
        let hub = Arc::new(crate::live::hub::Hub::silent());
        let config = BrokerConfig {
            mode,
            roots: vec![root.clone()],
            writable: vec![root.clone()],
            log: None,
            rerun_on_loss: true,
            rerun_every_placed: false,
            clean_up_lost: true,
            home_box: Jobserver::create_by_path(jobs.path(), 64).expect("home's jobserver"),
            shared: Arc::new(SharedJobserver::create(jobs.path(), 16).expect("a jobserver")),
            slope: 0.0,
            speeds: Vec::new(),
            programs: Vec::new(),
            hub: Arc::clone(&hub),
        };
        let broker = Arc::new(Broker::new(config, links));
        for (index, feed) in feeds.into_iter().enumerate() {
            let broker = Arc::clone(&broker);
            std::thread::spawn(move || broker.route_worker_frames(index, feed));
        }
        agents.iter().for_each(Agent::wait_until_read);
        World {
            root,
            broker,
            agents,
            stubs: BTreeMap::new(),
            hub,
            _dirs: [export, jobs],
        }
    }

    fn step(&mut self, step: &Value) {
        if let Some(stub) = step["spawn"].as_str() {
            return self.spawn(stub, step);
        }
        let from = step["from"]
            .as_str()
            .expect("a step spawns or has a sender");
        let bytes = input_bytes(step);
        self.agent(from).send(bytes);
    }

    /// Opens a stub, has the broker place its process on the named worker,
    /// and waits for the `Spawn` to reach that worker.
    fn spawn(&mut self, stub: &str, step: &Value) {
        let on = self.index_of(step["on"].as_str().expect("spawn names a worker"));
        self.steer_to(on);
        let (mut client, server) = UnixStream::pair().expect("a socket pair");
        let broker = Arc::clone(&self.broker);
        std::thread::spawn(move || broker.serve_stub(server));
        let request = Frame::Spawn(self.spawn_request(stub));
        write_frame(&mut client, &request).expect("the stub's spawn is sent");
        client
            .set_read_timeout(Some(SETTLE))
            .expect("a read timeout");
        let id = match read_frame(&mut client) {
            Ok(Some(Frame::Placement {
                id,
                place: Place::Remote,
                ..
            })) => id,
            other => panic!("stub {stub}: expected a remote placement, got {other:?}"),
        };
        assert_eq!(
            Some(id),
            step["id"].as_u64(),
            "stub {stub}: placed as id {id}"
        );
        let spawned = |frames: &[Frame]| {
            let is_ours = |f: &Frame| matches!(f, Frame::Spawn(s) if s.id == id);
            frames.iter().any(is_ours)
        };
        let agent = &self.agents[on];
        assert!(
            agent.inbox.wait_until(|r| spawned(&r.frames())),
            "worker {}: no Spawn for id {id}",
            agent.name
        );
        client.set_read_timeout(None).expect("no read timeout");
        self.stubs.insert(stub.to_string(), Stub::listen(client));
    }

    /// Placement is policy, not wire. In forced remote mode the reference
    /// broker takes the worker with the highest rate, so the chosen worker
    /// reports capacity and the others none.
    fn steer_to(&self, chosen: usize) {
        for (index, link) in self.broker.workers_snapshot().iter().enumerate() {
            let capacity_milli = if index == chosen { 8000 } else { 0 };
            link.set_report(capacity_milli, 1000);
        }
    }

    fn spawn_request(&self, stub: &str) -> Spawn {
        let argv = ["rustc", "--crate-type", "lib", "--crate-name", stub];
        Spawn {
            id: 0,
            argv: argv.iter().map(|a| a.as_bytes().to_vec()).collect(),
            cwd: self.root.as_os_str().as_bytes().to_vec(),
            env: Vec::new(),
            nice: 0,
        }
    }

    fn index_of(&self, worker: &str) -> usize {
        let found = self.agents.iter().position(|a| a.name == worker);
        found.unwrap_or_else(|| panic!("no worker {worker}"))
    }

    fn agent(&self, worker: &str) -> &Agent {
        &self.agents[self.index_of(worker)]
    }

    fn check(&self, outcome: &Value) -> Vec<String> {
        let mut failures = Vec::new();
        for (stub, want) in outcome["stubs"].as_object().expect("outcome.stubs") {
            let got = self.stubs[stub].received();
            if let Some(mismatch) = frames_mismatch(&got, want) {
                failures.push(format!("stub {stub}: {mismatch}"));
            }
        }
        for (worker, want) in outcome["workers"].as_object().expect("outcome.workers") {
            failures.extend(self.check_worker(worker, want));
        }
        failures.extend(self.check_violation(&outcome["violation"]));
        failures
    }

    fn check_worker(&self, worker: &str, want: &Value) -> Vec<String> {
        let mut failures = Vec::new();
        let agent = self.agent(worker);
        let want_closed = want["closed"].as_bool().expect("workers.*.closed");
        let closed = match want_closed {
            true => agent.inbox.wait_until(|r| r.closed),
            false => agent.inbox.snapshot().closed,
        };
        if closed != want_closed {
            failures.push(format!(
                "worker {worker}: closed is {closed}, want {want_closed}"
            ));
        }
        let want = want["received"].as_array().expect("workers.*.received");
        // A read is answered on a thread of its own, after the broker reads on.
        agent
            .inbox
            .wait_until(|r| received_mismatch(&r.frames(), want).is_none());
        if let Some(mismatch) = received_mismatch(&agent.inbox.snapshot().frames(), want) {
            failures.push(format!("worker {worker}: {mismatch}"));
        }
        failures
    }

    /// `null`: no worker may be lost. Otherwise the named worker MUST be
    /// lost for a violation that matches every key the scenario gives.
    fn check_violation(&self, want: &Value) -> Vec<String> {
        let records: Vec<(String, Option<Value>)> = self
            .broker
            .workers_snapshot()
            .iter()
            .map(|link| (link.name.clone(), violation_record(link)))
            .collect();
        let named = want["worker"].as_str();
        let mut failures = Vec::new();
        for (worker, got) in records {
            match (named == Some(worker.as_str()), got) {
                (true, None) => failures.push(format!("worker {worker}: no violation recorded")),
                (true, Some(got)) if !record_matches(want, &got) => {
                    failures.push(format!("worker {worker}: violation {got}, want {want}"))
                }
                (true, Some(_)) => {}
                (false, Some(got)) => failures.push(format!("worker {worker}: lost, {got}")),
                (false, None) => {}
            }
        }
        failures
    }

    /// Ends the stubs first, so the broker's counts drain, then the run.
    fn tear_down(mut self) {
        self.stubs.clear();
        self.broker.shut_down_workers(&|| false);
        self.agents.iter_mut().for_each(|a| drop(a.feed.take()));
    }
}

/// What the broker recorded about a worker it lost: the violation, or the
/// other reason it lost the worker.
fn violation_record(link: &WorkerLink) -> Option<Value> {
    let record = match link.loss()? {
        LossReason::Violation(v) => json!({
            "worker": link.name,
            "kind": v.breach.as_str(),
            "frame": v.frame,
            "tag": v.tag,
            "id": v.id,
        }),
        other => json!({ "worker": link.name, "reason": other.as_str() }),
    };
    Some(record)
}

/// Every key the scenario gives has the same value in the record.
fn record_matches(want: &Value, got: &Value) -> bool {
    let want = want.as_object().expect("a violation object");
    want.iter().all(|(key, value)| got.get(key) == Some(value))
}

/// The exports' files (`docs/spec/scenarios.md`, "File"): `w/f`, a link
/// `w/escape` out of the export, `ro/r`, and what `ro` holds but does not
/// serve: `ro/untracked` and `ro/.git/config`.
fn fill_exports(root: &Path) {
    let (w, ro) = (root.join("w"), root.join("ro"));
    for dir in [&w, &ro, &ro.join(".git")] {
        std::fs::create_dir(dir).expect("an export directory");
    }
    std::fs::write(w.join("f"), b"inside\n").expect("w/f");
    std::os::unix::fs::symlink("/etc/passwd", w.join("escape")).expect("w/escape");
    std::fs::write(ro.join("r"), b"read-only\n").expect("ro/r");
    std::fs::write(ro.join("untracked"), b"not served\n").expect("ro/untracked");
    std::fs::write(ro.join(".git/config"), b"[core]\n").expect("ro/.git/config");
}

/// The exports as the worker sees them, each backed by a directory in `root`.
fn shown_exports(root: &Path) -> Exports {
    let shown = |path: &str, class, dir: &str| {
        let served =
            (class == ExportClass::ReadOnly).then(|| Arc::new(Served::of_files([b"r".to_vec()])));
        let spec = ExportSpec {
            path: path.into(),
            class,
            served,
        };
        (spec, root.join(dir))
    };
    Exports::open_shown(&[
        shown(WRITABLE_EXPORT, ExportClass::Writable, "w"),
        shown(READ_ONLY_EXPORT, ExportClass::ReadOnly, "ro"),
    ])
}

/// Links, the parties behind them, and the streams the broker reads.
fn agents_for(names: &[&str], root: &Path) -> (Vec<WorkerLink>, Vec<Agent>, Vec<Feed>) {
    let mut out = (Vec::new(), Vec::new(), Vec::new());
    for name in names {
        let inbox = Inbox::default();
        let sink = FrameSink::new(inbox.writer());
        let exports = shown_exports(root);
        let files = FileService::new(exports, sink.clone()).expect("a file service");
        out.0
            .push(WorkerLink::in_memory(name, sink, Some(Arc::new(files))));
        let (feed, chunks, reading) = Feed::new();
        out.1.push(Agent {
            name: name.to_string(),
            feed: Some(chunks),
            reading,
            inbox,
        });
        out.2.push(feed);
    }
    out
}

/// The frame bytes of a step, checked against the fields beside them.
fn input_bytes(step: &Value) -> Vec<u8> {
    let hex = step["hex"].as_str().expect("a step frame has hex");
    let bytes = cases::from_hex(hex).expect("valid hex");
    let frame = decode(&bytes[4..]).unwrap_or_else(|e| panic!("{hex}: {e}"));
    let (variant, fields) = cases::describe(&frame);
    assert_eq!(step["frame"], variant.frame, "{hex}: frame name");
    assert_eq!(
        step["file"].as_str(),
        variant.file,
        "{hex}: file frame name"
    );
    assert_eq!(step["fields"], fields, "{hex}: fields");
    bytes
}

/// `Stdout`, or `File/Done` for a file frame.
fn name_of(frame: &Frame) -> String {
    let (variant, _) = cases::describe(frame);
    match variant.file {
        Some(file) => format!("File/{file}"),
        None => variant.frame.to_string(),
    }
}

/// The frames a worker received, less the unpinned ones, against the
/// wanted list: a name matches by name, an object as a wanted frame.
fn received_mismatch(got: &[Frame], want: &[Value]) -> Option<String> {
    let got: Vec<&Frame> = got
        .iter()
        .filter(|f| !UNPINNED.contains(&name_of(f).as_str()))
        .collect();
    let matches = |(frame, wanted): (&&Frame, &Value)| match wanted.as_str() {
        Some(name) => name_of(frame) == name,
        None => record_matches(wanted, &shown(frame)),
    };
    let all_match = got.len() == want.len() && got.iter().zip(want).all(matches);
    let seen: Vec<Value> = got.iter().map(|f| shown(f)).collect();
    (!all_match).then(|| format!("received {}, want {}", json!(seen), json!(want)))
}

/// Each wanted frame matches the frame received at its place on every key
/// it gives; `frame` and `file` name the frame. `None` when all match.
fn frames_mismatch(got: &[Frame], want: &Value) -> Option<String> {
    let want = want.as_array().expect("a list of frames");
    let shown: Vec<Value> = got.iter().map(shown).collect();
    let same_length = shown.len() == want.len();
    let all_match = shown.iter().zip(want).all(|(g, w)| record_matches(w, g));
    let mismatch = format!("received {}, want {}", json!(shown), json!(want));
    (!(same_length && all_match)).then_some(mismatch)
}

fn shown(frame: &Frame) -> Value {
    let (variant, mut fields) = cases::describe(frame);
    fields["frame"] = json!(variant.frame);
    if let Some(file) = variant.file {
        fields["file"] = json!(file);
    }
    fields
}

/// One agent the harness plays: what it sends the broker, and what the
/// broker sent it.
struct Agent {
    name: String,
    feed: Option<mpsc::Sender<Vec<u8>>>,
    /// A signal each time the broker's reader has used up what it was
    /// given and asks for more: the frame before has been handled.
    reading: mpsc::Receiver<()>,
    inbox: Inbox,
}

impl Agent {
    /// Sends one frame and waits until the broker has handled it, or has
    /// stopped reading this worker.
    fn send(&self, bytes: Vec<u8>) {
        let Some(feed) = &self.feed else { return };
        if feed.send(bytes).is_ok() {
            self.wait_until_read();
        }
    }

    fn wait_until_read(&self) {
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.reading.recv_timeout(SETTLE) {
            panic!("worker {}: the broker did not read on", self.name);
        }
    }
}

/// The broker's view of one worker stream: one frame per chunk.
struct Feed {
    chunks: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
    reading: mpsc::Sender<()>,
}

impl Feed {
    fn new() -> (Self, mpsc::Sender<Vec<u8>>, mpsc::Receiver<()>) {
        let (chunks_in, chunks) = mpsc::channel();
        let (reading, reading_out) = mpsc::channel();
        let feed = Feed {
            chunks,
            chunk: Vec::new(),
            at: 0,
            reading,
        };
        (feed, chunks_in, reading_out)
    }
}

impl Read for Feed {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            let _ = self.reading.send(());
            match self.chunks.recv() {
                Ok(chunk) => (self.chunk, self.at) = (chunk, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.chunk.len() - self.at);
        out[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// What the broker wrote to one agent, and whether it closed the stream.
#[derive(Clone, Default)]
struct Inbox(Arc<(Mutex<Received>, Condvar)>);

#[derive(Clone, Default)]
struct Received {
    bytes: Vec<u8>,
    closed: bool,
}

impl Received {
    fn frames(&self) -> Vec<Frame> {
        let mut reader = self.bytes.as_slice();
        std::iter::from_fn(|| read_frame(&mut reader).expect("the broker writes whole frames"))
            .collect()
    }
}

impl Inbox {
    fn writer(&self) -> InboxWriter {
        InboxWriter(self.clone())
    }

    fn snapshot(&self) -> Received {
        self.0 .0.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// True once `done` holds, false if it does not within `SETTLE`.
    fn wait_until(&self, done: impl Fn(&Received) -> bool) -> bool {
        let (lock, changed) = &*self.0;
        let deadline = Instant::now() + SETTLE;
        let mut received = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !done(&received) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            received = changed.wait_timeout(received, left).unwrap().0;
        }
        true
    }

    fn update(&self, change: impl FnOnce(&mut Received)) {
        let (lock, changed) = &*self.0;
        change(&mut lock.lock().unwrap_or_else(|p| p.into_inner()));
        changed.notify_all();
    }
}

/// The broker's end of an agent stream. Dropping it is the broker closing
/// the stream.
struct InboxWriter(Inbox);

impl Write for InboxWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(|r| r.bytes.extend_from_slice(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for InboxWriter {
    fn drop(&mut self) {
        self.0.update(|r| r.closed = true);
    }
}

/// One stub the harness plays, after its placement: the frames the broker
/// relays to it. Dropping it is the stub ending.
struct Stub {
    frames: mpsc::Receiver<Frame>,
    stream: UnixStream,
}

impl Drop for Stub {
    /// The reader thread holds a second handle, so a plain drop would leave
    /// the connection open and the broker would never see the stub end.
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

impl Stub {
    fn listen(stream: UnixStream) -> Self {
        let (tx, frames) = mpsc::channel();
        let mut reader = stream.try_clone().expect("a second handle");
        std::thread::spawn(move || {
            while let Ok(Some(frame)) = read_frame(&mut reader) {
                if tx.send(frame).is_err() {
                    return;
                }
            }
        });
        Stub { frames, stream }
    }

    /// Every frame up to the last one a stub reads (`Exit`, `Error` or
    /// `Rerun`), or what came within `SETTLE` if none does.
    fn received(&self) -> Vec<Frame> {
        let deadline = Instant::now() + SETTLE;
        let mut got = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.frames.recv_timeout(left) {
                Ok(frame) => {
                    let last = matches!(
                        frame,
                        Frame::Exit { .. } | Frame::Error { .. } | Frame::Rerun { .. }
                    );
                    got.push(frame);
                    if last {
                        return got;
                    }
                }
                Err(_) => return got,
            }
        }
    }
}

macro_rules! scenarios {
    ($($name:ident),* $(,)?) => {
        $(#[test] fn $name() { run(stringify!($name)); })*

        /// Every file in the directory has a test, so a new file cannot
        /// sit there unrun.
        #[test]
        fn every_scenario_file_has_a_test() {
            let known = [$(stringify!($name)),*];
            let dir = std::fs::read_dir(scenario_dir()).expect("the scenario directory");
            let mut unrun: Vec<String> = dir
                .map(|e| e.expect("an entry").path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .filter_map(|p| Some(p.file_stem()?.to_string_lossy().into_owned()))
                .filter(|n| !known.contains(&n.as_str()))
                .collect();
            unrun.sort();
            assert!(unrun.is_empty(), "scenario files with no test: {unrun:?}");
        }
    };
}

scenarios! {
    honest_workers_are_served,
    started_for_another_workers_process,
    stdout_for_another_workers_process,
    stderr_for_another_workers_process,
    exit_for_another_workers_process,
    error_for_another_workers_process,
    stats_for_another_workers_process,
    output_for_a_process_never_placed,
    output_for_an_ended_process,
    spawn_from_a_worker,
    signal_from_a_worker,
    placement_from_a_worker,
    rerun_from_a_worker,
    probe_from_a_worker,
    file_reply_from_a_worker,
    create_for_another_workers_process,
    mkdir_for_another_workers_process,
    put_for_another_workers_process,
    reads_while_a_process_runs,
    file_requests_with_no_process_placed,
    read_after_the_last_process_ended,
    read_outside_every_root,
    read_through_dot_dot,
    read_through_a_symlink,
    write_outside_every_root,
    write_in_a_read_only_root,
    read_of_an_untracked_file,
    read_of_the_git_directory,
    listing_that_leaves_out_unexported_names,
    read_of_a_missing_file,
    missing_and_withheld_names_get_the_same_reply,
    withheld_read_taints_the_processes_live_on_its_worker,
    error_from_the_worker_runs_the_process_at_home,
}

/// Races between a worker's loss and the frames queued behind it, which a
/// scenario file cannot pin: either outcome is right, an `Exit` with output
/// missing is not.
mod loss_race {
    use super::*;
    use crate::protocol::ExitStatus;

    fn encoded(frame: &Frame) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, frame).expect("encodes");
        bytes
    }

    /// Places a process on the only worker and waits for its `Spawn`.
    fn place(world: &World, name: &str) -> (UnixStream, u64) {
        world.steer_to(0);
        let (mut client, server) = UnixStream::pair().expect("a socket pair");
        let broker = Arc::clone(&world.broker);
        std::thread::spawn(move || broker.serve_stub(server));
        write_frame(&mut client, &Frame::Spawn(world.spawn_request(name))).expect("spawn sent");
        let id = match read_frame(&mut client) {
            Ok(Some(Frame::Placement {
                id,
                place: Place::Remote,
                ..
            })) => id,
            other => panic!("expected a remote placement, got {other:?}"),
        };
        let spawned = |frames: &[Frame]| {
            frames
                .iter()
                .any(|f| matches!(f, Frame::Spawn(s) if s.id == id))
        };
        assert!(world.agents[0].inbox.wait_until(|r| spawned(&r.frames())));
        (client, id)
    }

    fn brief(frame: &Frame) -> String {
        match frame {
            Frame::Stdout { bytes, .. } if bytes.len() > 16 => {
                format!("Stdout[{} bytes]", bytes.len())
            }
            Frame::Stdout { bytes, .. } => format!("Stdout[{}]", String::from_utf8_lossy(bytes)),
            Frame::Exit { status, .. } => format!("Exit[{status:?}]"),
            Frame::Rerun { reason, .. } => format!("Rerun[{reason}]"),
            other => name_of(other),
        }
    }

    fn read_to_end(mut client: UnixStream) -> Vec<String> {
        client.set_read_timeout(Some(SETTLE)).expect("a timeout");
        let mut got = Vec::new();
        while let Ok(Some(frame)) = read_frame(&mut client) {
            let last = matches!(
                frame,
                Frame::Exit { .. } | Frame::Error { .. } | Frame::Rerun { .. }
            );
            got.push(brief(&frame));
            if last {
                break;
            }
        }
        got
    }

    fn wait_until_lost(world: &World) {
        let deadline = Instant::now() + SETTLE;
        while world.broker.worker(0).loss().is_none() {
            assert!(Instant::now() < deadline, "the worker was never lost");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn exit_is_not_forwarded_past_output_dropped_at_the_loss() {
        let mut world = World::new(&json!(["a"]));
        let (client, id) = place(&world, "s");
        let agent = &world.agents[0];
        // Larger than the socket buffer, so the lane blocks on the stub
        // while the frames behind it queue up.
        agent.send(encoded(&Frame::Stdout {
            id,
            bytes: vec![b'a'; 4 << 20],
        }));
        std::thread::sleep(Duration::from_millis(300));
        agent.send(encoded(&Frame::Stdout {
            id,
            bytes: b"TAIL".to_vec(),
        }));
        agent.send(encoded(&Frame::Exit {
            id,
            status: ExitStatus::Code(0),
        }));
        drop(world.agents[0].feed.take());
        wait_until_lost(&world);
        let got = read_to_end(client);
        let complete = got == ["Stdout[4194304 bytes]", "Stdout[TAIL]", "Exit[Code(0)]"];
        let rerun = got.last().is_some_and(|l| l.starts_with("Rerun["));
        assert!(
            complete || rerun,
            "the stub got an Exit with output missing: {got:?}"
        );
        world.tear_down();
    }

    #[test]
    fn exit_with_the_stream_ending_right_after_never_loses_output() {
        let rounds = 50;
        let mut lost = 0;
        for _ in 0..rounds {
            let mut world = World::new(&json!(["a"]));
            let (client, id) = place(&world, "s");
            let mut chunk = encoded(&Frame::Stdout {
                id,
                bytes: b"TAIL".to_vec(),
            });
            chunk.extend(encoded(&Frame::Exit {
                id,
                status: ExitStatus::Code(0),
            }));
            let feed = world.agents[0].feed.take().expect("a feed");
            feed.send(chunk).expect("fed");
            drop(feed);
            let got = read_to_end(client);
            match got
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice()
            {
                ["Stdout[TAIL]", "Exit[Code(0)]"] => {}
                ["Exit[Code(0)]"] => lost += 1,
                [.., last] if last.starts_with("Rerun[") => {}
                other => panic!("unexpected: {other:?}"),
            }
            world.tear_down();
        }
        assert_eq!(
            lost, 0,
            "{lost} of {rounds} rounds forwarded Exit 0 with the output lost"
        );
    }

    /// Opens a stub that asks for a placement and does not wait for it.
    fn ask_to_place(world: &World, name: &str) -> UnixStream {
        let (mut client, server) = UnixStream::pair().expect("a socket pair");
        let broker = Arc::clone(&world.broker);
        std::thread::spawn(move || broker.serve_stub(server));
        write_frame(&mut client, &Frame::Spawn(world.spawn_request(name))).expect("spawn sent");
        client
    }

    fn wait_for_job(world: &World, what: &str, ready: impl Fn(&crate::live::state::Job) -> bool) {
        let deadline = Instant::now() + SETTLE * 3;
        while !ready(&world.hub.snapshot().job) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_process_still_waiting_for_a_slot_at_the_end_of_the_run_is_said_to_have_exited() {
        let mut world = World::in_mode(&json!(["a"]), PlaceMode::Auto);
        world.steer_to(0);
        // Every slot of the pool taken, so the next process has to wait.
        let slots = world.broker.pooled_threads() as u32;
        let _placed: Vec<_> = (0..slots)
            .map(|n| ask_to_place(&world, &format!("s{n}")))
            .collect();
        wait_for_job(&world, "every slot taken", |job| job.running == slots);
        let _waiting = ask_to_place(&world, "waits");
        wait_for_job(&world, "a process to queue", |job| job.queued == 1);
        world.broker.shut_down_workers(&|| false);
        let job = world.hub.snapshot().job;
        assert_eq!(job.queued, 0, "a process still waiting has no end: {job:?}");
        assert_eq!(job.done, slots + 1, "every process has its end: {job:?}");
        world.agents.iter_mut().for_each(|a| drop(a.feed.take()));
    }
}
