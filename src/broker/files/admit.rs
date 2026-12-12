//! Whether a worker's file request is served (`docs/spec/files.md`, "Read
//! scope"). A path that leaves the exports is never honest: `xcomfs` builds
//! every path from names home listed under the roots, so the worker is
//! hostile. A request while none of the service's run is live on the worker
//! can be honest, and is answered with `EACCES`: the agent's FUSE threads
//! and its process lanes write the stream apart, so a request from a
//! process's last moments can follow its `Exit`, and any program of the
//! worker's account can touch the mount between processes.

use std::collections::BTreeSet;
use std::time::Duration;

use crate::broker::scope::{Breach, RunId};
use crate::fs::wire::FileFrame;

use super::exports::Place;
use super::limits::MAX_PENDING_PUTS;
use super::{FileService, Lost};

/// What home does with a file request that names only paths in the exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Serve,
    /// Answered with this errno and not looked at further.
    Refuse(i32),
}

/// The errno for a request while none of the run is live on the worker.
const NOT_LIVE: i32 = libc::EACCES;

impl FileService {
    /// Whether `frame` is served, given the runs with a live process on the
    /// worker. `Err` is a breach that makes the worker hostile.
    pub fn admit(&self, frame: &FileFrame, live: &BTreeSet<RunId>) -> Result<Admission, Breach> {
        for path in paths_of(frame) {
            match self.exports.locate(path) {
                Err(_) => return Err(Breach::BadPath),
                Ok(Place::Outside) => return Err(Breach::OutsideRoots),
                Ok(Place::Inside { .. } | Place::Above { .. }) => {}
            }
        }
        let scoped = !matches!(frame, FileFrame::Chunk { .. });
        if scoped && !live.contains(&self.run) {
            return Ok(Admission::Refuse(NOT_LIVE));
        }
        self.within_limits(frame)?;
        Ok(Admission::Serve)
    }

    /// An honest worker has a handful of reads and puts in flight (see
    /// `limits`); one with more is flooding home.
    fn within_limits(&self, frame: &FileFrame) -> Result<(), Breach> {
        match frame {
            FileFrame::Put { .. } if self.pending_puts() >= MAX_PENDING_PUTS => {
                Err(Breach::TooManyPuts)
            }
            FileFrame::Dir { .. }
            | FileFrame::Get { .. }
            | FileFrame::Stat { .. }
            | FileFrame::Roots { .. }
                if self.reads.is_full() =>
            {
                Err(Breach::TooManyReads)
            }
            _ => Ok(()),
        }
    }

    /// Answers a refused request with `errno`. A put has only one answer,
    /// `PutFailed`, which ends the worker's file session (rule 6).
    pub fn refuse(&self, frame: FileFrame, errno: i32) -> Result<(), Lost> {
        let path = paths_of(&frame).first().map_or(Vec::new(), |p| p.to_vec());
        self.log_request(&path, ("refused", Duration::ZERO, 0));
        let req = match frame {
            FileFrame::Put { req, path, .. } => return Err(self.put_failed(req, (path, errno))),
            FileFrame::Dir { req, .. }
            | FileFrame::Get { req, .. }
            | FileFrame::Stat { req, .. }
            | FileFrame::Roots { req }
            | FileFrame::Create { req, .. }
            | FileFrame::Mkdir { req, .. }
            | FileFrame::Rename { req, .. }
            | FileFrame::Unlink { req, .. }
            | FileFrame::Rmdir { req, .. }
            | FileFrame::SetAttr { req, .. } => req,
            other => unreachable!("only a request is refused: {other:?}"),
        };
        self.send_failed(req, errno);
        Ok(())
    }
}

/// Every path a request names. `Roots` and the `Chunk` of a put name none.
fn paths_of(frame: &FileFrame) -> Vec<&[u8]> {
    match frame {
        FileFrame::Dir { path, .. }
        | FileFrame::Get { path, .. }
        | FileFrame::Stat { path, .. }
        | FileFrame::Create { path, .. }
        | FileFrame::Mkdir { path, .. }
        | FileFrame::Unlink { path, .. }
        | FileFrame::Rmdir { path, .. }
        | FileFrame::SetAttr { path, .. }
        | FileFrame::Put { path, .. } => vec![path],
        FileFrame::Rename { from, to, .. } => vec![from, to],
        _ => Vec::new(),
    }
}
