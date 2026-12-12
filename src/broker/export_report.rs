//! What a run started in the current directory would export, and what it
//! would hold back (`xcom doctor --exports`). It builds the plan a run
//! builds, from the same inputs, and needs no worker.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::files::exports::{ExportClass, ExportSpec};
use super::files::served::{Refusal, Served};
use super::gitfiles;
use super::roots::{self, ExportPlan, ExportPolicy, RootInputs};
use crate::eligibility::HostFilesystem;

/// Paths named under each reason, so a long list stays readable.
const EXAMPLES: usize = 20;

#[derive(Debug, Serialize)]
pub struct ExportsReport {
    /// The directory the run would start in.
    pub directory: String,
    pub roots: Vec<RootReport>,
    /// Roots left out because they hold the home directory.
    pub refused: Vec<String>,
    /// Things that make the list smaller than the user may expect.
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct RootReport {
    pub path: String,
    /// `read-only`, `static` or `writable`.
    pub class: &'static str,
    /// What the root serves.
    pub serves: &'static str,
    /// Files a worker can see. For a writable root, the files there now.
    pub files: u64,
    /// Never served, whatever the root lists.
    pub never_served: Vec<&'static str>,
    pub withheld: Vec<Withheld>,
}

/// Files a root holds that no worker sees, for one reason.
#[derive(Debug, Serialize)]
pub struct Withheld {
    /// `untracked`, `ignored` or `secret-shaped`.
    pub why: &'static str,
    pub count: usize,
    /// Paths below the root; at most `EXAMPLES`.
    pub examples: Vec<String>,
}

/// The report for a run started in the current directory.
pub fn report(policy: &ExportPolicy) -> anyhow::Result<ExportsReport> {
    let inputs = RootInputs::gather(policy)?;
    Ok(report_of(&inputs, policy))
}

fn report_of(inputs: &RootInputs, policy: &ExportPolicy) -> ExportsReport {
    let plan = roots::plan(inputs, &HostFilesystem);
    let examiner = Examiner {
        policy,
        roots: plan.specs.iter().map(|s| s.path.as_path()).collect(),
    };
    ExportsReport {
        directory: inputs.cwd.display().to_string(),
        roots: plan.specs.iter().map(|s| examiner.root(s)).collect(),
        refused: plan
            .refused
            .iter()
            .map(|p| p.display().to_string())
            .collect(),
        notes: notes(&plan),
    }
}

fn notes(plan: &ExportPlan) -> Vec<String> {
    let unplaced = plan.unplaced.iter().map(|f| {
        format!(
            "{} is in no exported root, so no worker sees it",
            f.display()
        )
    });
    let shadowing = plan.shadowing.iter().map(|s| s.advice());
    unplaced.chain(shadowing).collect()
}

/// The plan's roots and the policy, which every root's report needs.
struct Examiner<'a> {
    policy: &'a ExportPolicy,
    roots: Vec<&'a Path>,
}

impl Examiner<'_> {
    fn root(&self, spec: &ExportSpec) -> RootReport {
        let nested: Vec<&Path> = self
            .roots
            .iter()
            .copied()
            .filter(|p| *p != spec.path && p.starts_with(&spec.path))
            .collect();
        let tree = Tree::new(&spec.path, &nested);
        let (files, withheld) = match &spec.served {
            Some(served) => self.held_back(spec, (served, &tree)),
            None => (tree.files().len(), Vec::new()),
        };
        let (class, serves) = self.describe(spec);
        RootReport {
            path: spec.path.display().to_string(),
            class,
            serves,
            files: files as u64,
            never_served: spec.served.iter().map(|_| ".git").collect(),
            withheld,
        }
    }

    fn describe(&self, spec: &ExportSpec) -> (&'static str, &'static str) {
        match (spec.class, &spec.served) {
            (ExportClass::Writable, _) => ("writable", "what cargo writes"),
            (ExportClass::Static, _) => ("static", "every file"),
            (ExportClass::ReadOnly, None) => ("read-only", "every file"),
            (ExportClass::ReadOnly, Some(s)) if s.file_count().is_none() => {
                ("read-only", "every file but secret-shaped ones")
            }
            (ExportClass::ReadOnly, Some(_)) if self.policy.untracked => {
                ("read-only", "tracked and untracked files")
            }
            (ExportClass::ReadOnly, Some(_)) => ("read-only", "tracked files"),
        }
    }

    /// The served count and what the root holds back.
    fn held_back(
        &self,
        spec: &ExportSpec,
        (served, tree): (&Served, &Tree),
    ) -> (usize, Vec<Withheld>) {
        let listed = served.file_count();
        let on_disk = match listed {
            Some(_) => Vec::new(),
            None => tree.files(),
        };
        let secret: Vec<String> = match listed {
            Some(_) => served
                .secret_files()
                .iter()
                .map(|f| gitfiles::display(f))
                .collect(),
            None => secret_among(&on_disk, served),
        };
        let files = listed.unwrap_or_else(|| on_disk.len() - secret.len());
        let mut withheld = Vec::new();
        if listed.is_some() {
            withheld.extend(self.untracked(spec, tree));
            withheld.extend(ignored(spec, tree));
        }
        withheld.extend(named("secret-shaped", secret));
        (files, withheld)
    }

    /// Untracked files not served: all of them, unless the run exports them.
    fn untracked(&self, spec: &ExportSpec, tree: &Tree) -> Option<Withheld> {
        let listed = gitfiles::untracked(&spec.path).ok()?;
        let held: Vec<String> = match self.policy.untracked {
            true => Vec::new(),
            false => listed.iter().map(|f| gitfiles::display(f)).collect(),
        };
        named("untracked", tree.outside_nested(held))
    }
}

fn ignored(spec: &ExportSpec, tree: &Tree) -> Option<Withheld> {
    let listed = gitfiles::ignored(&spec.path).ok()?;
    let held: Vec<String> = listed.iter().map(|f| gitfiles::display(f)).collect();
    named("ignored", tree.outside_nested(held))
}

fn named(why: &'static str, mut paths: Vec<String>) -> Option<Withheld> {
    if paths.is_empty() {
        return None;
    }
    paths.sort();
    let count = paths.len();
    paths.truncate(EXAMPLES);
    Some(Withheld {
        why,
        count,
        examples: paths,
    })
}

/// A root and the roots nested in it, which are not its own files.
struct Tree {
    root: PathBuf,
    nested: Vec<PathBuf>,
}

impl Tree {
    fn new(root: &Path, nested: &[&Path]) -> Tree {
        Tree {
            root: root.to_path_buf(),
            nested: nested.iter().map(|p| p.to_path_buf()).collect(),
        }
    }

    /// The files below the root now, as paths below it, less the nested
    /// roots and `.git`.
    fn files(&self) -> Vec<String> {
        let mut files = Vec::new();
        self.visit(&self.root, &mut files);
        files
    }

    fn visit(&self, dir: &Path, files: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if self.skips(&path) {
                continue;
            }
            if kind.is_dir() {
                self.visit(&path, files);
            } else if kind.is_file() {
                files.push(self.relative(&path));
            }
        }
    }

    fn skips(&self, path: &Path) -> bool {
        let is_git = path.file_name().is_some_and(|n| n == ".git");
        is_git || self.nested.iter().any(|n| path.starts_with(n))
    }

    fn relative(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        rel.display().to_string()
    }

    /// `held`, less the paths in a nested root.
    fn outside_nested(&self, held: Vec<String>) -> Vec<String> {
        let inside = |rel: &String| {
            self.nested
                .iter()
                .any(|n| self.root.join(rel).starts_with(n))
        };
        held.into_iter().filter(|rel| !inside(rel)).collect()
    }
}

/// The secret-shaped files among `files`, for a root served whole.
fn secret_among(files: &[String], served: &Served) -> Vec<String> {
    let refused = |rel: &&String| served.refusal(rel.as_bytes()) == Some(Refusal::SecretShaped);
    files.iter().filter(refused).cloned().collect()
}

impl ExportsReport {
    /// The report as lines for a person.
    pub fn human(&self) -> String {
        let mut out = format!("A run started in {} would export:\n", self.directory);
        for root in &self.roots {
            out.push_str(&root.human());
        }
        for path in &self.refused {
            out.push_str(&format!(
                "\n{path} holds your home directory, so no worker would see it.\n"
            ));
        }
        for note in &self.notes {
            out.push_str(&format!("\nnote: {note}\n"));
        }
        out
    }
}

impl RootReport {
    fn human(&self) -> String {
        let mut out = format!(
            "\n{:<10}{}\n          {} files, {}\n",
            self.class, self.path, self.files, self.serves
        );
        if !self.never_served.is_empty() {
            let names = self.never_served.join(", ");
            out.push_str(&format!("          never served: {names}\n"));
        }
        for held in &self.withheld {
            out.push_str(&format!(
                "          withheld, {}: {}\n",
                held.why, held.count
            ));
            for example in &held.examples {
                out.push_str(&format!("            {example}\n"));
            }
            if held.count > held.examples.len() {
                let more = held.count - held.examples.len();
                out.push_str(&format!("            and {more} more\n"));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::gitfiles::fixture;
    use crate::private_dir::PrivateDir;

    /// The report for a run started in the fixture repository.
    fn report_for_fixture(policy: &ExportPolicy) -> (PrivateDir, ExportsReport) {
        let dir = PrivateDir::create("report-test").unwrap();
        let repo = dir.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        fixture::repository(&repo);
        let inputs = RootInputs {
            cwd: repo.clone(),
            home: Some("/nobody".into()),
            git_top: Some(repo.clone()),
            cargo_home: None,
            target_dir: None,
            build_dir: None,
            git_files: Some(roots::served_in(&repo, policy)),
            path_deps: Vec::new(),
            named: policy.files.clone(),
        };
        (dir, report_of(&inputs, policy))
    }

    /// `(why, count)` of each reason the project root holds files back.
    fn withheld(report: &ExportsReport) -> Vec<(&'static str, usize)> {
        let project = &report.roots[0];
        project.withheld.iter().map(|w| (w.why, w.count)).collect()
    }

    #[test]
    fn the_report_counts_what_is_served_and_what_is_withheld_and_why() {
        let (_dir, report) = report_for_fixture(&ExportPolicy::default());
        let project = &report.roots[0];
        assert_eq!((project.class, project.files), ("read-only", 3));
        assert_eq!(project.never_served, [".git"]);
        assert_eq!(
            withheld(&report),
            [("untracked", 2), ("ignored", 2), ("secret-shaped", 1)]
        );
        let secret = &project.withheld[2];
        assert_eq!(secret.examples, [".env"]);
    }

    #[test]
    fn export_untracked_moves_untracked_files_from_withheld_to_served() {
        let policy = ExportPolicy {
            untracked: true,
            files: Vec::new(),
        };
        let (_dir, report) = report_for_fixture(&policy);
        assert_eq!(report.roots[0].files, 4);
        assert_eq!(withheld(&report), [("ignored", 2), ("secret-shaped", 2)]);
    }

    #[test]
    fn the_examples_stop_at_twenty_and_the_count_does_not() {
        let paths: Vec<String> = (0..45).map(|n| format!("f{n:02}")).collect();
        let held = named("untracked", paths).unwrap();
        assert_eq!((held.count, held.examples.len()), (45, EXAMPLES));
        assert_eq!(held.examples[0], "f00");
        assert!(named("untracked", Vec::new()).is_none());
    }

    #[test]
    fn the_listing_for_people_names_each_root_and_the_withheld_paths() {
        let (_dir, report) = report_for_fixture(&ExportPolicy::default());
        let text = report.human();
        assert!(text.contains("tracked files"), "{text}");
        assert!(text.contains("withheld, secret-shaped: 1"), "{text}");
        assert!(text.contains("never served: .git"), "{text}");
        assert!(text.contains("new.txt"), "{text}");
    }
}
