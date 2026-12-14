//! A directory only this user can enter, removed on drop.

use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use ring::rand::{SecureRandom, SystemRandom};

/// Names tried before giving up; with 128 random bits each, a second try
/// means another program took the name on purpose.
const ATTEMPTS: usize = 8;

pub struct PrivateDir {
    path: PathBuf,
}

impl PrivateDir {
    /// A new directory under the temp dir with a name nobody can guess.
    /// `mkdir` fails on a name that exists, so a planted directory or link
    /// is never used: another name is tried.
    pub fn create(purpose: &str) -> io::Result<Self> {
        for _ in 0..ATTEMPTS {
            let path = std::env::temp_dir().join(format!("xcom-{purpose}-{}", random_hex()?));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(PrivateDir { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{ATTEMPTS} random names in the temp dir were all taken"),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 128 random bits as 32 hex digits.
pub fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("the system gave no random bytes"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn two_directories_get_different_unguessable_names_and_mode_0700() {
        let (a, b) = (
            PrivateDir::create("t").unwrap(),
            PrivateDir::create("t").unwrap(),
        );
        assert_ne!(a.path(), b.path());
        let name = a.path().file_name().unwrap().to_string_lossy().into_owned();
        let suffix = name.strip_prefix("xcom-t-").unwrap();
        assert!(
            suffix.len() == 32 && suffix.chars().all(|c| c.is_ascii_hexdigit()),
            "{name}"
        );
        let mode = std::fs::metadata(a.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
