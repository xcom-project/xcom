//! Which worker may speak of which process (issue 15). A process id is
//! scoped to the worker it was placed on: a frame from worker W that names
//! process X is taken only while X is placed on W and has not ended. A
//! frame that only a stub or the broker sends is refused from a worker,
//! whatever it names. Directions are those of `docs/spec/frames.md` and
//! `docs/spec/files.md`.
//!
//! The scope also says which processes of which runs are live on a worker:
//! a worker reads and writes home's files only for those runs (`files`),
//! and a withheld path taints the processes live when it was asked for.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, MutexGuard};

use crate::fs::wire::FileFrame;
use crate::protocol::{Frame, ProcId};

/// What a worker's frame did wrong, as the log and the scenarios name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breach {
    /// A frame a worker never sends.
    WrongDirection,
    /// An id no worker was given.
    NotPlaced,
    /// An id placed on another worker.
    OtherWorker,
    /// An id of this worker's that has ended.
    Ended,
    /// A file path that is not absolute, or has an empty, `.` or `..`
    /// component.
    BadPath,
    /// A file path under no export root, and on the way to none.
    OutsideRoots,
    /// More reads in flight than an honest worker has: it is not reading
    /// its stream, or it floods.
    TooManyReads,
    /// More unfinished puts than an honest worker has.
    TooManyPuts,
}

impl Breach {
    pub fn as_str(self) -> &'static str {
        match self {
            Breach::WrongDirection => "wrong_direction",
            Breach::NotPlaced => "not_placed",
            Breach::OtherWorker => "other_worker",
            Breach::Ended => "ended",
            Breach::BadPath => "bad_path",
            Breach::OutsideRoots => "outside_roots",
            Breach::TooManyReads => "too_many_reads",
            Breach::TooManyPuts => "too_many_puts",
        }
    }
}

/// One refused frame: what it broke, its name and tag, and the process it
/// named, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Violation {
    pub breach: Breach,
    /// `Stdout`, or `File/Create` for a file frame.
    pub frame: &'static str,
    pub tag: u8,
    pub id: Option<ProcId>,
}

impl Violation {
    /// `frame` from a worker broke `breach`; the id is the process it
    /// names, if any.
    pub fn of(breach: Breach, frame: &Frame) -> Self {
        let (name, tag) = name_and_tag(frame);
        let id = match named_process(frame) {
            Named::Nothing => None,
            Named::Process(id) => Some(id),
            Named::WrongDirection(id) => id,
        };
        Violation {
            breach,
            frame: name,
            tag,
            id,
        }
    }
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = self.id.map_or("none".to_string(), |id| id.to_string());
        write!(
            f,
            "kind={} frame={} tag={} id={id}",
            self.breach.as_str(),
            self.frame,
            self.tag
        )
    }
}

/// A run: one command's processes and the roots they read. One broker
/// serves one run, `THIS_RUN`; the read scope is kept per run, so a broker
/// that serves several needs no new rule.
pub type RunId = u64;

/// The only run of this broker.
pub const THIS_RUN: RunId = 0;

/// Every id placed on a worker this run, and whether it still runs there.
/// Ended ids stay, so a late frame is told apart from a made-up one; that
/// is 32 bytes or so a process for the run.
#[derive(Default)]
pub struct Scope {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    placed: HashMap<ProcId, Placed>,
    /// Live processes by worker and run; a pair with none is removed.
    live: HashMap<(usize, RunId), BTreeSet<ProcId>>,
}

#[derive(Debug, Clone, Copy)]
struct Placed {
    worker: usize,
    run: RunId,
    live: bool,
}

impl Scope {
    /// `id` of `run` runs on `worker` from now on. Called before its
    /// `Spawn` is sent, so its first file request finds it live.
    pub fn place(&self, id: ProcId, (worker, run): (usize, RunId)) {
        let mut state = self.lock();
        let placed = Placed {
            worker,
            run,
            live: true,
        };
        if let Some(old) = state.placed.insert(id, placed) {
            state.ended(id, old);
        }
        state.live.entry((worker, run)).or_default().insert(id);
    }

    /// `id` has ended or left its worker; its worker may name it no more.
    pub fn end(&self, id: ProcId) {
        let mut state = self.lock();
        let Some(placed) = state.placed.get_mut(&id) else {
            return;
        };
        let was = *placed;
        placed.live = false;
        state.ended(id, was);
    }

    /// The runs with a live process on `worker`: the runs whose files it
    /// may read and write now.
    pub fn live_runs(&self, worker: usize) -> BTreeSet<RunId> {
        let state = self.lock();
        let on_worker = state.live.keys().filter(|(w, _)| *w == worker);
        on_worker.map(|(_, run)| *run).collect()
    }

    /// The processes of `run` live on `worker` now. Read when a request
    /// comes off the worker's stream, it holds whichever process made it.
    pub fn live_processes(&self, worker: usize, run: RunId) -> BTreeSet<ProcId> {
        let state = self.lock();
        state.live.get(&(worker, run)).cloned().unwrap_or_default()
    }

    /// Whether `worker` may send `frame`.
    pub fn check(&self, worker: usize, frame: &Frame) -> Result<(), Violation> {
        let (name, tag) = name_and_tag(frame);
        let refuse = |breach, id| Violation {
            breach,
            frame: name,
            tag,
            id,
        };
        let id = match named_process(frame) {
            Named::WrongDirection(id) => return Err(refuse(Breach::WrongDirection, id)),
            Named::Nothing => return Ok(()),
            Named::Process(id) => id,
        };
        match self.lock().placed.get(&id) {
            None => Err(refuse(Breach::NotPlaced, Some(id))),
            Some(p) if p.worker != worker => Err(refuse(Breach::OtherWorker, Some(id))),
            Some(p) if !p.live => Err(refuse(Breach::Ended, Some(id))),
            Some(_) => Ok(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl State {
    /// Takes `id` out of its worker's live processes, if it was live.
    fn ended(&mut self, id: ProcId, was: Placed) {
        if !was.live {
            return;
        }
        let key = (was.worker, was.run);
        if let Some(ids) = self.live.get_mut(&key) {
            ids.remove(&id);
            if ids.is_empty() {
                self.live.remove(&key);
            }
        }
    }
}

/// What a frame from a worker names.
enum Named {
    Nothing,
    Process(ProcId),
    /// A frame a worker never sends, with the id it carries, if any.
    WrongDirection(Option<ProcId>),
}

fn named_process(frame: &Frame) -> Named {
    match frame {
        Frame::Started { id, .. }
        | Frame::Stdout { id, .. }
        | Frame::Stderr { id, .. }
        | Frame::Exit { id, .. }
        | Frame::Error { id, .. }
        | Frame::Stats { id, .. } => Named::Process(*id),
        Frame::Hello(_) | Frame::Heartbeat { .. } => Named::Nothing,
        Frame::File(file) => named_by_file(file),
        Frame::Spawn(spawn) => Named::WrongDirection(Some(spawn.id)),
        Frame::Signal { id, .. } | Frame::Placement { id, .. } | Frame::Rerun { id, .. } => {
            Named::WrongDirection(Some(*id))
        }
        Frame::Probe { .. } => Named::WrongDirection(None),
    }
}

/// A file request names a process only as the writer of what it makes.
/// Reads carry no process: they are scoped by the worker's live runs.
fn named_by_file(file: &FileFrame) -> Named {
    match file {
        FileFrame::Create { writer, .. }
        | FileFrame::Mkdir { writer, .. }
        | FileFrame::Put { writer, .. } => writer.map_or(Named::Nothing, Named::Process),
        FileFrame::Dir { .. }
        | FileFrame::Get { .. }
        | FileFrame::Stat { .. }
        | FileFrame::Roots { .. }
        | FileFrame::Rename { .. }
        | FileFrame::Unlink { .. }
        | FileFrame::Rmdir { .. }
        | FileFrame::SetAttr { .. }
        | FileFrame::Chunk { .. } => Named::Nothing,
        FileFrame::Listing { .. }
        | FileFrame::Content { .. }
        | FileFrame::Failed { .. }
        | FileFrame::Invalidate { .. }
        | FileFrame::Attrs { .. }
        | FileFrame::Done { .. }
        | FileFrame::RootList { .. }
        | FileFrame::PutFailed { .. } => Named::WrongDirection(None),
    }
}

/// The frame's name as `docs/spec/frames.md` gives it, and its tag.
fn name_and_tag(frame: &Frame) -> (&'static str, u8) {
    match frame {
        Frame::Hello(_) => ("Hello", 1),
        Frame::Spawn(_) => ("Spawn", 2),
        Frame::Started { .. } => ("Started", 3),
        Frame::Stdout { .. } => ("Stdout", 4),
        Frame::Stderr { .. } => ("Stderr", 5),
        Frame::Exit { .. } => ("Exit", 6),
        Frame::Signal { .. } => ("Signal", 7),
        Frame::Heartbeat { .. } => ("Heartbeat", 8),
        Frame::Error { .. } => ("Error", 9),
        Frame::Placement { .. } => ("Placement", 10),
        Frame::File(file) => (file_name(file), 11),
        Frame::Rerun { .. } => ("Rerun", 12),
        Frame::Stats { .. } => ("Stats", 13),
        Frame::Probe { .. } => ("Probe", 14),
    }
}

fn file_name(file: &FileFrame) -> &'static str {
    match file {
        FileFrame::Dir { .. } => "File/Dir",
        FileFrame::Get { .. } => "File/Get",
        FileFrame::Listing { .. } => "File/Listing",
        FileFrame::Content { .. } => "File/Content",
        FileFrame::Chunk { .. } => "File/Chunk",
        FileFrame::Failed { .. } => "File/Failed",
        FileFrame::Invalidate { .. } => "File/Invalidate",
        FileFrame::Stat { .. } => "File/Stat",
        FileFrame::Roots { .. } => "File/Roots",
        FileFrame::Create { .. } => "File/Create",
        FileFrame::Mkdir { .. } => "File/Mkdir",
        FileFrame::Rename { .. } => "File/Rename",
        FileFrame::Unlink { .. } => "File/Unlink",
        FileFrame::Rmdir { .. } => "File/Rmdir",
        FileFrame::SetAttr { .. } => "File/SetAttr",
        FileFrame::Put { .. } => "File/Put",
        FileFrame::Attrs { .. } => "File/Attrs",
        FileFrame::Done { .. } => "File/Done",
        FileFrame::RootList { .. } => "File/RootList",
        FileFrame::PutFailed { .. } => "File/PutFailed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ExitStatus;

    fn stdout(id: ProcId) -> Frame {
        Frame::Stdout {
            id,
            bytes: b"x".to_vec(),
        }
    }

    /// What `scope` finds wrong with `frame` from `worker`.
    fn breach(scope: &Scope, (worker, frame): (usize, &Frame)) -> Option<Breach> {
        scope.check(worker, frame).err().map(|v| v.breach)
    }

    #[test]
    fn a_worker_speaks_only_of_its_own_live_processes() {
        let scope = Scope::default();
        scope.place(1, (0, THIS_RUN));
        scope.place(2, (1, THIS_RUN));
        assert_eq!(breach(&scope, (0, &stdout(1))), None);
        assert_eq!(breach(&scope, (0, &stdout(2))), Some(Breach::OtherWorker));
        assert_eq!(breach(&scope, (0, &stdout(3))), Some(Breach::NotPlaced));
        scope.end(1);
        let exit = Frame::Exit {
            id: 1,
            status: ExitStatus::Code(0),
        };
        assert_eq!(breach(&scope, (0, &exit)), Some(Breach::Ended));
    }

    #[test]
    fn frames_only_a_stub_or_the_broker_sends_are_refused() {
        let scope = Scope::default();
        scope.place(1, (0, THIS_RUN));
        let refused = scope.check(0, &Frame::Probe { nice: 0 }).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "kind=wrong_direction frame=Probe tag=14 id=none"
        );
        let signal = Frame::Signal { id: 1, signo: 9 };
        assert_eq!(breach(&scope, (0, &signal)), Some(Breach::WrongDirection));
        let done = Frame::File(FileFrame::Done { req: 1 });
        assert_eq!(breach(&scope, (0, &done)), Some(Breach::WrongDirection));
    }

    #[test]
    fn a_file_request_names_a_process_only_as_its_writer() {
        let scope = Scope::default();
        scope.place(1, (0, THIS_RUN));
        let create = |writer| {
            Frame::File(FileFrame::Create {
                req: 1,
                path: b"/w/f".to_vec(),
                mode: 0o644,
                exclusive: false,
                writer,
            })
        };
        assert_eq!(breach(&scope, (0, &create(Some(1)))), None);
        assert_eq!(breach(&scope, (0, &create(None))), None);
        assert_eq!(
            breach(&scope, (1, &create(Some(1)))),
            Some(Breach::OtherWorker)
        );
        let get = Frame::File(FileFrame::Get {
            req: 2,
            path: b"/w/f".to_vec(),
        });
        assert_eq!(breach(&scope, (1, &get)), None);
    }

    #[test]
    fn a_worker_has_a_live_run_only_while_a_process_of_it_runs_there() {
        let scope = Scope::default();
        let none = BTreeSet::new();
        let this_run = BTreeSet::from([THIS_RUN]);
        assert_eq!(scope.live_runs(0), none, "before the first spawn");
        scope.place(1, (0, THIS_RUN));
        scope.place(2, (0, THIS_RUN));
        scope.place(3, (1, THIS_RUN));
        assert_eq!(scope.live_runs(0), this_run);
        scope.end(1);
        scope.end(1);
        assert_eq!(scope.live_runs(0), this_run, "process 2 still runs");
        scope.end(2);
        assert_eq!(scope.live_runs(0), none, "after the last exit");
        assert_eq!(scope.live_runs(1), this_run, "worker 1 is apart");
    }

    #[test]
    fn the_live_processes_are_those_placed_on_the_worker_and_not_ended() {
        let scope = Scope::default();
        scope.place(1, (0, THIS_RUN));
        scope.place(2, (0, THIS_RUN));
        scope.place(3, (1, THIS_RUN));
        scope.end(1);
        assert_eq!(scope.live_processes(0, THIS_RUN), BTreeSet::from([2]));
        assert_eq!(scope.live_processes(1, THIS_RUN), BTreeSet::from([3]));
        assert!(scope.live_processes(0, THIS_RUN + 1).is_empty());
    }

    #[test]
    fn a_violation_names_the_writer_of_a_file_request() {
        let create = Frame::File(FileFrame::Create {
            req: 1,
            path: b"/etc/x".to_vec(),
            mode: 0o644,
            exclusive: false,
            writer: Some(4),
        });
        assert_eq!(
            Violation::of(Breach::OutsideRoots, &create).to_string(),
            "kind=outside_roots frame=File/Create tag=11 id=4"
        );
    }
}
