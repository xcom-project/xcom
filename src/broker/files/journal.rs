//! Home's journal of what each placed process made at home (rule 6): the
//! files it created or put and the directories it made, each with home's
//! validator right after the process last touched it. A lost process's
//! entries are removed in two phases; a file whose validator has moved was
//! rewritten by someone else since, and stays.
//!
//! Every entry carries the sequence number of the change that made it. The
//! broker notes, per process, the sequence number current when each output
//! frame of the process came off the stream. Rule 1 puts a writer's files
//! home before its frames, so an entry above that mark is one nothing the
//! process said can have pointed anyone to.
//!
//! Pure bookkeeping: `FileService` does the stats and the removals.

use std::collections::{BTreeMap, HashMap};

use crate::fs::nodes;
use crate::fs::wire::{Kind, Validator};
use crate::protocol::ProcId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Made {
    /// `None`: the worker could not tell which process wrote it.
    pub writer: Option<ProcId>,
    pub kind: Kind,
    pub validator: Validator,
    pub seq: u64,
}

/// What a change made: who, a file or a directory, and home's validator after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fresh {
    pub writer: Option<ProcId>,
    pub kind: Kind,
    pub validator: Validator,
}

#[derive(Debug, Default)]
pub struct Journal {
    entries: BTreeMap<Vec<u8>, Made>,
    seq: u64,
    forwarded: HashMap<ProcId, u64>,
}

impl Journal {
    /// The sequence number of the last change journaled.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// A process created or put `path` (a file), or made it (a directory).
    pub fn made(&mut self, path: &[u8], fresh: Fresh) {
        self.seq += 1;
        let made = Made {
            writer: fresh.writer,
            kind: fresh.kind,
            validator: fresh.validator,
            seq: self.seq,
        };
        self.entries.insert(path.to_vec(), made);
    }

    /// `path` changed in a way that makes nothing new (a mode, a time, an
    /// open of an existing file); a journaled entry takes the new validator.
    pub fn touched(&mut self, path: &[u8], validator: Validator) {
        if let Some(made) = self.entries.get_mut(path) {
            made.validator = validator;
        }
    }

    /// `from` moved to `to`, replacing whatever was there. What moved keeps
    /// its writer and sequence number; the moved entry itself takes
    /// `validator`, since a rename moves its ctime.
    pub fn renamed(&mut self, (from, to): (&[u8], &[u8]), validator: Validator) {
        self.removed(to);
        let moved: Vec<Vec<u8>> = self.at_or_below(from).cloned().collect();
        for old in moved {
            if let Some(made) = self.entries.remove(&old) {
                let mut new = to.to_vec();
                new.extend_from_slice(&old[from.len()..]);
                self.entries.insert(new, made);
            }
        }
        self.touched(to, validator);
    }

    /// `path` and everything below it are gone.
    pub fn removed(&mut self, path: &[u8]) {
        let gone: Vec<Vec<u8>> = self.at_or_below(path).cloned().collect();
        for path in gone {
            self.entries.remove(&path);
        }
    }

    /// An output frame of `id` reached its stub when the journal stood at `seq`.
    pub fn forwarded(&mut self, id: ProcId, seq: u64) {
        let mark = self.forwarded.entry(id).or_default();
        *mark = (*mark).max(seq);
    }

    /// What `id` made after its last forwarded frame, in removal order.
    pub fn unforwarded(&self, id: ProcId) -> Vec<(Vec<u8>, Made)> {
        let mark = self.forwarded.get(&id).copied().unwrap_or(0);
        self.of_where(Some(id), |made| made.seq > mark)
    }

    /// Everything `writer` made, in removal order.
    pub fn of(&self, writer: Option<ProcId>) -> Vec<(Vec<u8>, Made)> {
        self.of_where(writer, |_| true)
    }

    /// The process ended; its entries no longer matter.
    pub fn forget(&mut self, id: ProcId) {
        self.entries.retain(|_, made| made.writer != Some(id));
        self.forwarded.remove(&id);
    }

    /// Files first, then directories deepest first, so a directory is empty
    /// by the time its turn comes.
    fn of_where(
        &self,
        writer: Option<ProcId>,
        keep: impl Fn(&Made) -> bool,
    ) -> Vec<(Vec<u8>, Made)> {
        let mut chosen: Vec<(Vec<u8>, Made)> = self
            .entries
            .iter()
            .filter(|(_, made)| made.writer == writer && keep(made))
            .map(|(path, made)| (path.clone(), *made))
            .collect();
        chosen.sort_by_key(|(path, made)| {
            let depth = path.iter().filter(|&&b| b == b'/').count();
            (made.kind == Kind::Dir, std::cmp::Reverse(depth))
        });
        chosen
    }

    fn at_or_below<'a>(&'a self, path: &'a [u8]) -> impl Iterator<Item = &'a Vec<u8>> + 'a {
        self.entries
            .range(path.to_vec()..)
            .map(|(p, _)| p)
            .take_while(move |p| p.starts_with(path))
            .filter(move |p| nodes::is_within(p, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ino: u64) -> Validator {
        Validator {
            ino,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        }
    }

    fn by(writer: Option<ProcId>, (kind, ino): (Kind, u64)) -> Fresh {
        Fresh {
            writer,
            kind,
            validator: v(ino),
        }
    }

    fn file(writer: Option<ProcId>, ino: u64) -> Fresh {
        by(writer, (Kind::File, ino))
    }

    fn dir(writer: Option<ProcId>, ino: u64) -> Fresh {
        by(writer, (Kind::Dir, ino))
    }

    fn paths(list: Vec<(Vec<u8>, Made)>) -> Vec<String> {
        list.into_iter()
            .map(|(p, _)| String::from_utf8(p).unwrap())
            .collect()
    }

    #[test]
    fn only_what_came_after_the_last_forwarded_frame_is_unforwarded() {
        let mut j = Journal::default();
        j.made(b"/t/a.rmeta", file(Some(1), 1));
        j.forwarded(1, j.seq());
        j.made(b"/t/a.rlib", file(Some(1), 2));
        j.made(b"/t/b.rlib", file(Some(2), 3));
        assert_eq!(paths(j.unforwarded(1)), ["/t/a.rlib"]);
        assert_eq!(paths(j.of(Some(1))), ["/t/a.rlib", "/t/a.rmeta"]);
        assert_eq!(paths(j.unforwarded(2)), ["/t/b.rlib"]);
    }

    #[test]
    fn a_rename_carries_the_entry_and_its_subtree() {
        let mut j = Journal::default();
        j.made(b"/t/tmp", dir(Some(1), 1));
        j.made(b"/t/tmp/x", file(Some(1), 2));
        j.made(b"/t/tmpx", file(Some(1), 3));
        j.renamed((b"/t/tmp", b"/t/out"), v(9));
        assert_eq!(paths(j.of(Some(1))), ["/t/out/x", "/t/tmpx", "/t/out"]);
        let out = j.of(Some(1)).into_iter().find(|(p, _)| p == b"/t/out");
        assert_eq!(out.unwrap().1.validator, v(9));
    }

    #[test]
    fn a_removed_or_replaced_name_leaves_the_journal() {
        let mut j = Journal::default();
        j.made(b"/t/a", file(Some(1), 1));
        j.made(b"/t/b", file(Some(2), 2));
        j.renamed((b"/t/a", b"/t/b"), v(1));
        assert_eq!(paths(j.of(Some(2))), Vec::<String>::new());
        assert_eq!(paths(j.of(Some(1))), ["/t/b"]);
        j.removed(b"/t/b");
        assert_eq!(paths(j.of(Some(1))), Vec::<String>::new());
    }

    #[test]
    fn files_go_before_directories_and_deeper_directories_first() {
        let mut j = Journal::default();
        j.made(b"/t/d", dir(Some(1), 1));
        j.made(b"/t/d/e", dir(Some(1), 2));
        j.made(b"/t/d/e/f", file(Some(1), 3));
        j.made(b"/t/g", file(Some(1), 4));
        assert_eq!(paths(j.of(Some(1))), ["/t/d/e/f", "/t/g", "/t/d/e", "/t/d"]);
    }

    #[test]
    fn a_finished_process_is_forgotten() {
        let mut j = Journal::default();
        j.made(b"/t/a", file(Some(1), 1));
        j.made(b"/t/u", file(None, 2));
        j.forwarded(1, 1);
        j.forget(1);
        assert!(j.of(Some(1)).is_empty());
        assert_eq!(paths(j.of(None)), ["/t/u"]);
    }
}
