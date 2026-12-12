//! The roots home exports and how a worker's path is resolved under them.
//! Every worker path is opened with `openat2` beneath its root's descriptor,
//! with no symlink followed at all (rule 7).

use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{bail, Result};
use rustix::fs::{Mode, OFlags, ResolveFlags};

use super::served::Served;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportClass {
    /// Leased; workers may write here from M4b.
    Writable,
    /// Leased; workers only read.
    ReadOnly,
    /// Never changes during a session: cached with no watch.
    Static,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSpec {
    pub path: PathBuf,
    pub class: ExportClass,
    /// The files of the root a worker is shown; `None` shows them all.
    pub served: Option<Arc<Served>>,
}

impl ExportSpec {
    /// `PATH[:ro|:static]`. A path that itself ends in `:ro` needs the
    /// explicit form, e.g. `dir:ro:ro`.
    pub fn parse(text: &str) -> Result<Self> {
        let (path, class) = match text.rsplit_once(':') {
            Some((path, "ro")) => (path, ExportClass::ReadOnly),
            Some((path, "static")) => (path, ExportClass::Static),
            _ => (text, ExportClass::Writable),
        };
        if !path.starts_with('/') || path.len() < 2 {
            bail!("export '{text}' must be an absolute path below /");
        }
        let path = PathBuf::from(path.trim_end_matches('/'));
        Ok(ExportSpec {
            path,
            class,
            served: None,
        })
    }
}

/// Where a worker path falls among the exports.
#[derive(Debug, PartialEq, Eq)]
pub enum Place<'a> {
    /// Under export `root`, at `rel` (empty for the root itself).
    Inside {
        root: usize,
        rel: &'a [u8],
    },
    /// On the way to one or more exports; lists these next components.
    Above {
        children: Vec<Vec<u8>>,
    },
    Outside,
}

/// Classifies `path` against export paths. The longest export wins, so an
/// export nested in another is served by its own class. A path with an
/// empty, `.` or `..` component, or not absolute, is `EINVAL`.
pub fn locate<'a>(roots: &[Vec<u8>], path: &'a [u8]) -> Result<Place<'a>, i32> {
    if !is_normal(path) {
        return Err(libc::EINVAL);
    }
    let inside = roots.iter().enumerate().filter(|(_, r)| is_within(path, r));
    if let Some((root, r)) = inside.max_by_key(|(_, r)| r.len()) {
        let rel = path[r.len()..].strip_prefix(b"/").unwrap_or(&[]);
        return Ok(Place::Inside { root, rel });
    }
    let mut children: Vec<Vec<u8>> = roots
        .iter()
        .filter_map(|r| next_component(path, r))
        .collect();
    children.sort();
    children.dedup();
    Ok(if children.is_empty() {
        Place::Outside
    } else {
        Place::Above { children }
    })
}

fn is_normal(path: &[u8]) -> bool {
    if path == b"/" {
        return true;
    }
    let Some(rest) = path.strip_prefix(b"/") else {
        return false;
    };
    rest.split(|&b| b == b'/')
        .all(|c| !c.is_empty() && c != b"." && c != b"..")
}

fn is_within(path: &[u8], root: &[u8]) -> bool {
    path == root || (path.starts_with(root) && path.get(root.len()) == Some(&b'/'))
}

/// The component after `dir` on the way to `root`, if `dir` is above it.
fn next_component(dir: &[u8], root: &[u8]) -> Option<Vec<u8>> {
    let rest = if dir == b"/" {
        root.strip_prefix(b"/")?
    } else {
        root.strip_prefix(dir)?.strip_prefix(b"/")?
    };
    let end = rest.iter().position(|&b| b == b'/').unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_vec())
}

pub struct Export {
    pub spec: ExportSpec,
    pub path: Vec<u8>,
    /// Where home opens the root: `spec.path`, except in the scenario
    /// harness, which shows a directory of its own at a fixed path.
    source: PathBuf,
    /// Opened at first use: cargo makes the target directory itself, with
    /// its `CACHEDIR.TAG`, only when it does not exist yet, so a cold build
    /// starts with a writable root that is not there.
    fd: OnceLock<OwnedFd>,
}

/// The exports, each root opened once. Home's own export list is trusted,
/// so a root may itself be reached through a symlink.
pub struct Exports {
    pub roots: Vec<Export>,
    paths: Vec<Vec<u8>>,
}

impl Exports {
    pub fn open(specs: &[ExportSpec]) -> Result<Self> {
        let shown = specs.iter().map(|s| (s.clone(), s.path.clone()));
        Ok(Self::of(shown.map(export_of).collect()))
    }

    /// Each export shown to the worker at its spec's path, but opened at
    /// the directory beside it.
    #[cfg(test)]
    pub fn open_shown(specs: &[(ExportSpec, PathBuf)]) -> Self {
        Self::of(specs.iter().cloned().map(export_of).collect())
    }

    fn of(roots: Vec<Export>) -> Self {
        let paths = roots.iter().map(|r| r.path.clone()).collect();
        Exports { roots, paths }
    }

    pub fn locate<'a>(&self, path: &'a [u8]) -> Result<Place<'a>, i32> {
        locate(&self.paths, path)
    }

    /// Whether an export is `dir` or below it.
    pub fn reaches_root(&self, dir: &[u8]) -> bool {
        self.paths.iter().any(|root| is_within(root, dir))
    }

    /// Whether `path`, inside export `root`, is or holds the path of another
    /// export that has a narrower class or serves a list. Moving such an
    /// entry changes which files the other export's path names, and
    /// withholding and read-only status follow that path's text.
    pub fn holds_narrower_root(&self, root: usize, path: &[u8]) -> bool {
        let narrower = |export: &Export| {
            export.spec.class != ExportClass::Writable || export.spec.served.is_some()
        };
        let others = self.roots.iter().enumerate().filter(|(i, _)| *i != root);
        others
            .filter(|(_, export)| narrower(export))
            .any(|(_, export)| is_within(&export.path, path))
    }

    /// Opens `rel` beneath root `root`. Fails with ELOOP on any symlink
    /// and EXDEV on any path that would leave the root.
    pub fn open_beneath(&self, (root, rel): (usize, &[u8]), flags: OFlags) -> Result<OwnedFd, i32> {
        let rel = if rel.is_empty() { &b"."[..] } else { rel };
        let resolve =
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
        // openat2 refuses O_PATH with any flag but O_DIRECTORY, O_NOFOLLOW
        // and O_CLOEXEC.
        let flags = match flags.contains(OFlags::PATH) {
            true => flags | OFlags::CLOEXEC,
            false => flags | OFlags::CLOEXEC | OFlags::NOCTTY,
        };
        let root_fd = self.roots[root].fd()?;
        let rel = Path::new(std::ffi::OsStr::from_bytes(rel));
        rustix::fs::openat2(root_fd, rel, flags, Mode::empty(), resolve)
            .map_err(|e| e.raw_os_error())
    }
}

impl Export {
    /// The root's descriptor; ENOENT until the root exists.
    fn fd(&self) -> Result<std::os::fd::BorrowedFd<'_>, i32> {
        if let Some(fd) = self.fd.get() {
            return Ok(fd.as_fd());
        }
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let opened =
            rustix::fs::open(&self.source, flags, Mode::empty()).map_err(|e| e.raw_os_error())?;
        // Two first users may race; the loser's descriptor is dropped.
        Ok(self.fd.get_or_init(|| opened).as_fd())
    }
}

fn export_of((spec, source): (ExportSpec, PathBuf)) -> Export {
    Export {
        path: spec.path.as_os_str().as_bytes().to_vec(),
        spec,
        source,
        fd: OnceLock::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Vec<Vec<u8>> {
        ["/home/u/p", "/home/u/p/target", "/home/u/.cargo/registry"]
            .iter()
            .map(|r| r.as_bytes().to_vec())
            .collect()
    }

    fn above(children: &[&str]) -> Place<'static> {
        let children = children.iter().map(|c| c.as_bytes().to_vec()).collect();
        Place::Above { children }
    }

    #[test]
    fn export_specs_parse_their_class() {
        let parse = |t: &str| ExportSpec::parse(t).map(|s| (s.path, s.class)).ok();
        assert_eq!(parse("/a/b"), Some(("/a/b".into(), ExportClass::Writable)));
        assert_eq!(
            parse("/a/b/:ro"),
            Some(("/a/b".into(), ExportClass::ReadOnly))
        );
        assert_eq!(parse("/r:static"), Some(("/r".into(), ExportClass::Static)));
        assert_eq!(parse("/a:b"), Some(("/a:b".into(), ExportClass::Writable)));
        assert_eq!(parse("rel"), None);
        assert_eq!(parse("/"), None);
    }

    #[test]
    fn paths_inside_go_to_the_longest_export() {
        let roots = roots();
        let at = |p: &'static str| locate(&roots, p.as_bytes());
        assert_eq!(at("/home/u/p"), Ok(Place::Inside { root: 0, rel: b"" }));
        assert_eq!(
            at("/home/u/p/src/a.rs"),
            Ok(Place::Inside {
                root: 0,
                rel: b"src/a.rs"
            })
        );
        assert_eq!(
            at("/home/u/p/target/x"),
            Ok(Place::Inside { root: 1, rel: b"x" })
        );
        assert_eq!(at("/home/u/px"), Ok(Place::Outside));
    }

    #[test]
    fn directories_above_exports_list_only_the_way_down() {
        let roots = roots();
        let at = |p: &'static str| locate(&roots, p.as_bytes());
        assert_eq!(at("/"), Ok(above(&["home"])));
        assert_eq!(at("/home/u"), Ok(above(&[".cargo", "p"])));
        assert_eq!(at("/home/u/.cargo"), Ok(above(&["registry"])));
        assert_eq!(at("/etc"), Ok(Place::Outside));
    }

    #[test]
    fn unnormal_paths_are_refused() {
        let roots = roots();
        for bad in [
            "",
            "home",
            "/home/u/p/../../etc",
            "/home//u",
            "/home/u/p/.",
            "/home/u/",
        ] {
            assert_eq!(locate(&roots, bad.as_bytes()), Err(libc::EINVAL), "{bad}");
        }
    }

    #[test]
    fn a_root_once_opened_is_never_reopened_by_path() {
        let dir = crate::private_dir::PrivateDir::create("exports-test").unwrap();
        let target = dir.path().join("target");
        let spec = ExportSpec::parse(target.to_str().unwrap()).unwrap();
        let exports = Exports::open(&[spec]).unwrap();
        let open = |rel: &[u8]| exports.open_beneath((0, rel), OFlags::RDONLY);
        // Cargo makes a cold build's target dir itself, after the run starts.
        assert_eq!(open(b"").err(), Some(libc::ENOENT));
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("first"), b"1").unwrap();
        assert!(open(b"first").is_ok());
        // Someone replaces the path; the session keeps the directory it opened.
        std::fs::rename(&target, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("second"), b"2").unwrap();
        assert!(open(b"first").is_ok());
        assert_eq!(open(b"second").err(), Some(libc::ENOENT));
    }
}
