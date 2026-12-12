//! Kernel node ids for home paths. An id names one file at one path: when
//! home's inode or the kind at a path changes, the path gets a new id, so
//! the kernel never mixes the old file's pages with the new one's.
//!
//! The kernel counts the ids it holds: each entry reply adds one, each
//! `forget` takes some away. An id the kernel no longer holds is freed.

use std::collections::HashMap;

use super::wire::{Attr, Kind, Validator};

pub const ROOT: u64 = 1;

/// The `cached_under` of a node whose pages came from this worker's own
/// writes: every change to an own copy goes through the kernel, so its
/// pages stay right until the copy is replaced or dropped.
pub const OWN_PAGES: Validator = Validator {
    ino: u64::MAX,
    size: u64::MAX,
    mtime_ns: i64::MIN,
    ctime_ns: i64::MIN,
};

pub struct Node {
    pub path: Vec<u8>,
    pub attr: Attr,
    /// The validator the kernel page cache was last filled under.
    pub cached_under: Option<Validator>,
    /// Entry replies the kernel has not forgotten yet.
    lookups: u64,
}

pub struct Nodes {
    by_id: HashMap<u64, Node>,
    by_path: HashMap<Vec<u8>, u64>,
    next: u64,
}

impl Nodes {
    pub fn new(root: Attr) -> Self {
        let node = Node {
            path: b"/".to_vec(),
            attr: root,
            cached_under: None,
            lookups: 1,
        };
        Nodes {
            by_id: HashMap::from([(ROOT, node)]),
            by_path: HashMap::from([(b"/".to_vec(), ROOT)]),
            next: ROOT + 1,
        }
    }

    /// The id for `path` holding `attr`, for an entry reply: the kernel
    /// holds it until it forgets it.
    pub fn looked_up(&mut self, path: Vec<u8>, attr: Attr) -> u64 {
        let id = self.intern(path, attr);
        if let Some(node) = self.by_id.get_mut(&id) {
            node.lookups += 1;
        }
        id
    }

    fn intern(&mut self, path: Vec<u8>, attr: Attr) -> u64 {
        if let Some(&id) = self.by_path.get(&path) {
            let node = self
                .by_id
                .get_mut(&id)
                .filter(|n| same_file(&n.attr, &attr));
            if let Some(node) = node {
                node.attr = attr;
                return id;
            }
        }
        let id = self.next;
        self.next += 1;
        self.by_path.insert(path.clone(), id);
        let node = Node {
            path,
            attr,
            cached_under: None,
            lookups: 0,
        };
        self.by_id.insert(id, node);
        id
    }

    /// New attributes for node `id`, if they still describe its file.
    pub fn update(&mut self, id: u64, attr: Attr) {
        if let Some(node) = self.by_id.get_mut(&id) {
            if same_file(&node.attr, &attr) {
                node.attr = attr;
            }
        }
    }

    /// The kernel dropped `count` references to `id`. The root is kept.
    pub fn forget(&mut self, id: u64, count: u64) {
        let Some(node) = self.by_id.get_mut(&id) else {
            return;
        };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups > 0 || id == ROOT {
            return;
        }
        if let Some(node) = self.by_id.remove(&id) {
            if self.by_path.get(&node.path) == Some(&id) {
                self.by_path.remove(&node.path);
            }
        }
    }

    pub fn get(&self, id: u64) -> Option<&Node> {
        self.by_id.get(&id)
    }

    pub fn id_of(&self, path: &[u8]) -> Option<u64> {
        self.by_path.get(path).copied()
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// `path` was removed. Its node lives on until the kernel forgets it,
    /// for the descriptors still open on it, but no lookup reaches it.
    pub fn unlink(&mut self, path: &[u8]) {
        self.by_path.remove(path);
    }

    /// `from` was renamed to `to`: the node and everything below it keep
    /// their ids under the new path.
    pub fn rename(&mut self, (from, to): (&[u8], &[u8])) {
        self.unlink(to);
        let moved: Vec<(Vec<u8>, u64)> = self
            .by_path
            .iter()
            .filter(|(path, _)| is_within(path, from))
            .map(|(path, id)| (path.clone(), *id))
            .collect();
        for (old, id) in moved {
            self.by_path.remove(&old);
            let new = rebase(&old, (from, to));
            if let Some(node) = self.by_id.get_mut(&id) {
                node.path = new.clone();
            }
            self.by_path.insert(new, id);
        }
    }

    /// Whether an open may keep the kernel's pages: only when they were
    /// filled under the validator served now. Records the new one.
    pub fn keep_pages(&mut self, id: u64, served: Validator) -> bool {
        let Some(node) = self.by_id.get_mut(&id) else {
            return false;
        };
        let keep = node.cached_under == Some(served);
        node.cached_under = Some(served);
        keep
    }

    /// The kernel's pages for this path are being dropped.
    pub fn forget_pages(&mut self, path: &[u8]) {
        let id = self.by_path.get(path).copied();
        if let Some(node) = id.and_then(|id| self.by_id.get_mut(&id)) {
            node.cached_under = None;
        }
    }
}

/// Whether `a` and `b` describe the same file: the inode and the kind.
pub fn same_file(a: &Attr, b: &Attr) -> bool {
    a.kind == b.kind && a.validator.ino == b.validator.ino
}

/// Whether `path` is `dir` or lies below it.
pub fn is_within(path: &[u8], dir: &[u8]) -> bool {
    path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

/// `path`, which lies within `from`, moved to lie within `to`.
pub fn rebase(path: &[u8], (from, to): (&[u8], &[u8])) -> Vec<u8> {
    let mut new = to.to_vec();
    new.extend_from_slice(&path[from.len()..]);
    new
}

/// `dir/name`, with `/` as the root.
pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = dir.to_vec();
    if path.last() != Some(&b'/') {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// The parent and the last component; `None` for the root.
pub fn split(path: &[u8]) -> Option<(&[u8], &[u8])> {
    let slash = path.iter().rposition(|&b| b == b'/')?;
    let name = &path[slash + 1..];
    if name.is_empty() {
        return None;
    }
    let parent = if slash == 0 {
        &path[..1]
    } else {
        &path[..slash]
    };
    Some((parent, name))
}

pub fn synthetic_dir() -> Attr {
    Attr {
        kind: Kind::Dir,
        mode: 0o755,
        nlink: 2,
        validator: Validator {
            ino: 0,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(ino: u64, size: u64) -> Attr {
        Attr {
            kind: Kind::File,
            mode: 0o644,
            nlink: 1,
            validator: Validator {
                ino,
                size,
                mtime_ns: 5,
                ctime_ns: 5,
            },
        }
    }

    fn dir(ino: u64) -> Attr {
        Attr {
            kind: Kind::Dir,
            ..file(ino, 0)
        }
    }

    #[test]
    fn a_path_keeps_its_id_while_home_keeps_the_inode() {
        let mut nodes = Nodes::new(synthetic_dir());
        let a = nodes.looked_up(b"/p/a".to_vec(), file(10, 1));
        assert_eq!(nodes.looked_up(b"/p/a".to_vec(), file(10, 2)), a);
        assert_eq!(nodes.get(a).map(|n| n.attr.validator.size), Some(2));
        let replaced = nodes.looked_up(b"/p/a".to_vec(), file(11, 2));
        assert_ne!(replaced, a);
        assert_eq!(nodes.id_of(b"/p/a"), Some(replaced));
    }

    #[test]
    fn a_forgotten_node_is_freed_and_the_root_never_is() {
        let mut nodes = Nodes::new(synthetic_dir());
        let a = nodes.looked_up(b"/p/a".to_vec(), file(10, 1));
        nodes.looked_up(b"/p/a".to_vec(), file(10, 1));
        nodes.forget(a, 1);
        assert!(nodes.get(a).is_some(), "one reference left");
        nodes.forget(a, 1);
        assert!(nodes.get(a).is_none());
        assert_eq!(nodes.id_of(b"/p/a"), None);
        nodes.forget(ROOT, 5);
        assert!(nodes.get(ROOT).is_some());
        assert_eq!(nodes.len(), 1);
    }

    #[test]
    fn a_replaced_path_keeps_the_new_id_when_the_old_one_is_forgotten() {
        let mut nodes = Nodes::new(synthetic_dir());
        let old = nodes.looked_up(b"/p/a".to_vec(), file(10, 1));
        let new = nodes.looked_up(b"/p/a".to_vec(), file(11, 1));
        nodes.forget(old, 1);
        assert_eq!(nodes.id_of(b"/p/a"), Some(new));
    }

    #[test]
    fn a_renamed_directory_takes_its_children_along() {
        let mut nodes = Nodes::new(synthetic_dir());
        let d = nodes.looked_up(b"/p/d".to_vec(), dir(3));
        let f = nodes.looked_up(b"/p/d/f".to_vec(), file(4, 1));
        let other = nodes.looked_up(b"/p/dd".to_vec(), dir(5));
        let over = nodes.looked_up(b"/p/e".to_vec(), file(6, 1));
        nodes.rename((&b"/p/d"[..], &b"/p/e"[..]));
        assert_eq!(nodes.id_of(b"/p/e"), Some(d));
        assert_eq!(nodes.id_of(b"/p/e/f"), Some(f));
        assert_eq!(
            nodes.get(f).map(|n| n.path.clone()),
            Some(b"/p/e/f".to_vec())
        );
        assert_eq!(nodes.id_of(b"/p/dd"), Some(other));
        assert_eq!(nodes.id_of(b"/p/d"), None);
        assert!(nodes.get(over).is_some(), "an open file keeps its node");
    }

    #[test]
    fn pages_are_kept_only_under_the_same_validator() {
        let mut nodes = Nodes::new(synthetic_dir());
        let a = nodes.looked_up(b"/p/a".to_vec(), file(10, 1));
        let v1 = file(10, 1).validator;
        let v2 = file(10, 2).validator;
        assert!(!nodes.keep_pages(a, v1), "first open fills the cache");
        assert!(nodes.keep_pages(a, v1));
        assert!(!nodes.keep_pages(a, v2), "same inode, new content");
        nodes.forget_pages(b"/p/a");
        assert!(!nodes.keep_pages(a, v2), "an invalidation dropped them");
    }

    #[test]
    fn join_and_split_agree() {
        assert_eq!(join(b"/", b"home"), b"/home");
        assert_eq!(join(b"/home", b"u"), b"/home/u");
        assert_eq!(split(b"/home/u"), Some((&b"/home"[..], &b"u"[..])));
        assert_eq!(split(b"/home"), Some((&b"/"[..], &b"home"[..])));
        assert_eq!(split(b"/"), None);
    }
}
