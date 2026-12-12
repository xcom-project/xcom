//! This machine's identity: one Ed25519 key, and the device ID that names it.
//!
//! The ID is the SHA-256 of the key's 44-byte SubjectPublicKeyInfo, shown as
//! Syncthing shows its IDs: RFC 4648 base32, a Luhn mod-32 check character
//! after each 13, and groups of 7 joined by `-`. Base32 has no `0`/`O` or
//! `1`/`l` pair to confuse when a person reads an ID aloud or types one from a
//! phone; the check characters turn a typo into an error at `xcom trust add`
//! and not into a worker that is silently never trusted.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{bail, Context, Result};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};

/// The DER prefix of an Ed25519 SubjectPublicKeyInfo; the 32-byte key follows.
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// Length of an Ed25519 SubjectPublicKeyInfo.
pub const SPKI_LEN: usize = 44;

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const CHUNK: usize = 13;
const CHUNKS: usize = 4;

/// The name of a device: the SHA-256 of its key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId([u8; 32]);

impl DeviceId {
    pub fn of_spki(spki: &[u8]) -> Self {
        DeviceId(Sha256::digest(spki).into())
    }

    /// The first group, for log lines where the whole ID would drown the text.
    pub fn short(&self) -> String {
        self.to_string()[..7].to_string()
    }

    /// The first three groups of the ID: 20 characters, 100 bits, with their
    /// check character. A person compares this beside a pairing code; at the
    /// seven characters of `short` (35 bits) an attacker could grind a key
    /// whose ID starts the same way.
    pub fn for_comparison(&self) -> String {
        self.to_string()[..3 * 7 + 2].to_string()
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = base32(&self.0);
        let mut checked = String::with_capacity(CHUNK * CHUNKS + CHUNKS);
        for chunk in text.as_bytes().chunks(CHUNK) {
            checked.push_str(std::str::from_utf8(chunk).unwrap_or_default());
            checked.push(luhn32(chunk));
        }
        let groups: Vec<&str> = checked
            .as_bytes()
            .chunks(7)
            .map(|g| std::str::from_utf8(g).unwrap_or_default())
            .collect();
        f.write_str(&groups.join("-"))
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", self.short())
    }
}

impl FromStr for DeviceId {
    type Err = anyhow::Error;

    /// Reads an ID in any case, with or without the dashes and spaces. The
    /// letters base32 lacks are read as the digits they resemble.
    fn from_str(text: &str) -> Result<Self> {
        let cleaned: Vec<u8> = text
            .bytes()
            .filter(|b| *b != b'-' && !b.is_ascii_whitespace())
            .map(|b| match b.to_ascii_uppercase() {
                b'0' => b'O',
                b'1' => b'I',
                b'8' => b'B',
                other => other,
            })
            .collect();
        if cleaned.len() != (CHUNK + 1) * CHUNKS {
            bail!(
                "a device ID has {} characters besides dashes; this has {}",
                (CHUNK + 1) * CHUNKS,
                cleaned.len()
            );
        }
        let mut data = Vec::with_capacity(CHUNK * CHUNKS);
        for (n, chunk) in cleaned.chunks(CHUNK + 1).enumerate() {
            let (body, check) = chunk.split_at(CHUNK);
            if body.iter().any(|b| !ALPHABET.contains(b)) || !ALPHABET.contains(&check[0]) {
                bail!("a device ID holds only the letters A-Z and the digits 2-7");
            }
            if luhn32(body) != char::from(check[0]) {
                bail!(
                    "the check character after character {} is wrong, so one was mistyped. \
                     Compare with `xcom id` on the other machine",
                    (n + 1) * CHUNK
                );
            }
            data.extend_from_slice(body);
        }
        let raw = unbase32(&data).context("a device ID is not canonical base32")?;
        Ok(DeviceId(raw))
    }
}

/// RFC 4648 base32 without padding.
fn base32(bytes: &[u8]) -> String {
    let mut out = String::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[((acc >> bits) & 31) as usize]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((acc << (5 - bits)) & 31) as usize]));
    }
    out
}

/// The inverse of `base32` for exactly 32 bytes; the spare bits must be zero.
fn unbase32(text: &[u8]) -> Result<[u8; 32]> {
    let mut out = Vec::with_capacity(32);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in text {
        let value = ALPHABET
            .iter()
            .position(|a| *a == c)
            .context("bad character")? as u32;
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if out.len() != 32 || (acc & ((1 << bits) - 1)) != 0 {
        bail!("wrong length or spare bits set");
    }
    Ok(out.try_into().unwrap_or([0; 32]))
}

/// The Luhn mod-32 check character of `body`, as Syncthing computes it.
fn luhn32(body: &[u8]) -> char {
    let (mut factor, mut sum) = (1usize, 0usize);
    for &c in body {
        let code = ALPHABET.iter().position(|a| *a == c).unwrap_or(0);
        let mut addend = factor * code;
        factor = if factor == 2 { 1 } else { 2 };
        addend = addend / 32 + addend % 32;
        sum += addend;
    }
    char::from(ALPHABET[(32 - sum % 32) % 32])
}

/// This machine's key pair and what follows from it.
pub struct DeviceKey {
    pkcs8: Vec<u8>,
    spki: [u8; SPKI_LEN],
}

impl fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceKey({})", self.id().short())
    }
}

impl DeviceKey {
    pub fn generate() -> Result<Self> {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("the system cannot make a random key"))?;
        Self::from_pkcs8(pkcs8.as_ref())
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self> {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8)
            .map_err(|_| anyhow::anyhow!("not a PKCS#8 Ed25519 private key"))?;
        let mut spki = [0u8; SPKI_LEN];
        spki[..SPKI_PREFIX.len()].copy_from_slice(&SPKI_PREFIX);
        spki[SPKI_PREFIX.len()..].copy_from_slice(pair.public_key().as_ref());
        Ok(DeviceKey {
            pkcs8: pkcs8.to_vec(),
            spki,
        })
    }

    pub fn id(&self) -> DeviceId {
        DeviceId::of_spki(&self.spki)
    }

    /// The SubjectPublicKeyInfo as a fixed-size array.
    pub fn spki_array(&self) -> [u8; SPKI_LEN] {
        self.spki
    }

    pub fn spki(&self) -> &[u8] {
        &self.spki
    }

    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }

    /// The key at `path`, made there on first use. The boolean is true when
    /// this call made it.
    pub fn load_or_create(path: &Path) -> Result<(Self, bool)> {
        match check_private_file(path) {
            Ok(()) => return Ok((Self::read(path)?, false)),
            Err(KeyFileProblem::Missing) => {}
            Err(other) => bail!("{other}"),
        }
        let key = Self::generate()?;
        match key.store_new(path)? {
            true => Ok((key, true)),
            // Another process made the file between the check and the link.
            false => Ok((Self::read(path)?, false)),
        }
    }

    /// The key at `path`, which must exist and be private to this user.
    pub fn load(path: &Path) -> Result<Self> {
        check_private_file(path).map_err(|p| anyhow::anyhow!("{p}"))?;
        Self::read(path)
    }

    fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::from_pkcs8(&bytes).with_context(|| {
            format!(
                "{} is not a device key. Move it away to make a new device, \
                 which then needs new pairings",
                path.display()
            )
        })
    }

    /// Writes the key to a private temporary file and links it into place, so
    /// a reader never sees half a key and a second writer never replaces the
    /// first. False when the file already existed.
    fn store_new(&self, path: &Path) -> Result<bool> {
        let dir = path.parent().context("the key path has no directory")?;
        make_private_dir(dir)?;
        // Unique per call: threads of one process make keys at once too.
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let call = CALLS.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".device.key.{}.{call}", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&self.pkcs8)?;
            file.sync_all()
        })();
        let linked = written.and_then(|()| std::fs::hard_link(&tmp, path));
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e).with_context(|| format!("cannot create {}", path.display())),
        }
    }
}

fn make_private_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot restrict {}", dir.display()))
}

/// Why a private file is not usable.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyFileProblem {
    Missing,
    NotAFile(PathBuf),
    Mode(PathBuf, u32),
    Owner(PathBuf, u32),
    Unreadable(PathBuf, String),
}

impl fmt::Display for KeyFileProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyFileProblem::Missing => f.write_str("the device key does not exist"),
            KeyFileProblem::NotAFile(p) => write!(
                f,
                "{} is not a regular file; xcom does not follow a link to a key",
                p.display()
            ),
            KeyFileProblem::Mode(p, mode) => write!(
                f,
                "{} has mode {:04o}, so other users could read the device key. \
                 Fix: chmod 600 {}",
                p.display(),
                mode & 0o7777,
                p.display()
            ),
            KeyFileProblem::Owner(p, uid) => write!(
                f,
                "{} belongs to uid {uid}, not to you. Move it away to make a new device",
                p.display()
            ),
            KeyFileProblem::Unreadable(p, why) => {
                write!(f, "cannot inspect {}: {why}", p.display())
            }
        }
    }
}

/// A key file must be a regular file of this user that nobody else can use.
/// A link is refused: it could point a key read at a file another user owns.
pub fn check_private_file(path: &Path) -> std::result::Result<(), KeyFileProblem> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(KeyFileProblem::Missing),
        Err(e) => return Err(KeyFileProblem::Unreadable(path.into(), e.to_string())),
    };
    if !meta.file_type().is_file() {
        return Err(KeyFileProblem::NotAFile(path.into()));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(KeyFileProblem::Owner(path.into(), meta.uid()));
    }
    match meta.mode() & 0o077 {
        0 => Ok(()),
        _ => Err(KeyFileProblem::Mode(path.into(), meta.mode())),
    }
}

/// `device.key` in xcom's state directory.
pub fn key_path() -> Result<PathBuf> {
    Ok(crate::ssh::state_dir()?.join("device.key"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn an_id_round_trips_through_its_text() {
        let id = DeviceKey::generate().unwrap().id();
        let text = id.to_string();
        assert_eq!(text.len(), 56 + 7, "{text}");
        assert_eq!(text.parse::<DeviceId>().unwrap(), id);
        let lax = text.to_lowercase().replace('-', " ");
        assert_eq!(lax.parse::<DeviceId>().unwrap(), id);
    }

    #[test]
    fn a_mistyped_id_fails_its_check_character() {
        let text = DeviceKey::generate().unwrap().id().to_string();
        let mut chars: Vec<char> = text.chars().collect();
        chars[3] = if chars[3] == 'A' { 'B' } else { 'A' };
        let typo: String = chars.into_iter().collect();
        let err = typo.parse::<DeviceId>().unwrap_err().to_string();
        assert!(err.contains("check character"), "{err}");
        assert!("ABCD".parse::<DeviceId>().is_err());
    }

    #[test]
    fn the_id_is_the_sha256_of_the_44_byte_spki() {
        let key = DeviceKey::generate().unwrap();
        assert_eq!(key.spki().len(), SPKI_LEN);
        assert_eq!(key.id(), DeviceId::of_spki(key.spki()));
        let other = DeviceKey::generate().unwrap();
        assert_ne!(key.id(), other.id());
    }

    #[test]
    fn base32_matches_rfc_4648_vectors() {
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32(b"fooba"), "MZXW6YTB");
        assert_eq!(base32(b"f"), "MY");
    }

    fn scratch() -> crate::private_dir::PrivateDir {
        crate::private_dir::PrivateDir::create("device").unwrap()
    }

    #[test]
    fn a_key_is_made_once_with_mode_0600_in_a_private_directory() {
        let dir = scratch();
        let path = dir.path().join("state/xcom/device.key");
        let (first, created) = DeviceKey::load_or_create(&path).unwrap();
        assert!(created);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let (again, created) = DeviceKey::load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(first.id(), again.id());
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "no temporary file stays");
    }

    #[test]
    fn a_key_other_users_could_read_is_refused_with_the_fix() {
        let dir = scratch();
        let path = dir.path().join("device.key");
        DeviceKey::load_or_create(&path).unwrap();
        for mode in [0o640, 0o604, 0o644, 0o666] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = DeviceKey::load(&path).unwrap_err().to_string();
            assert!(err.contains("chmod 600"), "{mode:o}: {err}");
            assert!(DeviceKey::load_or_create(&path).is_err(), "{mode:o}");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(
            DeviceKey::load(&path).is_ok(),
            "read-only to the owner is private"
        );
    }

    #[test]
    fn a_link_in_place_of_the_key_is_refused() {
        let dir = scratch();
        let real = dir.path().join("real.key");
        DeviceKey::load_or_create(&real).unwrap();
        let link = dir.path().join("device.key");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            check_private_file(&link),
            Err(KeyFileProblem::NotAFile(_))
        ));
    }

    #[test]
    fn a_file_that_is_not_a_key_is_named_as_such() {
        let dir = scratch();
        let path = dir.path().join("device.key");
        std::fs::write(&path, b"hello").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = format!("{:#}", DeviceKey::load(&path).unwrap_err());
        assert!(err.contains("is not a device key"), "{err}");
    }

    #[test]
    fn two_first_uses_at_once_end_with_one_key() {
        let dir = scratch();
        let path = std::sync::Arc::new(dir.path().join("device.key"));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || DeviceKey::load_or_create(&path).unwrap().0.id())
            })
            .collect();
        let ids: BTreeSet<DeviceId> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
    }
}
