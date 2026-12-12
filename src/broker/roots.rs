//! The roots a run exports: the paths a placed process may name, and the
//! class each is served with (design, "Interface"): the git top level
//! read-only, the cargo registry's unpacked sources and git checkouts
//! static, the target and build directories writable. No root covers the
//! home directory: a worker that could read one could read all of home.
//!
//! A read-only root serves only the files git tracks, plus the path
//! dependencies cargo builds from outside the git top level
//! (`docs/spec/files.md`, "What a run exports").

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;

use crate::broker::files::exports::{ExportClass, ExportSpec};
use crate::broker::files::served::Served;
use crate::broker::gitfiles;
use crate::eligibility::Filesystem;

/// What the user asks to export beyond the tracked files.
#[derive(Debug, Clone, Default)]
pub struct ExportPolicy {
    /// `--export-untracked`: files git does not track or ignore.
    pub untracked: bool,
    /// `--export-file`: files served even when secret-shaped or untracked.
    pub files: Vec<PathBuf>,
}

/// A path dependency outside the git top level, and what of it is served.
pub struct PathDep {
    pub dir: PathBuf,
    pub files: Served,
}

/// What the roots depend on, gathered at the edge.
pub struct RootInputs {
    pub cwd: PathBuf,
    /// The user's home directory, which no root may cover.
    pub home: Option<PathBuf>,
    pub git_top: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub target_dir: Option<OsString>,
    pub build_dir: Option<OsString>,
    /// The files served below the git top level; `None` outside git, where
    /// the working directory is served whole.
    pub git_files: Option<Served>,
    pub path_deps: Vec<PathDep>,
    /// The files the user named, as absolute paths.
    pub named: Vec<PathBuf>,
}

/// A root before it is resolved: its class, and for a read-only root the
/// files served.
struct Candidate {
    path: PathBuf,
    class: ExportClass,
    served: Option<Served>,
}

impl RootInputs {
    pub fn gather(policy: &ExportPolicy) -> anyhow::Result<Self> {
        let cwd = std::env::current_dir().context("cannot read the working directory")?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let git_top = gitfiles::top_level(&cwd);
        let git_files = git_top.as_deref().map(|top| served_in(top, policy));
        Ok(RootInputs {
            path_deps: path_deps(&cwd, git_top.as_deref(), policy),
            named: named_files(&cwd, policy)?,
            git_top,
            git_files,
            cargo_home: std::env::var_os("CARGO_HOME")
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".cargo"))),
            home,
            target_dir: std::env::var_os("CARGO_TARGET_DIR"),
            build_dir: std::env::var_os("CARGO_BUILD_BUILD_DIR"),
            cwd,
        })
    }

    /// The git top level, or the working directory outside git.
    fn project(&self) -> PathBuf {
        self.git_top.clone().unwrap_or_else(|| self.cwd.clone())
    }

    /// The target and build directories, as absolute paths. Without
    /// `CARGO_TARGET_DIR`, cargo writes to `target` in the project.
    fn writable_dirs(&self) -> Vec<PathBuf> {
        let target = match &self.target_dir {
            Some(dir) => self.cwd.join(dir),
            None => self.project().join("target"),
        };
        let build = self.build_dir.iter().map(|d| self.cwd.join(d));
        std::iter::once(target).chain(build).collect()
    }

    /// The project to read: the git top level, and the working directory
    /// too when the top level covers home (a dotfiles repository), so a
    /// project below home is still shown if the top level is refused.
    fn projects(&self, guard: &HomeGuard<'_>) -> Vec<PathBuf> {
        let top = self.project();
        match guard.covers(&top) && top != self.cwd {
            true => vec![top, self.cwd.clone()],
            false => vec![top],
        }
    }

    /// rustc reads a dependency's sources from `registry/src` and
    /// `git/checkouts`. The registry index, the `.crate` archives and the
    /// git databases, with every revision of a private dependency, are
    /// cargo's, at home.
    fn cargo_sources(&self) -> Vec<PathBuf> {
        let sources = |h: &PathBuf| [h.join("registry/src"), h.join("git/checkouts")];
        self.cargo_home.iter().flat_map(sources).collect()
    }

    /// The files served below `root`, a project root: what git tracks, or
    /// every file outside git.
    fn served_below(&self, root: &Path) -> Served {
        let (Some(files), Some(top)) = (&self.git_files, &self.git_top) else {
            return Served::everything();
        };
        match root.strip_prefix(top) {
            Ok(rel) if !rel.as_os_str().is_empty() => files.below(rel.as_os_str().as_bytes()),
            _ => files.clone(),
        }
    }

    /// The path dependencies that no project root of the plan covers.
    fn outside_deps<'a>(&'a self, projects: &'a [PathBuf]) -> impl Iterator<Item = &'a PathDep> {
        let covered = |dep: &PathDep| projects.iter().any(|p| dep.dir.starts_with(p));
        self.path_deps.iter().filter(move |dep| !covered(dep))
    }

    fn candidates(&self, guard: &HomeGuard<'_>) -> Vec<Candidate> {
        let plain = |class| {
            move |path| Candidate {
                path,
                class,
                served: None,
            }
        };
        let projects = self.projects(guard);
        let kept: Vec<PathBuf> = projects
            .iter()
            .filter(|p| !guard.covers(p))
            .cloned()
            .collect();
        let project = projects.iter().map(|path| Candidate {
            path: path.clone(),
            class: ExportClass::ReadOnly,
            served: Some(self.served_below(path)),
        });
        let deps = self.outside_deps(&kept).map(|dep| Candidate {
            path: dep.dir.clone(),
            class: ExportClass::ReadOnly,
            served: Some(dep.files.clone()),
        });
        let cargo = self.cargo_sources().into_iter();
        let writable = self.writable_dirs().into_iter();
        project
            .chain(deps)
            .chain(cargo.map(plain(ExportClass::Static)))
            .chain(writable.map(plain(ExportClass::Writable)))
            .collect()
    }
}

/// The files served below `dir`: what git tracks, and with
/// `--export-untracked` what it neither tracks nor ignores. A list git
/// cannot give serves nothing, so every process runs at home.
pub(super) fn served_in(dir: &Path, policy: &ExportPolicy) -> Served {
    let listed = |what: &str, files: std::io::Result<Vec<Vec<u8>>>| {
        files.unwrap_or_else(|e| {
            eprintln!(
                "xcom: cannot list the {what} files in {}: {e}; no worker sees them",
                dir.display()
            );
            Vec::new()
        })
    };
    let mut files = listed("tracked", gitfiles::tracked(dir));
    if policy.untracked {
        files.extend(listed("untracked", gitfiles::untracked(dir)));
    }
    Served::of_files(files)
}

/// The path dependencies outside the git top level, each with the files of
/// its own repository that lie below it, or whole when it is in none.
fn path_deps(cwd: &Path, top: Option<&Path>, policy: &ExportPolicy) -> Vec<PathDep> {
    let Ok(packages) = gitfiles::path_packages(cwd) else {
        return Vec::new();
    };
    let outside = packages
        .into_iter()
        .filter(|dir| !top.is_some_and(|top| dir.starts_with(top)));
    outside
        .map(|dir| PathDep {
            files: match gitfiles::top_level(&dir) {
                Some(_) => served_in(&dir, policy),
                None => Served::everything(),
            },
            dir,
        })
        .collect()
}

/// `--export-file` paths, absolute and resolved. A file that is not there
/// is an error: it would be silently not served.
fn named_files(cwd: &Path, policy: &ExportPolicy) -> anyhow::Result<Vec<PathBuf>> {
    policy
        .files
        .iter()
        .map(|file| {
            cwd.join(file).canonicalize().map_err(|e| {
                anyhow::anyhow!(
                    "--export-file {}: {e}; give the path of a file that exists",
                    file.display()
                )
            })
        })
        .collect()
}

/// Tells a root that covers the home directory, in either form.
struct HomeGuard<'a> {
    /// Home as written and resolved; `None` without `HOME`.
    home: Option<(PathBuf, PathBuf)>,
    fs: &'a dyn Filesystem,
}

impl<'a> HomeGuard<'a> {
    fn new(home: Option<&Path>, fs: &'a dyn Filesystem) -> Self {
        let home = home.map(|h| (h.to_path_buf(), fs.resolve(h)));
        HomeGuard { home, fs }
    }

    /// Whether `root` is home or above it, as written or resolved.
    fn covers(&self, root: &Path) -> bool {
        let Some((written, resolved)) = &self.home else {
            return false;
        };
        written.starts_with(root) || resolved.starts_with(self.fs.resolve(root))
    }
}

/// What home serves and what a placed process may name.
#[derive(Debug, PartialEq, Eq)]
pub struct ExportPlan {
    /// One export per resolved root that exists, with its class.
    pub specs: Vec<ExportSpec>,
    /// Every root in each form: as written, and resolved. Cargo passes
    /// paths in the form it was given, which may run through a symlink.
    pub roots: Vec<PathBuf>,
    /// The writable roots, in both forms.
    pub writable: Vec<PathBuf>,
    /// Roots left out because they cover the home directory, as written.
    pub refused: Vec<PathBuf>,
    /// Files the user named that no root holds.
    pub unplaced: Vec<PathBuf>,
    /// Writable roots left out because they hold a root that workers may
    /// only read.
    pub shadowing: Vec<Shadowing>,
}

/// A writable root that holds a root with a narrower class. A worker could
/// rename a directory between the two: withholding and read-only status
/// follow a path's text, so the files would then show and take writes
/// under the writable root's name.
#[derive(Debug, PartialEq, Eq)]
pub struct Shadowing {
    pub writable: PathBuf,
    pub holds: PathBuf,
}

impl Shadowing {
    /// What to tell the user, with the way out.
    pub fn advice(&self) -> String {
        format!(
            "{} is writable and holds {}, which workers may only read, so no worker \
             uses {}; processes that write there run at home (set CARGO_TARGET_DIR \
             and CARGO_BUILD_BUILD_DIR to directories outside the project and its \
             dependencies)",
            self.writable.display(),
            self.holds.display(),
            self.writable.display()
        )
    }
}

/// A candidate root and the path it resolves to.
struct Resolved {
    resolved: PathBuf,
    candidate: Candidate,
}

/// The plan for the roots that exist, and the writable ones, which cargo
/// makes. A root named twice keeps its most permissive class: writable,
/// then static, then read-only.
pub fn plan(inputs: &RootInputs, fs: &dyn Filesystem) -> ExportPlan {
    let guard = HomeGuard::new(inputs.home.as_deref(), fs);
    let (refused, mut kept): (Vec<_>, Vec<_>) = inputs
        .candidates(&guard)
        .into_iter()
        .filter(|c| c.class == ExportClass::Writable || fs.exists(&c.path))
        .map(|candidate| Resolved {
            resolved: fs.resolve(&candidate.path),
            candidate,
        })
        .partition(|r| guard.covers(&r.candidate.path));
    kept.sort_by_key(|r| (r.resolved.clone(), precedence(r.candidate.class)));
    let mut specs: Vec<ExportSpec> = Vec::new();
    for root in &kept {
        if specs.last().is_none_or(|s| s.path != root.resolved) {
            specs.push(spec_of(root, &inputs.named));
        }
    }
    let shadowing = shadowing_of(&specs);
    let left_out = |path: &Path| shadowing.iter().any(|s| s.writable == path);
    specs.retain(|s| !left_out(&s.path));
    kept.retain(|r| !left_out(&r.resolved));
    let forms = |keep: &dyn Fn(ExportClass) -> bool| {
        let paths = kept.iter().filter(|r| keep(r.candidate.class));
        both_forms(paths.flat_map(|r| [r.resolved.clone(), r.candidate.path.clone()]))
    };
    let unplaced = inputs.named.iter().filter(|file| {
        let holds = |spec: &ExportSpec| file.starts_with(&spec.path);
        !specs.iter().any(holds)
    });
    ExportPlan {
        roots: forms(&|_| true),
        writable: forms(&|c| c == ExportClass::Writable),
        unplaced: unplaced.cloned().collect(),
        refused: both_forms(refused.into_iter().map(|r| r.candidate.path)),
        specs,
        shadowing,
    }
}

/// Each writable root with a root of another class below it. Writable
/// roots nested in each other are fine: neither has protection to lose.
fn shadowing_of(specs: &[ExportSpec]) -> Vec<Shadowing> {
    let writable = specs.iter().filter(|s| s.class == ExportClass::Writable);
    writable
        .filter_map(|w| {
            let held = specs.iter().find(|s| {
                s.class != ExportClass::Writable && s.path != w.path && s.path.starts_with(&w.path)
            });
            held.map(|h| Shadowing {
                writable: w.path.clone(),
                holds: h.path.clone(),
            })
        })
        .collect()
}

/// The export of `root`, with the files the user named added to its list.
fn spec_of(root: &Resolved, named: &[PathBuf]) -> ExportSpec {
    let served = root.candidate.served.clone().map(|mut served| {
        for file in named {
            if let Ok(rel) = file.strip_prefix(&root.resolved) {
                served.name(rel.as_os_str().as_bytes().to_vec());
            }
        }
        Arc::new(served)
    });
    ExportSpec {
        path: root.resolved.clone(),
        class: root.candidate.class,
        served,
    }
}

fn precedence(class: ExportClass) -> u8 {
    match class {
        ExportClass::Writable => 0,
        ExportClass::Static => 1,
        ExportClass::ReadOnly => 2,
    }
}

fn both_forms(paths: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = paths.collect();
    all.sort();
    all.dedup();
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::wire::Kind;

    /// `/h/.cargo` is a link to `/srv/cargo`; `/gone` does not exist.
    struct LinkedCargo;

    impl Filesystem for LinkedCargo {
        fn resolve(&self, path: &Path) -> PathBuf {
            match path.strip_prefix("/h/.cargo") {
                Ok(rest) => Path::new("/srv/cargo").join(rest),
                Err(_) => path.to_path_buf(),
            }
        }
        fn exists(&self, path: &Path) -> bool {
            !path.starts_with("/gone") && !path.starts_with("/h/.cargo/git")
        }
    }

    fn inputs(target_dir: Option<&str>, build_dir: Option<&str>) -> RootInputs {
        RootInputs {
            cwd: "/p/sub".into(),
            home: Some("/u".into()),
            git_top: Some("/p".into()),
            cargo_home: Some("/h/.cargo".into()),
            target_dir: target_dir.map(OsString::from),
            build_dir: build_dir.map(OsString::from),
            git_files: Some(Served::of_files(
                ["Cargo.toml", "sub/src/lib.rs", "sub/.env", "other/x.rs"]
                    .map(|f| f.as_bytes().to_vec()),
            )),
            path_deps: Vec::new(),
            named: Vec::new(),
        }
    }

    fn spec(path: &str, class: ExportClass) -> (String, ExportClass) {
        (path.to_string(), class)
    }

    #[test]
    fn each_root_is_exported_once_at_its_resolved_path_with_its_class() {
        let plan = plan(&inputs(Some("t"), Some("/b")), &LinkedCargo);
        assert_eq!(
            exported(&plan),
            [
                spec("/b", ExportClass::Writable),
                spec("/p", ExportClass::ReadOnly),
                spec("/p/sub/t", ExportClass::Writable),
                spec("/srv/cargo/registry/src", ExportClass::Static),
            ]
        );
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            plan.roots,
            paths(&[
                "/b",
                "/h/.cargo/registry/src",
                "/p",
                "/p/sub/t",
                "/srv/cargo/registry/src"
            ])
        );
        assert_eq!(plan.writable, paths(&["/b", "/p/sub/t"]));
    }

    #[test]
    fn without_a_target_dir_the_project_target_is_writable() {
        let plan = plan(&inputs(None, None), &LinkedCargo);
        assert_eq!(plan.writable, [PathBuf::from("/p/target")]);
    }

    #[test]
    fn a_writable_root_cargo_has_not_made_yet_is_exported() {
        let plan = plan(&inputs(Some("/gone/t"), None), &LinkedCargo);
        assert_eq!(plan.writable, [PathBuf::from("/gone/t")]);
    }

    #[test]
    fn a_target_dir_that_is_the_project_stays_writable() {
        let plan = plan(&inputs(Some("/p"), None), &LinkedCargo);
        assert_eq!(exported(&plan)[0], spec("/p", ExportClass::Writable));
        assert!(plan.specs[0].served.is_none());
    }

    /// Every root, as the specs give them.
    fn exported(plan: &ExportPlan) -> Vec<(String, ExportClass)> {
        let shown = |s: &ExportSpec| (s.path.to_string_lossy().into_owned(), s.class);
        plan.specs.iter().map(shown).collect()
    }

    #[test]
    fn only_the_cargo_sources_a_compiler_reads_are_exported() {
        struct AllThere;
        impl Filesystem for AllThere {
            fn resolve(&self, path: &Path) -> PathBuf {
                path.to_path_buf()
            }
            fn exists(&self, _: &Path) -> bool {
                true
            }
        }
        let plan = plan(&inputs(Some("/t"), None), &AllThere);
        let cargo: Vec<_> = exported(&plan)
            .into_iter()
            .filter(|(p, _)| p.starts_with("/h/.cargo"))
            .collect();
        assert_eq!(
            cargo,
            [
                ("/h/.cargo/git/checkouts".to_string(), ExportClass::Static),
                ("/h/.cargo/registry/src".to_string(), ExportClass::Static),
            ]
        );
    }

    #[test]
    fn a_git_top_level_that_is_home_gives_way_to_the_working_directory() {
        let mut inputs = inputs(Some("t"), None);
        inputs.home = Some("/p".into());
        let plan = plan(&inputs, &LinkedCargo);
        assert_eq!(
            exported(&plan),
            [
                ("/p/sub".to_string(), ExportClass::ReadOnly),
                ("/p/sub/t".to_string(), ExportClass::Writable),
                ("/srv/cargo/registry/src".to_string(), ExportClass::Static),
            ]
        );
        assert_eq!(plan.refused, [PathBuf::from("/p")]);
    }

    #[test]
    fn no_root_covers_home() {
        let mut inputs = inputs(Some("/"), Some("/u"));
        inputs.git_top = None;
        inputs.cwd = "/u".into();
        let plan = plan(&inputs, &LinkedCargo);
        assert_eq!(
            exported(&plan),
            [("/srv/cargo/registry/src".to_string(), ExportClass::Static)]
        );
        let refused = ["/", "/u"].map(PathBuf::from);
        assert_eq!(plan.refused, refused);
    }

    #[test]
    fn a_writable_root_that_holds_a_read_only_one_is_left_out() {
        let mut inputs = inputs(Some("/srv/ci"), None);
        inputs.git_top = Some("/srv/ci/src/proj".into());
        inputs.cwd = "/srv/ci/src/proj".into();
        let plan = plan(&inputs, &LinkedCargo);
        assert!(plan.writable.is_empty(), "{:?}", plan.writable);
        assert!(!plan.roots.contains(&PathBuf::from("/srv/ci")));
        assert_eq!(
            exported(&plan),
            [
                ("/srv/cargo/registry/src".to_string(), ExportClass::Static),
                ("/srv/ci/src/proj".to_string(), ExportClass::ReadOnly),
            ]
        );
        let held = Shadowing {
            writable: "/srv/ci".into(),
            holds: "/srv/ci/src/proj".into(),
        };
        assert_eq!(plan.shadowing, [held]);
    }

    #[test]
    fn writable_roots_inside_each_other_are_both_kept() {
        let plan = plan(&inputs(Some("/t"), Some("/t/build")), &LinkedCargo);
        assert_eq!(plan.writable, ["/t", "/t/build"].map(PathBuf::from));
        assert!(plan.shadowing.is_empty());
    }

    #[test]
    fn home_is_compared_in_its_resolved_form() {
        let mut inputs = inputs(None, None);
        inputs.git_top = Some("/srv/cargo".into());
        inputs.home = Some("/h/.cargo/u".into());
        let plan = plan(&inputs, &LinkedCargo);
        assert_eq!(plan.refused, [PathBuf::from("/srv/cargo")]);
    }

    /// What the plan serves of the read-only root at `path`.
    fn served_at<'a>(plan: &'a ExportPlan, path: &str) -> &'a Served {
        let root = plan.specs.iter().find(|s| s.path == Path::new(path));
        root.and_then(|s| s.served.as_deref())
            .unwrap_or_else(|| panic!("no filtered root at {path}"))
    }

    fn serves(served: &Served, rel: &str) -> bool {
        served.serves(rel.as_bytes(), Kind::File)
    }

    #[test]
    fn a_read_only_root_serves_what_git_tracks_and_the_other_roots_serve_all() {
        let plan = plan(&inputs(None, None), &LinkedCargo);
        let project = served_at(&plan, "/p");
        assert!(serves(project, "Cargo.toml"));
        assert!(serves(project, "sub/src/lib.rs"));
        assert!(!serves(project, "sub/untracked.rs"));
        assert!(!serves(project, ".git/config"));
        assert!(!serves(project, "sub/.env"));
        let others = plan
            .specs
            .iter()
            .filter(|s| s.class != ExportClass::ReadOnly);
        assert!(others.into_iter().all(|s| s.served.is_none()));
    }

    #[test]
    fn a_working_directory_root_serves_what_is_tracked_below_it() {
        let mut inputs = inputs(None, None);
        inputs.home = Some("/p".into());
        let plan = plan(&inputs, &LinkedCargo);
        let sub = served_at(&plan, "/p/sub");
        assert!(serves(sub, "src/lib.rs"));
        assert!(!serves(sub, "Cargo.toml"));
        assert!(!serves(sub, "../other/x.rs"));
    }

    #[test]
    fn outside_git_the_working_directory_is_served_whole_but_for_secrets() {
        let mut inputs = inputs(None, None);
        (inputs.git_top, inputs.git_files) = (None, None);
        inputs.cwd = "/w".into();
        let plan = plan(&inputs, &LinkedCargo);
        let project = served_at(&plan, "/w");
        assert!(serves(project, "anything/at/all.rs"));
        assert!(!serves(project, "anything/.env"));
    }

    #[test]
    fn a_path_dependency_outside_the_top_level_is_served_with_its_own_files() {
        let mut inputs = inputs(None, None);
        let dep = |dir: &str, file: &str| PathDep {
            dir: dir.into(),
            files: Served::of_files([file.as_bytes().to_vec()]),
        };
        inputs.path_deps = vec![dep("/d/dep", "src/lib.rs"), dep("/p/crates/x", "src/x.rs")];
        let plan = plan(&inputs, &LinkedCargo);
        let served = served_at(&plan, "/d/dep");
        assert!(serves(served, "src/lib.rs"));
        assert!(!serves(served, "src/other.rs"));
        let inside_top = plan
            .specs
            .iter()
            .any(|s| s.path == Path::new("/p/crates/x"));
        assert!(
            !inside_top,
            "a member of the top level has no root of its own"
        );
    }

    #[test]
    fn a_path_dependency_the_working_directory_root_does_not_cover_is_still_exported() {
        let mut inputs = inputs(None, None);
        inputs.home = Some("/p".into());
        inputs.path_deps = vec![PathDep {
            dir: "/p/lib".into(),
            files: Served::everything(),
        }];
        let plan = plan(&inputs, &LinkedCargo);
        assert!(plan.specs.iter().any(|s| s.path == Path::new("/p/lib")));
    }

    #[test]
    fn a_named_file_is_served_and_one_no_root_holds_is_reported() {
        let mut inputs = inputs(None, None);
        inputs.named = vec!["/p/sub/.env".into(), "/elsewhere/key.pem".into()];
        let plan = plan(&inputs, &LinkedCargo);
        assert!(serves(served_at(&plan, "/p"), "sub/.env"));
        assert_eq!(plan.unplaced, [PathBuf::from("/elsewhere/key.pem")]);
    }
}
