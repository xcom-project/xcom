//! Which of the worker's processes may have been told that a withheld path
//! is missing (`docs/spec/files.md`, "What a run exports"). Home answers a
//! withheld path with `ENOENT`, as for a missing one, so the worker cannot
//! tell them apart; the process that asked then goes on with an answer a
//! run at home would not give. A read names no process, so every process
//! of the run live on the worker when the read came off its stream is
//! tainted, the asker among them. A tainted process runs again at home when
//! it ends, and its output from the read on never reaches a stub.

use std::collections::{BTreeSet, HashMap};
use std::sync::MutexGuard;

use crate::protocol::ProcId;

use super::FileService;

/// The processes live on the worker when a read came off its stream.
pub type Askers = BTreeSet<ProcId>;

/// Every path withheld from each tainted process, in the order it asked.
#[derive(Default)]
pub(super) struct Taints(HashMap<ProcId, Vec<Vec<u8>>>);

impl FileService {
    /// Each of `askers` may have been told that `path` is missing. Called
    /// before the reply is sent, so the asker's end, which follows the
    /// reply, finds it tainted.
    pub(super) fn taint(&self, askers: &Askers, path: &[u8]) {
        let mut taints = self.lock_taints();
        for id in askers {
            let paths = taints.0.entry(*id).or_default();
            if !paths.iter().any(|p| p == path) {
                paths.push(path.to_vec());
            }
        }
    }

    pub fn is_tainted(&self, id: ProcId) -> bool {
        self.lock_taints().0.contains_key(&id)
    }

    /// The paths withheld from `id`, if it is tainted; it is not afterwards.
    pub fn take_taint(&self, id: ProcId) -> Option<Vec<String>> {
        let paths = self.lock_taints().0.remove(&id)?;
        Some(
            paths
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect(),
        )
    }

    pub(super) fn lock_taints(&self) -> MutexGuard<'_, Taints> {
        self.taints.lock().unwrap_or_else(|p| p.into_inner())
    }
}
