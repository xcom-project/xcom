//! What git and cargo say about the files a run may export. This is the
//! edge of the export plan: it runs `git` and `cargo` and returns paths.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

/// The git top level that holds `dir`, if it is in a repository.
pub fn top_level(dir: &Path) -> Option<PathBuf> {
    let out = git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let text = String::from_utf8(out).ok()?;
    Some(PathBuf::from(text.trim_end_matches('\n')))
}

/// The files git tracks below `dir`, as paths relative to it, submodules
/// included. A repository whose submodules git cannot list is listed
/// without them.
pub fn tracked(dir: &Path) -> io::Result<Vec<Vec<u8>>> {
    let with_submodules = ["ls-files", "-z", "--recurse-submodules"];
    git(dir, &with_submodules)
        .or_else(|_| git(dir, &["ls-files", "-z"]))
        .map(split_nul)
}

/// Files below `dir` that git does not track and does not ignore.
pub fn untracked(dir: &Path) -> io::Result<Vec<Vec<u8>>> {
    let args = ["ls-files", "-z", "--others", "--exclude-standard"];
    git(dir, &args).map(split_nul)
}

/// Paths below `dir` that git ignores. A wholly ignored directory is one
/// path, with a trailing slash.
pub fn ignored(dir: &Path) -> io::Result<Vec<Vec<u8>>> {
    let args = [
        "ls-files",
        "-z",
        "--others",
        "--ignored",
        "--exclude-standard",
        "--directory",
    ];
    git(dir, &args).map(split_nul)
}

/// The directories of the packages cargo builds from a path: the
/// workspace's members and the path dependencies. Offline, so it never
/// waits for a registry; a project cargo cannot resolve that way gives an
/// error, and its path dependencies are not exported.
pub fn path_packages(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--offline"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(first_line(&out.stderr)));
    }
    packages_without_source(&out.stdout).map_err(io::Error::other)
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    source: Option<String>,
    manifest_path: PathBuf,
}

/// The manifest directories of the packages that have no registry or git
/// source, from `cargo metadata` output.
fn packages_without_source(json: &[u8]) -> Result<Vec<PathBuf>, serde_json::Error> {
    let metadata: Metadata = serde_json::from_slice(json)?;
    let local = metadata.packages.into_iter().filter(|p| p.source.is_none());
    Ok(local
        .filter_map(|p| p.manifest_path.parent().map(Path::to_path_buf))
        .collect())
}

fn git(dir: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    match out.status.success() {
        true => Ok(out.stdout),
        false => Err(io::Error::other(first_line(&out.stderr))),
    }
}

fn first_line(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines().next().unwrap_or("no message").to_string()
}

fn split_nul(bytes: Vec<u8>) -> Vec<Vec<u8>> {
    let names = bytes.split(|&b| b == 0).filter(|n| !n.is_empty());
    names.map(<[u8]>::to_vec).collect()
}

/// A path as git prints it, for a message.
pub fn display(path: &[u8]) -> String {
    let os = OsString::from_vec(path.to_vec());
    os.to_string_lossy().into_owned()
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repository in `dir` with tracked `a.txt`, `sub/b.txt` and `.env`,
    /// untracked `new.txt` and `key.pem`, an ignored `skip.log`, and an
    /// ignored directory `out/`. Each file holds its own name.
    pub(crate) fn repository(dir: &Path) {
        run_git(dir, &["init", "-q", "."]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::create_dir(dir.join("out")).unwrap();
        std::fs::write(dir.join(".gitignore"), "*.log\nout/\n").unwrap();
        let files = [
            "a.txt",
            "sub/b.txt",
            ".env",
            "new.txt",
            "key.pem",
            "skip.log",
            "out/x",
        ];
        for file in files {
            std::fs::write(dir.join(file), file).unwrap();
        }
        run_git(dir, &["add", ".gitignore", "a.txt", "sub/b.txt", ".env"]);
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::repository;
    use super::*;
    use crate::private_dir::PrivateDir;

    fn names(paths: Vec<Vec<u8>>) -> Vec<String> {
        let mut names: Vec<String> = paths.iter().map(|p| display(p)).collect();
        names.sort();
        names
    }

    #[test]
    fn tracked_untracked_and_ignored_files_are_told_apart() {
        let dir = PrivateDir::create("gitfiles-test").unwrap();
        repository(dir.path());
        assert_eq!(
            names(tracked(dir.path()).unwrap()),
            [".env", ".gitignore", "a.txt", "sub/b.txt"]
        );
        assert_eq!(
            names(untracked(dir.path()).unwrap()),
            ["key.pem", "new.txt"]
        );
        assert_eq!(names(ignored(dir.path()).unwrap()), ["out/", "skip.log"]);
    }

    #[test]
    fn a_subdirectory_lists_its_own_files_relative_to_itself() {
        let dir = PrivateDir::create("gitfiles-test").unwrap();
        repository(dir.path());
        assert_eq!(names(tracked(&dir.path().join("sub")).unwrap()), ["b.txt"]);
        assert_eq!(top_level(&dir.path().join("sub")), top_level(dir.path()));
    }

    #[test]
    fn a_directory_outside_git_has_no_top_level() {
        let dir = PrivateDir::create("gitfiles-test").unwrap();
        assert_eq!(top_level(dir.path()), None);
        assert!(tracked(dir.path()).is_err());
    }

    #[test]
    fn path_packages_are_the_ones_with_no_source() {
        let json = br#"{"packages":[
            {"name":"app","source":null,"manifest_path":"/w/app/Cargo.toml"},
            {"name":"dep","source":null,"manifest_path":"/other/dep/Cargo.toml"},
            {"name":"serde","source":"registry+https://x","manifest_path":"/c/serde/Cargo.toml"}
        ],"workspace_members":[]}"#;
        assert_eq!(
            packages_without_source(json).unwrap(),
            [PathBuf::from("/w/app"), PathBuf::from("/other/dep")]
        );
    }

    #[test]
    fn cargo_finds_a_path_dependency_outside_the_project() {
        let dir = PrivateDir::create("gitfiles-test").unwrap();
        let (app, dep) = (dir.path().join("app"), dir.path().join("dep"));
        for crate_dir in [&app, &dep] {
            std::fs::create_dir_all(crate_dir.join("src")).unwrap();
            std::fs::write(crate_dir.join("src/lib.rs"), "").unwrap();
        }
        let manifest = |name: &str, deps: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{deps}")
        };
        let uses_dep = "[dependencies]\ndep = { path = \"../dep\" }\n";
        std::fs::write(app.join("Cargo.toml"), manifest("app", uses_dep)).unwrap();
        std::fs::write(dep.join("Cargo.toml"), manifest("dep", "")).unwrap();
        let found = path_packages(&app).unwrap();
        let canonical = |p: &Path| p.canonicalize().unwrap();
        let found: Vec<PathBuf> = found.iter().map(|p| canonical(p)).collect();
        assert!(found.contains(&canonical(&dep)), "{found:?}");
        assert!(found.contains(&canonical(&app)), "{found:?}");
    }
}
