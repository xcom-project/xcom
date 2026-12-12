//! Rule 6 at home: what a lost worker's processes made is removed in two
//! phases. Before a process runs again at home, home removes what it made
//! after its last forwarded frame (`remove_unforwarded`). After the rerun
//! exits, home removes the rest that the rerun did not rewrite
//! (`remove_not_rewritten`). Either phase removes a file only while home's
//! validator still matches the journal's, so a file anyone else rewrote
//! stays; a directory goes only while it is the same inode and empty.
//!
//! Removals go through the export's root descriptor like every other change
//! (rule 7).

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::time::Instant;

use rustix::fs::AtFlags;

use crate::fs::wire::Kind;
use crate::protocol::ProcId;

use super::journal::Made;
use super::FileService;

impl FileService {
    /// The worker is lost: nothing it sends from here on is applied, and
    /// unfinished puts are dropped. Repeating it changes nothing.
    pub fn fence(&self) {
        *self.lock_fence() = true;
        self.abort_puts();
    }

    pub fn is_fenced(&self) -> bool {
        *self.lock_fence()
    }

    /// Where the journal stands; read when an output frame comes off the stream.
    pub fn journal_seq(&self) -> u64 {
        self.lock_journal().seq()
    }

    /// An output frame of `id` read at `seq` reached its stub.
    pub fn forwarded(&self, id: ProcId, seq: u64) {
        self.lock_journal().forwarded(id, seq);
    }

    /// `id` ended on the worker; nothing of it is left to clean, and a
    /// taint that came after its end no longer matters.
    pub fn forget(&self, id: ProcId) {
        self.lock_journal().forget(id);
        self.take_taint(id);
    }

    /// Phase one, before the rerun: removes what `id` made since its last
    /// forwarded frame, where unchanged. Returns how many entries went.
    pub fn remove_unforwarded(&self, id: ProcId) -> usize {
        let chosen = self.lock_journal().unforwarded(id);
        self.remove_unchanged(chosen, "remove_unforwarded")
    }

    /// Phase two, after the rerun: removes the rest of what `writer` made,
    /// where the rerun did not rewrite it. `None` cleans the files no
    /// process could be named for. Returns how many entries went.
    pub fn remove_not_rewritten(&self, writer: Option<ProcId>) -> usize {
        let chosen = self.lock_journal().of(writer);
        let removed = self.remove_unchanged(chosen.clone(), "remove_not_rewritten");
        let mut journal = self.lock_journal();
        chosen.iter().for_each(|(path, _)| journal.removed(path));
        removed
    }

    fn remove_unchanged(&self, chosen: Vec<(Vec<u8>, Made)>, op: &str) -> usize {
        let mut removed = 0;
        for (path, made) in chosen {
            let started = Instant::now();
            if self.remove_if_unchanged(&path, made) {
                self.lock_journal().removed(&path);
                self.log_request(&path, (op, started.elapsed(), 0));
                removed += 1;
            }
        }
        removed
    }

    fn remove_if_unchanged(&self, path: &[u8], made: Made) -> bool {
        let Ok(parent) = self.parent(path) else {
            return false;
        };
        let name = OsStr::from_bytes(parent.name);
        let stat = rustix::fs::statat(&parent.dir, name, AtFlags::SYMLINK_NOFOLLOW);
        let Some(now) = stat.ok().and_then(|s| super::attr_of(&s)) else {
            return false;
        };
        let (same, flags) = match made.kind {
            Kind::File => (now.validator == made.validator, AtFlags::empty()),
            // A directory's times move with every entry made or removed in
            // it, ours included; its inode and emptiness decide.
            Kind::Dir => (now.validator.ino == made.validator.ino, AtFlags::REMOVEDIR),
        };
        same && now.kind == made.kind && rustix::fs::unlinkat(&parent.dir, name, flags).is_ok()
    }
}
