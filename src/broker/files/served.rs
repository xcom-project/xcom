//! Which files of a read-only root a worker is shown (`docs/spec/files.md`,
//! "What a run exports"). A root lists the files home serves, taken once at
//! the start of the run, or serves every file below it. Either way `.git`
//! is never served, and a secret-shaped file is not, unless the user named
//! it.

use std::collections::HashSet;

use crate::fs::wire::Kind;

/// The files of one root a worker may see, as paths below the root with no
/// leading slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    listed: Option<Listed>,
    /// Files the user named with `--export-file`: served even when
    /// secret-shaped.
    named: HashSet<Vec<u8>>,
}

/// The files, and every directory above one of them. A directory with no
/// served file below it is not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    files: HashSet<Vec<u8>>,
    dirs: HashSet<Vec<u8>>,
}

impl Served {
    /// Every file below the root: a directory outside git has no list.
    pub fn everything() -> Self {
        Served {
            listed: None,
            named: HashSet::new(),
        }
    }

    /// Exactly these files, as `git ls-files` names them.
    pub fn of_files(files: impl IntoIterator<Item = Vec<u8>>) -> Self {
        Served {
            listed: Some(Listed::of(files)),
            named: HashSet::new(),
        }
    }

    /// Serves `file` too, secret-shaped or not.
    pub fn name(&mut self, file: Vec<u8>) {
        if let Some(listed) = &mut self.listed {
            listed.add(file.clone());
        }
        self.named.insert(file);
    }

    /// The same files, for the root `prefix` below this one.
    pub fn below(&self, prefix: &[u8]) -> Served {
        let strip = |path: &Vec<u8>| {
            path.strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix(b"/"))
                .map(<[u8]>::to_vec)
        };
        let listed = self
            .listed
            .as_ref()
            .map(|l| Listed::of(l.files.iter().filter_map(strip)));
        Served {
            listed,
            named: self.named.iter().filter_map(strip).collect(),
        }
    }

    /// Whether the worker is shown the entry at `rel`, of this `kind`. The
    /// root itself, `rel` empty, always is.
    pub fn serves(&self, rel: &[u8], kind: Kind) -> bool {
        if rel.is_empty() {
            return true;
        }
        if rel.split(|&b| b == b'/').any(|part| part == b".git") {
            return false;
        }
        match kind {
            Kind::Dir => self.listed.as_ref().is_none_or(|l| l.dirs.contains(rel)),
            Kind::File => self.is_listed(rel) && self.may_show(rel),
        }
    }

    /// Whether a worker may learn that an entry at `rel` exists or has
    /// gone, whatever its kind: one there could be served, and a
    /// secret-shaped name only when the user named it. A directory with a
    /// secret-shaped name is shown, but its removal is not named.
    pub fn may_name(&self, rel: &[u8]) -> bool {
        self.serves(rel, Kind::File) || (self.serves(rel, Kind::Dir) && self.may_show(rel))
    }

    /// Why a file the root holds is not served, if it is not.
    pub fn refusal(&self, rel: &[u8]) -> Option<Refusal> {
        match (self.is_listed(rel), self.may_show(rel)) {
            (true, false) => Some(Refusal::SecretShaped),
            (false, _) => Some(Refusal::NotListed),
            (true, true) => None,
        }
    }

    /// How many files the list holds that are served; `None` for a root
    /// that serves every file.
    pub fn file_count(&self) -> Option<usize> {
        let listed = self.listed.as_ref()?;
        Some(listed.files.iter().filter(|f| self.may_show(f)).count())
    }

    /// The listed files that are secret-shaped and not named.
    pub fn secret_files(&self) -> Vec<&[u8]> {
        let listed = self.listed.iter().flat_map(|l| &l.files);
        let mut secret: Vec<&[u8]> = listed
            .filter(|f| !self.may_show(f))
            .map(Vec::as_slice)
            .collect();
        secret.sort();
        secret
    }

    fn is_listed(&self, rel: &[u8]) -> bool {
        self.listed.as_ref().is_none_or(|l| l.files.contains(rel))
    }

    fn may_show(&self, rel: &[u8]) -> bool {
        self.named.contains(rel) || !is_secret_shaped(file_name(rel))
    }
}

/// Why a file is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not in the list: untracked or ignored.
    NotListed,
    SecretShaped,
}

impl Listed {
    fn of(files: impl IntoIterator<Item = Vec<u8>>) -> Self {
        let mut listed = Listed {
            files: HashSet::new(),
            dirs: HashSet::from([Vec::new()]),
        };
        files.into_iter().for_each(|f| listed.add(f));
        listed
    }

    fn add(&mut self, file: Vec<u8>) {
        let mut at = file.len();
        while let Some(slash) = file[..at].iter().rposition(|&b| b == b'/') {
            at = slash;
            self.dirs.insert(file[..at].to_vec());
        }
        self.files.insert(file);
    }
}

fn file_name(rel: &[u8]) -> &[u8] {
    rel.rsplit(|&b| b == b'/').next().unwrap_or(rel)
}

/// A file name that usually holds a secret: `.env*`, `*.pem`, `*.key`,
/// `id_*` and `credentials*`, in any case.
pub fn is_secret_shaped(name: &[u8]) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(b".env")
        || name.ends_with(b".pem")
        || name.ends_with(b".key")
        || name.starts_with(b"id_")
        || name.starts_with(b"credentials")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(files: &[&str]) -> Served {
        Served::of_files(files.iter().map(|f| f.as_bytes().to_vec()))
    }

    fn shown(served: &Served, (rel, kind): (&str, Kind)) -> bool {
        served.serves(rel.as_bytes(), kind)
    }

    #[test]
    fn a_listed_file_and_the_directories_above_it_are_served() {
        let served = listed(&["Cargo.toml", "src/a/lib.rs"]);
        assert!(shown(&served, ("", Kind::Dir)));
        assert!(shown(&served, ("Cargo.toml", Kind::File)));
        assert!(shown(&served, ("src", Kind::Dir)));
        assert!(shown(&served, ("src/a", Kind::Dir)));
        assert!(shown(&served, ("src/a/lib.rs", Kind::File)));
    }

    #[test]
    fn what_the_list_leaves_out_is_not_served() {
        let served = listed(&["src/lib.rs"]);
        assert!(!shown(&served, ("src/new.rs", Kind::File)));
        assert!(!shown(&served, ("notes", Kind::Dir)));
        assert!(!shown(&served, ("src/lib.rs", Kind::Dir)));
        assert_eq!(served.refusal(b"src/new.rs"), Some(Refusal::NotListed));
    }

    #[test]
    fn git_is_never_served() {
        for served in [listed(&["a"]), Served::everything()] {
            assert!(!shown(&served, (".git", Kind::Dir)));
            assert!(!shown(&served, (".git/config", Kind::File)));
            assert!(!shown(&served, ("sub/.git", Kind::File)));
            assert!(!shown(&served, ("sub/.git/HEAD", Kind::File)));
        }
        let mut named = listed(&["a"]);
        named.name(b".git/config".to_vec());
        assert!(!shown(&named, (".git/config", Kind::File)));
    }

    #[test]
    fn a_root_with_no_list_serves_every_file_but_the_secret_ones() {
        let served = Served::everything();
        assert!(shown(&served, ("src/anything.rs", Kind::File)));
        assert!(shown(&served, ("any/dir", Kind::Dir)));
        assert!(!shown(&served, (".env", Kind::File)));
        assert_eq!(served.file_count(), None);
    }

    #[test]
    fn secret_shaped_names_match_in_any_case_and_below_any_directory() {
        for name in [
            ".env",
            ".env.local",
            ".ENV",
            "server.pem",
            "SERVER.PEM",
            "a.key",
            "id_rsa",
            "ID_ed25519",
            "credentials",
            "credentials.json",
            "Credentials.toml",
        ] {
            assert!(is_secret_shaped(name.as_bytes()), "{name}");
            let served = listed(&[&format!("deep/dir/{name}")]);
            assert!(!shown(&served, (&format!("deep/dir/{name}"), Kind::File)));
        }
        for name in [
            "env",
            "environment.rs",
            "keyboard.rs",
            "pem",
            "ids.rs",
            "cred.rs",
        ] {
            assert!(!is_secret_shaped(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn a_tracked_secret_is_refused_unless_it_is_named() {
        let mut served = listed(&[".env", "src/lib.rs"]);
        assert!(!shown(&served, (".env", Kind::File)));
        assert_eq!(served.refusal(b".env"), Some(Refusal::SecretShaped));
        assert_eq!(served.secret_files(), [b".env".as_slice()]);
        served.name(b".env".to_vec());
        assert!(shown(&served, (".env", Kind::File)));
        assert!(served.secret_files().is_empty());
        assert!(shown(&served, ("src/lib.rs", Kind::File)));
    }

    #[test]
    fn a_removal_is_named_only_where_an_entry_could_be_served() {
        let served = listed(&["src/lib.rs", ".env"]);
        assert!(served.may_name(b"src"));
        assert!(served.may_name(b"src/lib.rs"));
        assert!(!served.may_name(b"src/new.rs"));
        assert!(!served.may_name(b".env"));
        let everything = Served::everything();
        assert!(everything.may_name(b"src/new.rs"));
        assert!(!everything.may_name(b".env"));
        assert!(!everything.may_name(b".git"));
    }

    #[test]
    fn a_named_file_brings_its_directories() {
        let mut served = listed(&["a.rs"]);
        served.name(b"private/notes.txt".to_vec());
        assert!(shown(&served, ("private", Kind::Dir)));
        assert!(shown(&served, ("private/notes.txt", Kind::File)));
        assert!(!shown(&served, ("private/other.txt", Kind::File)));
    }

    #[test]
    fn a_subdirectory_root_keeps_only_what_is_below_it() {
        let mut served = listed(&["Cargo.toml", "app/src/lib.rs", "app/.env", "other/x"]);
        served.name(b"app/.env".to_vec());
        let app = served.below(b"app");
        assert!(shown(&app, ("src/lib.rs", Kind::File)));
        assert!(shown(&app, (".env", Kind::File)));
        assert!(!shown(&app, ("Cargo.toml", Kind::File)));
        assert!(!shown(&app, ("other", Kind::Dir)));
        assert_eq!(app.file_count(), Some(2));
    }
}
