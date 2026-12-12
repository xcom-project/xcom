//! The worker's leased directories (rule 4). While home holds a lease on a
//! directory, every lookup, stat, listing and miss in it is answered here.
//! Home keeps a lease current one entry at a time: an `Invalidate` carries
//! the name's new attributes, and the worker's own changes update their
//! entries from home's replies. Pure state: the daemon applies the kernel
//! side of each change.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use super::nodes;
use super::wire::{Attr, Entry, Lease, Listing, Now};

/// How long the kernel may keep an answer from a leased directory. Home
/// revokes it with `Invalidate`, so the length only bounds memory.
pub const LEASED_TTL: Duration = Duration::from_secs(3600);

/// An answer from a directory with no lease is good for this call only.
pub const UNLEASED_TTL: Duration = Duration::ZERO;

pub fn ttl(leased: bool) -> Duration {
    if leased {
        LEASED_TTL
    } else {
        UNLEASED_TTL
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(Attr),
    /// The name does not exist, and home will say if it appears.
    Missing,
    AskHome,
}

/// What a change means beyond the lease table.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Revoked {
    /// Names whose kernel entries must be dropped.
    pub names: Vec<Vec<u8>>,
    /// Names that still hold the same file: only its attributes and pages
    /// are dropped, so the kernel keeps the entries under them.
    pub same_file: Vec<Vec<u8>>,
    /// The attributes the lease held for a changed file, if any. Content
    /// cached under them is no longer trusted.
    pub stale: Vec<(Vec<u8>, Attr)>,
}

#[derive(Default)]
pub struct LeaseTable {
    dirs: HashMap<Vec<u8>, DirLease>,
    /// Directories home listed without a lease: a lookup there asks for
    /// one name, never for the whole listing.
    unleased: HashSet<Vec<u8>>,
}

#[derive(Default)]
struct DirLease {
    entries: BTreeMap<Vec<u8>, Attr>,
    /// Names whose state home could not report: ask again.
    unknown: BTreeSet<Vec<u8>>,
    /// Misses the kernel may hold as negative entries.
    negatives: BTreeSet<Vec<u8>>,
}

impl LeaseTable {
    /// Applies a listing reply. A listing with no lease removes any old one.
    pub fn install(&mut self, dir: &[u8], listing: &Listing) {
        if listing.lease == Lease::None {
            self.dirs.remove(dir);
            self.unleased.insert(dir.to_vec());
            return;
        }
        self.unleased.remove(dir);
        let entries = listing.entries.iter();
        let entries = entries.map(|e| (e.name.clone(), e.attr)).collect();
        let lease = DirLease {
            entries,
            ..DirLease::default()
        };
        self.dirs.insert(dir.to_vec(), lease);
    }

    pub fn lookup(&mut self, dir: &[u8], name: &[u8]) -> Lookup {
        let Some(lease) = self.dirs.get_mut(dir) else {
            return Lookup::AskHome;
        };
        if lease.unknown.contains(name) {
            return Lookup::AskHome;
        }
        match lease.entries.get(name) {
            Some(attr) => Lookup::Found(*attr),
            None => {
                lease.negatives.insert(name.to_vec());
                Lookup::Missing
            }
        }
    }

    /// The whole listing, if the lease still covers every name in it.
    pub fn listing(&self, dir: &[u8]) -> Option<Vec<Entry>> {
        let lease = self.dirs.get(dir).filter(|l| l.unknown.is_empty())?;
        let entries = lease.entries.iter().map(|(name, attr)| Entry {
            name: name.clone(),
            attr: *attr,
        });
        Some(entries.collect())
    }

    pub fn is_leased(&self, dir: &[u8]) -> bool {
        self.dirs.contains_key(dir)
    }

    /// Whether a lookup this table cannot answer should ask home for the
    /// one name: the directory was listed before, with or without a lease.
    pub fn asks_per_name(&self, dir: &[u8]) -> bool {
        self.dirs.contains_key(dir) || self.unleased.contains(dir)
    }

    /// Home reports `name` in `dir` as `attr`.
    pub fn set(&mut self, (dir, name): (&[u8], &[u8]), attr: Attr) {
        if let Some(lease) = self.dirs.get_mut(dir) {
            lease.unknown.remove(name);
            lease.negatives.remove(name);
            lease.entries.insert(name.to_vec(), attr);
        }
    }

    /// Home reports `name` in `dir` gone.
    pub fn remove(&mut self, dir: &[u8], name: &[u8]) {
        if let Some(lease) = self.dirs.get_mut(dir) {
            lease.unknown.remove(name);
            lease.entries.remove(name);
        }
    }

    /// The table no longer knows `name`: the next lookup asks home.
    pub fn forget_name(&mut self, dir: &[u8], name: &[u8]) {
        if let Some(lease) = self.dirs.get_mut(dir) {
            lease.entries.remove(name);
            lease.unknown.insert(name.to_vec());
        }
    }

    /// Drops the leases on `path` and every directory below it, after the
    /// directory was removed or moved.
    pub fn drop_subtree(&mut self, path: &[u8]) {
        self.dirs.retain(|dir, _| !nodes::is_within(dir, path));
        self.unleased.retain(|dir| !nodes::is_within(dir, path));
    }

    /// Home says `name` in `dir` changed and is `now`. An empty name means
    /// all of `dir`.
    pub fn update(&mut self, (dir, name): (&[u8], &[u8]), now: Now) -> Revoked {
        match now {
            _ if name.is_empty() => self.revoke_dir(dir),
            Now::Unknown => self.revoke(dir, name),
            Now::Gone => self.replace((dir, name), None),
            Now::Is(attr) => self.replace((dir, name), Some(attr)),
        }
    }

    /// Marks `name` unknown: the next lookup asks home.
    pub fn revoke(&mut self, dir: &[u8], name: &[u8]) -> Revoked {
        if name.is_empty() {
            return self.revoke_dir(dir);
        }
        // The kernel may hold the name from an earlier lease even when the
        // table has none now, so it is always dropped.
        let mut revoked = Revoked {
            names: vec![name.to_vec()],
            ..Revoked::default()
        };
        if let Some(lease) = self.dirs.get_mut(dir) {
            lease.negatives.remove(name);
            lease.unknown.insert(name.to_vec());
            if let Some(attr) = lease.entries.remove(name) {
                revoked.stale.push((name.to_vec(), attr));
            }
        }
        revoked
    }

    fn replace(&mut self, (dir, name): (&[u8], &[u8]), now: Option<Attr>) -> Revoked {
        let old = self
            .dirs
            .get(dir)
            .and_then(|l| l.entries.get(name))
            .copied();
        match now {
            Some(attr) => self.set((dir, name), attr),
            None => self.remove(dir, name),
        }
        let same = matches!((old, now), (Some(o), Some(n)) if nodes::same_file(&o, &n));
        let name = name.to_vec();
        let stale = old.map(|attr| (name.clone(), attr)).into_iter().collect();
        if same {
            return Revoked {
                same_file: vec![name],
                stale,
                ..Revoked::default()
            };
        }
        Revoked {
            names: vec![name],
            stale,
            ..Revoked::default()
        }
    }

    fn revoke_dir(&mut self, dir: &[u8]) -> Revoked {
        let Some(lease) = self.dirs.remove(dir) else {
            return Revoked::default();
        };
        let names = lease
            .entries
            .keys()
            .chain(&lease.negatives)
            .chain(&lease.unknown);
        Revoked {
            names: names.cloned().collect(),
            same_file: Vec::new(),
            stale: lease.entries.into_iter().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::wire::{Kind, Validator};

    fn attr(size: u64) -> Attr {
        Attr {
            kind: Kind::File,
            mode: 0o644,
            nlink: 1,
            validator: Validator {
                ino: 7,
                size,
                mtime_ns: 1,
                ctime_ns: 1,
            },
        }
    }

    fn other_file(size: u64) -> Attr {
        let mut a = attr(size);
        a.validator.ino = 8;
        a
    }

    fn entry(name: &str, size: u64) -> Entry {
        Entry {
            name: name.as_bytes().to_vec(),
            attr: attr(size),
        }
    }

    fn listing(lease: Lease, entries: Vec<Entry>) -> Listing {
        Listing { lease, entries }
    }

    fn in_p(name: &str) -> (&'static [u8], &[u8]) {
        (b"/p", name.as_bytes())
    }

    fn leased_table() -> LeaseTable {
        let mut table = LeaseTable::default();
        let entries = vec![entry("a", 1), entry("b", 2)];
        table.install(b"/p", &listing(Lease::Watched, entries));
        table
    }

    #[test]
    fn a_leased_directory_answers_hits_and_misses() {
        let mut table = leased_table();
        assert_eq!(table.lookup(b"/p", b"a"), Lookup::Found(attr(1)));
        assert_eq!(table.lookup(b"/p", b"zz"), Lookup::Missing);
        assert_eq!(table.lookup(b"/q", b"a"), Lookup::AskHome);
        assert_eq!(table.listing(b"/p").map(|l| l.len()), Some(2));
    }

    #[test]
    fn a_listing_without_a_lease_leaves_nothing_behind_but_asks_per_name() {
        let mut table = leased_table();
        table.install(b"/p", &listing(Lease::None, vec![entry("a", 1)]));
        assert_eq!(table.lookup(b"/p", b"a"), Lookup::AskHome);
        assert!(!table.is_leased(b"/p"));
        assert!(table.asks_per_name(b"/p"));
        assert!(!table.asks_per_name(b"/q"));
    }

    #[test]
    fn a_revoked_name_is_asked_again_and_its_content_distrusted() {
        let mut table = leased_table();
        let revoked = table.revoke(b"/p", b"a");
        assert_eq!(revoked.names, [b"a".to_vec()]);
        assert_eq!(revoked.stale, [(b"a".to_vec(), attr(1))]);
        assert_eq!(table.lookup(b"/p", b"a"), Lookup::AskHome);
        assert_eq!(table.lookup(b"/p", b"b"), Lookup::Found(attr(2)));
        assert_eq!(table.listing(b"/p"), None, "listing has an unknown name");
    }

    #[test]
    fn an_update_with_attributes_keeps_the_lease_whole() {
        let mut table = leased_table();
        let revoked = table.update(in_p("a"), Now::Is(attr(5)));
        assert_eq!(
            revoked.same_file,
            [b"a".to_vec()],
            "same inode: keep the entry"
        );
        assert!(revoked.names.is_empty());
        assert_eq!(revoked.stale, [(b"a".to_vec(), attr(1))]);
        assert_eq!(table.lookup(b"/p", b"a"), Lookup::Found(attr(5)));
        assert_eq!(table.listing(b"/p").map(|l| l.len()), Some(2));
    }

    #[test]
    fn a_new_or_replaced_name_drops_its_kernel_entry() {
        let mut table = leased_table();
        assert_eq!(table.lookup(b"/p", b"late"), Lookup::Missing);
        let revoked = table.update(in_p("late"), Now::Is(attr(3)));
        assert_eq!(revoked.names, [b"late".to_vec()]);
        assert_eq!(table.lookup(b"/p", b"late"), Lookup::Found(attr(3)));
        let replaced = table.update(in_p("a"), Now::Is(other_file(1)));
        assert_eq!(replaced.names, [b"a".to_vec()]);
        let gone = table.update(in_p("b"), Now::Gone);
        assert_eq!(gone.names, [b"b".to_vec()]);
        assert_eq!(table.lookup(b"/p", b"b"), Lookup::Missing);
    }

    #[test]
    fn revoking_a_directory_drops_every_name_the_kernel_may_hold() {
        let mut table = leased_table();
        table.lookup(b"/p", b"neg");
        table.revoke(b"/p", b"b");
        let mut revoked = table.update(in_p(""), Now::Unknown);
        revoked.names.sort();
        assert_eq!(
            revoked.names,
            [b"a".to_vec(), b"b".to_vec(), b"neg".to_vec()]
        );
        assert!(!table.is_leased(b"/p"));
    }

    #[test]
    fn a_name_outside_any_lease_still_reaches_the_kernel() {
        let mut table = LeaseTable::default();
        let revoked = table.revoke(b"/p", b"a");
        assert_eq!(revoked.names, [b"a".to_vec()]);
        assert!(revoked.stale.is_empty());
    }

    #[test]
    fn a_new_listing_clears_unknown_names() {
        let mut table = leased_table();
        table.revoke(b"/p", b"a");
        table.install(b"/p", &listing(Lease::Watched, vec![entry("a", 9)]));
        assert_eq!(table.lookup(b"/p", b"a"), Lookup::Found(attr(9)));
        assert_eq!(table.lookup(b"/p", b"b"), Lookup::Missing);
    }

    #[test]
    fn a_removed_or_moved_directory_takes_its_subtree_along() {
        let mut table = leased_table();
        table.install(b"/p/d", &listing(Lease::Watched, vec![]));
        table.install(b"/p/dd", &listing(Lease::Watched, vec![]));
        table.drop_subtree(b"/p/d");
        assert!(!table.is_leased(b"/p/d"));
        assert!(table.is_leased(b"/p/dd"));
        assert!(table.is_leased(b"/p"));
    }
}
