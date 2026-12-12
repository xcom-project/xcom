//! The trust store: the devices this machine has paired, each with a name and
//! the roles it may play. `trust` in the state directory holds one device per
//! line:
//!
//! ```text
//! xcom-trust 1
//! # ID  NAME  ROLES
//! K7QWXYZ-... builder worker
//! retired CH262ES-... old-laptop
//! ```
//!
//! A `retired` line records a device that was removed. It trusts nothing. It
//! lets `xcom serve` tell an attempt by a revoked device from noise.
//!
//! How and when an entry was made is a comment line after it:
//!
//! ```text
//! K7QWXYZ-... builder worker
//! #made K7QWXYZ-... token 1763346660
//! ```
//!
//! It is a comment so that an older xcom, which skips comments, still reads a
//! store that a newer one wrote. An entry with no such line was made before
//! xcom recorded it. A `#made` line that does not parse is ignored: it grants
//! nothing, so it is not a reason to refuse the store.
//!
//! Where a worker can be reached when mDNS does not find it (a VPN, a network
//! with no multicast) is a comment line too, one for each address, in the
//! order to try them. It follows the same rules as `#made`:
//!
//! ```text
//! #addr K7QWXYZ-... lab-2.example.net:7620
//! #addr K7QWXYZ-... [2001:db8::7]:7620
//! ```
//!
//! An address grants nothing: a connection to it is pinned to the device's
//! key, so a wrong or hostile address only fails the handshake.
//!
//! A store that cannot be read whole is refused whole. Skipping a bad line
//! would leave a different set of devices trusted than the file seems to say.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use rustix::fs::{flock, FlockOperation};

use crate::device::DeviceId;
use crate::seen::Spot;

const HEADER: &str = "xcom-trust 1";

/// The most addresses declared for one device. Each costs a try within the
/// discovery budget (see `discover::tries`), so a long list only crowds out
/// the remembered address and mDNS.
pub const MAX_ADDRESSES: usize = 8;

/// What a paired device may do for this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum Role {
    /// It may place work on this machine.
    Home,
    /// This machine may place work on it.
    Worker,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Home => "home",
            Role::Worker => "worker",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Role {
    type Err = String;
    fn from_str(text: &str) -> std::result::Result<Self, String> {
        match text {
            "home" => Ok(Role::Home),
            "worker" => Ok(Role::Worker),
            other => Err(format!("'{other}' is not a role; use home or worker")),
        }
    }
}

/// How an entry came to be in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// Six digits compared on both screens: `xcom pair`.
    Code,
    /// A join token: `xcom pair --token` and `xcom join`.
    Token,
    /// A join token delivered over ssh: `xcom pair --via-ssh`.
    Ssh,
    /// Typed in: `xcom trust add`.
    Manual,
}

impl How {
    pub fn label(self) -> &'static str {
        match self {
            How::Code => "code",
            How::Token => "token",
            How::Ssh => "ssh",
            How::Manual => "manual",
        }
    }
}

impl FromStr for How {
    type Err = String;
    fn from_str(text: &str) -> std::result::Result<Self, String> {
        match text {
            "code" => Ok(How::Code),
            "token" => Ok(How::Token),
            "ssh" => Ok(How::Ssh),
            "manual" => Ok(How::Manual),
            other => Err(format!("'{other}' is not a way to pair")),
        }
    }
}

/// How an entry was made, and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Made {
    pub how: How,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

impl Made {
    /// Made by `how`, now.
    pub fn now(how: How) -> Self {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Made { how, at }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub id: DeviceId,
    pub name: String,
    pub roles: BTreeSet<Role>,
    /// None for an entry made before xcom recorded it.
    pub made: Option<Made>,
}

impl Peer {
    pub fn can(&self, role: Role) -> bool {
        self.roles.contains(&role)
    }

    fn line(&self) -> String {
        let roles: Vec<&str> = self.roles.iter().map(|r| r.label()).collect();
        format!("{} {} {}", self.id, self.name, roles.join(","))
    }

    fn made_line(&self) -> Option<String> {
        let made = self.made?;
        Some(format!(
            "#made {} {} {}",
            self.id,
            made.how.label(),
            made.at
        ))
    }

    /// Whether the two entries name one device, name and roles, whatever
    /// way each was made.
    fn same_entry(&self, other: &Peer) -> bool {
        (&self.id, &self.name, &self.roles) == (&other.id, &other.name, &other.roles)
    }
}

/// Why a store is refused.
#[derive(Debug, PartialEq, Eq)]
pub enum StoreError {
    /// Line numbers count from 1.
    Malformed {
        line: usize,
        why: String,
    },
    Unsafe(String),
    Name(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Malformed { line, why } => write!(
                f,
                "line {line} of the trust store is not valid: {why}. Nobody is trusted until it \
                 is fixed; restore the file or remove the line"
            ),
            StoreError::Unsafe(why) => write!(f, "{why}"),
            StoreError::Name(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for StoreError {}

fn malformed(line: usize, why: impl Into<String>) -> StoreError {
    StoreError::Malformed {
        line,
        why: why.into(),
    }
}

/// A name that stays one word in the file, in a log line and in a shell.
pub fn check_name(name: &str) -> std::result::Result<(), StoreError> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    match ok {
        true => Ok(()),
        false => Err(StoreError::Name(format!(
            "'{name}' is not a device name; use 1 to 64 letters, digits, '-', '_' or '.'"
        ))),
    }
}

/// A device that was paired once and removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retired {
    pub id: DeviceId,
    pub name: String,
}

/// The most retired devices a store keeps; the oldest go first.
const MAX_RETIRED: usize = 64;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TrustStore {
    peers: Vec<Peer>,
    retired: Vec<Retired>,
    /// Declared addresses, in the order to try them, of devices in `peers`.
    addresses: Vec<(DeviceId, Spot)>,
}

/// What `add` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New,
    Changed,
    Unchanged,
}

impl TrustStore {
    pub fn peers(&self) -> &[Peer] {
        &self.peers
    }

    pub fn find(&self, id: &DeviceId) -> Option<&Peer> {
        self.peers.iter().find(|p| &p.id == id)
    }

    /// Where the owner said `id` can be reached, in the order to try them.
    pub fn addresses_of(&self, id: &DeviceId) -> Vec<Spot> {
        self.addresses
            .iter()
            .filter(|(d, _)| d == id)
            .map(|(_, spot)| spot.clone())
            .collect()
    }

    /// Replaces the declared addresses of the device with this name or ID,
    /// and gives the device; none if no paired device has that name or ID.
    /// A repeat is kept once, and the list is cut at `MAX_ADDRESSES`.
    pub fn set_addresses(&mut self, name_or_id: &str, spots: Vec<Spot>) -> Option<Peer> {
        let peer = self.find_by_name_or_id(name_or_id)?.clone();
        let mut kept: Vec<Spot> = Vec::new();
        for spot in spots {
            if !kept.contains(&spot) {
                kept.push(spot);
            }
        }
        self.put_addresses(&peer.id, kept);
        Some(peer)
    }

    /// Adds `spot` first to the declared addresses of `id`, as the one a
    /// person gave most recently. The oldest goes past `MAX_ADDRESSES`. A
    /// device that is not paired gets nothing.
    pub fn declare(&mut self, id: &DeviceId, spot: Spot) {
        if self.find(id).is_none() {
            return;
        }
        let mut spots = self.addresses_of(id);
        spots.retain(|s| *s != spot);
        spots.insert(0, spot);
        self.put_addresses(id, spots);
    }

    fn put_addresses(&mut self, id: &DeviceId, spots: Vec<Spot>) {
        self.addresses.retain(|(d, _)| d != id);
        let kept = spots.into_iter().take(MAX_ADDRESSES);
        self.addresses.extend(kept.map(|spot| (*id, spot)));
    }

    fn find_by_name_or_id(&self, name_or_id: &str) -> Option<&Peer> {
        let id = name_or_id.parse::<DeviceId>().ok();
        self.peers
            .iter()
            .find(|p| p.name == name_or_id || Some(p.id) == id)
    }

    /// The record of a device that was removed and not paired again.
    pub fn find_retired(&self, id: &DeviceId) -> Option<&Retired> {
        self.retired.iter().find(|r| &r.id == id)
    }

    pub fn parse(text: &str) -> std::result::Result<Self, StoreError> {
        let mut lines = text.lines().enumerate().map(|(n, l)| (n + 1, l.trim()));
        let first = lines.find(|(_, l)| !l.is_empty() && !l.starts_with('#'));
        match first {
            None => return Ok(TrustStore::default()),
            Some((_, l)) if l == HEADER => {}
            Some((n, l)) => {
                return Err(malformed(
                    n,
                    format!("expected '{HEADER}' first, found '{l}'"),
                ))
            }
        }
        let mut store = TrustStore::default();
        let mut made: Vec<(DeviceId, Made)> = Vec::new();
        let mut addresses: Vec<(DeviceId, Spot)> = Vec::new();
        for (n, line) in lines {
            if let Some(rest) = line.strip_prefix("#made ") {
                made.extend(parse_made(rest));
                continue;
            }
            if let Some(rest) = line.strip_prefix("#addr ") {
                addresses.extend(parse_address(rest));
                continue;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix("retired ") {
                store.retired.push(parse_retired(n, rest)?);
                continue;
            }
            let peer = parse_peer(n, line)?;
            if store.peers.iter().any(|p| p.id == peer.id) {
                return Err(malformed(
                    n,
                    format!("device {} appears twice", peer.id.short()),
                ));
            }
            if store.peers.iter().any(|p| p.name == peer.name) {
                return Err(malformed(
                    n,
                    format!("the name '{}' appears twice", peer.name),
                ));
            }
            store.peers.push(peer);
        }
        store.attach(made, addresses);
        Ok(store)
    }

    /// Joins the comment lines to the entries they name. A line for a device
    /// that is not in the store is dropped.
    fn attach(&mut self, made: Vec<(DeviceId, Made)>, addresses: Vec<(DeviceId, Spot)>) {
        for (id, made) in made {
            if let Some(peer) = self.peers.iter_mut().find(|p| p.id == id) {
                peer.made = Some(made);
            }
        }
        for (id, spot) in addresses {
            let listed = self.addresses_of(&id);
            let fits = listed.len() < MAX_ADDRESSES && !listed.contains(&spot);
            if self.find(&id).is_some() && fits {
                self.addresses.push((id, spot));
            }
        }
    }

    pub fn render(&self) -> String {
        let mut out = format!("{HEADER}\n# ID NAME ROLES\n");
        for peer in &self.peers {
            out.push_str(&peer.line());
            out.push('\n');
            if let Some(line) = peer.made_line() {
                out.push_str(&line);
                out.push('\n');
            }
            for spot in self.addresses_of(&peer.id) {
                out.push_str(&format!("#addr {} {spot}\n", peer.id));
            }
        }
        for gone in &self.retired {
            out.push_str(&format!("retired {} {}\n", gone.id, gone.name));
        }
        out
    }

    /// The store at `path`. A missing file is an empty store. A file that
    /// another user could have written, or that does not parse, is an error.
    pub fn load(path: &Path) -> Result<Self> {
        let Some(mut file) = open_store(path)? else {
            return Ok(Self::default());
        };
        let mut text = String::new();
        std::io::Read::read_to_string(&mut file, &mut text)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("trust store {}", path.display()))
    }

    pub fn add(&mut self, peer: Peer) -> std::result::Result<Added, StoreError> {
        check_name(&peer.name)?;
        if let Some(other) = self
            .peers
            .iter()
            .find(|p| p.name == peer.name && p.id != peer.id)
        {
            return Err(StoreError::Name(format!(
                "the name '{}' already belongs to device {}; pick another name or remove that device",
                peer.name,
                other.id.short()
            )));
        }
        self.retired.retain(|r| r.id != peer.id);
        match self.peers.iter_mut().find(|p| p.id == peer.id) {
            // The same entry made again keeps how it was first made; an
            // entry from before xcom recorded it learns how it was made now.
            Some(existing) if existing.same_entry(&peer) => {
                existing.made = existing.made.or(peer.made);
                Ok(Added::Unchanged)
            }
            Some(existing) => {
                let made = peer.made.or(existing.made);
                *existing = Peer { made, ..peer };
                Ok(Added::Changed)
            }
            None => {
                self.peers.push(peer);
                Ok(Added::New)
            }
        }
    }

    /// Removes the device with this name or this ID, and remembers it as
    /// retired.
    pub fn remove(&mut self, name_or_id: &str) -> Option<Peer> {
        let id = name_or_id.parse::<DeviceId>().ok();
        let at = self
            .peers
            .iter()
            .position(|p| p.name == name_or_id || Some(p.id) == id)?;
        let peer = self.peers.remove(at);
        self.addresses.retain(|(d, _)| *d != peer.id);
        self.retired.retain(|r| r.id != peer.id);
        self.retired.push(Retired {
            id: peer.id,
            name: peer.name.clone(),
        });
        if self.retired.len() > MAX_RETIRED {
            self.retired.remove(0);
        }
        Some(peer)
    }

    /// Writes through a private temporary file and a rename, so a reader sees
    /// the old store or the new one.
    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("the trust path has no directory")?;
        make_state_dir(dir)?;
        let tmp = dir.join(format!(".trust.{}", std::process::id()));
        let written = create_private_file(&tmp).and_then(|mut file| {
            file.write_all(self.render().as_bytes())?;
            file.sync_all()
        });
        let done = written.and_then(|()| std::fs::rename(&tmp, path));
        if done.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        done.with_context(|| format!("cannot write {}", path.display()))
    }

    /// Loads the store, applies `change` and saves it, holding a lock so two
    /// `xcom trust` commands do not lose each other's change.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut TrustStore) -> T) -> Result<T> {
        let dir = path.parent().context("the trust path has no directory")?;
        make_state_dir(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join("trust.lock"))
            .context("cannot open the trust lock")?;
        flock(&lock, FlockOperation::LockExclusive).context("cannot lock the trust store")?;
        let mut store = Self::load(path)?;
        let before = store.clone();
        let out = change(&mut store);
        if store != before {
            store.save(path)?;
        }
        Ok(out)
    }
}

fn parse_retired(line: usize, text: &str) -> std::result::Result<Retired, StoreError> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [id, name] = words[..] else {
        return Err(malformed(line, "expected retired ID NAME"));
    };
    let id = id
        .parse::<DeviceId>()
        .map_err(|e| malformed(line, e.to_string()))?;
    check_name(name).map_err(|e| malformed(line, e.to_string()))?;
    Ok(Retired {
        id,
        name: name.to_string(),
    })
}

/// `ID HOW SECONDS`, or nothing for a line that does not read.
fn parse_made(text: &str) -> Option<(DeviceId, Made)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [id, how, at] = words[..] else {
        return None;
    };
    let made = Made {
        how: how.parse().ok()?,
        at: at.parse().ok()?,
    };
    Some((id.parse().ok()?, made))
}

/// `ID HOST:PORT`, or nothing for a line that does not read.
fn parse_address(text: &str) -> Option<(DeviceId, Spot)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [id, spot] = words[..] else {
        return None;
    };
    let spot = Spot::parse(spot, crate::tls::DEFAULT_PORT).ok()?;
    Some((id.parse().ok()?, spot))
}

fn parse_peer(line: usize, text: &str) -> std::result::Result<Peer, StoreError> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let [id, name, roles] = words[..] else {
        return Err(malformed(line, "expected ID NAME ROLES"));
    };
    let id = id
        .parse::<DeviceId>()
        .map_err(|e| malformed(line, e.to_string()))?;
    check_name(name).map_err(|e| malformed(line, e.to_string()))?;
    let mut set = BTreeSet::new();
    for role in roles.split(',') {
        set.insert(role.parse::<Role>().map_err(|e| malformed(line, e))?);
    }
    Ok(Peer {
        id,
        name: name.to_string(),
        roles: set,
        made: None,
    })
}

/// `trust` in xcom's state directory.
pub fn store_path() -> Result<PathBuf> {
    Ok(crate::ssh::state_dir()?.join("trust"))
}

/// Opens the store without following a link and judges the open
/// descriptor, not the path, so the file cannot change between the check
/// and the read. `None` when there is no store. `O_NONBLOCK` keeps a FIFO in
/// its place from blocking the open; it is then refused as not a file.
fn open_store(path: &Path) -> Result<Option<File>> {
    if let Some(dir) = path.parent().filter(|dir| dir.is_dir()) {
        check_state_dir(dir)?;
    }
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            let link = format!(
                "{} is a link, but the trust store must be a regular file of yours that \
                 only you can write. Nobody is trusted until it is. Fix: replace the link \
                 with the file it points to",
                path.display()
            );
            return Err(StoreError::Unsafe(link).into());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let meta = file
        .metadata()
        .with_context(|| format!("cannot inspect {}", path.display()))?;
    let me = rustix::process::geteuid().as_raw();
    if !meta.file_type().is_file() || meta.uid() != me || meta.mode() & 0o022 != 0 {
        return Err(StoreError::Unsafe(format!(
            "{} is not a regular file of yours that only you can write (mode {:04o}). \
             Nobody is trusted until it is. Fix: chmod 600 {}",
            path.display(),
            meta.mode() & 0o7777,
            path.display()
        ))
        .into());
    }
    Ok(Some(file))
}

/// Makes the state directory private to this user, as `device.rs` does for
/// the key's, and refuses one that is not.
fn make_state_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    check_state_dir(dir)
}

/// A directory another user owns, or can write, lets that user replace the
/// store. A link to a directory is followed: the user may have made it.
fn check_state_dir(dir: &Path) -> Result<()> {
    let meta =
        std::fs::metadata(dir).with_context(|| format!("cannot inspect {}", dir.display()))?;
    let me = rustix::process::geteuid().as_raw();
    let found = Found {
        owner: meta.uid(),
        mode: meta.mode(),
    };
    match found.fault(dir, me) {
        Some(fault) => Err(StoreError::Unsafe(fault).into()),
        None => Ok(()),
    }
}

/// Who owns a directory, and its mode.
struct Found {
    owner: u32,
    mode: u32,
}

impl Found {
    /// What is wrong with `dir` for the user `me`, and the fix.
    fn fault(&self, dir: &Path, me: u32) -> Option<String> {
        let dir = dir.display();
        if self.owner != me {
            return Some(format!(
                "{dir} belongs to uid {}, not to you, so its owner could replace the trust \
                 store. Nobody is trusted until it is fixed. Fix: set XCOM_STATE_DIR to a \
                 directory of your own",
                self.owner
            ));
        }
        (self.mode & 0o022 != 0).then(|| {
            format!(
                "{dir} has mode {:04o}, so other users could replace the trust store. Nobody \
                 is trusted until it is fixed. Fix: chmod go-w {dir}",
                self.mode & 0o7777
            )
        })
    }
}

/// A new private file. A name already taken, by a leftover of a crashed
/// run or by a link someone planted, is removed once and made again;
/// `O_EXCL` never writes through it.
fn create_private_file(path: &Path) -> std::io::Result<File> {
    let create = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    };
    match create() {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            create()
        }
        made => made,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceKey;

    fn peer(name: &str, roles: &[Role]) -> Peer {
        Peer {
            id: DeviceKey::generate().unwrap().id(),
            name: name.into(),
            roles: roles.iter().copied().collect(),
            made: None,
        }
    }

    #[test]
    fn a_store_round_trips() {
        let mut store = TrustStore::default();
        store.add(peer("worker", &[Role::Worker])).unwrap();
        store.add(peer("mac", &[Role::Home, Role::Worker])).unwrap();
        assert_eq!(TrustStore::parse(&store.render()).unwrap(), store);
    }

    #[test]
    fn adding_twice_is_safe_and_a_name_cannot_be_taken_over() {
        let mut store = TrustStore::default();
        let wrk = peer("worker", &[Role::Worker]);
        assert_eq!(store.add(wrk.clone()), Ok(Added::New));
        assert_eq!(store.add(wrk.clone()), Ok(Added::Unchanged));
        let more = Peer {
            roles: [Role::Home, Role::Worker].into(),
            ..wrk.clone()
        };
        assert_eq!(store.add(more), Ok(Added::Changed));
        assert!(store.add(peer("worker", &[Role::Worker])).is_err());
    }

    #[test]
    fn a_damaged_store_is_refused_whole() {
        let good = peer("worker", &[Role::Worker]).line();
        for (text, want) in [
            (format!("{HEADER}\n{good}\nnot a line\n"), "line 3"),
            (format!("{HEADER}\n{good} extra\n"), "line 2"),
            (
                format!("{HEADER}\n{}\n", good.replace("worker", "root")),
                "not a role",
            ),
            (format!("{HEADER}\n{good}\n{good}\n"), "twice"),
            (format!("{good}\n"), "expected 'xcom-trust 1'"),
            (
                format!("{HEADER}\n{}\n", good.replace("worker", "ze ro")),
                "line 2",
            ),
        ] {
            let err = TrustStore::parse(&text).unwrap_err().to_string();
            assert!(err.contains(want), "{want} in {err}");
        }
    }

    #[test]
    fn a_removed_device_is_remembered_as_retired_until_it_is_paired_again() {
        let mut store = TrustStore::default();
        let wrk = peer("worker", &[Role::Worker]);
        store.add(wrk.clone()).unwrap();
        assert!(store.find_retired(&wrk.id).is_none());
        store.remove("worker").unwrap();
        assert!(store.find(&wrk.id).is_none());
        assert_eq!(store.find_retired(&wrk.id).unwrap().name, "worker");
        let reparsed = TrustStore::parse(&store.render()).unwrap();
        assert_eq!(reparsed, store, "retired survives the file");
        store.add(wrk.clone()).unwrap();
        assert!(store.find_retired(&wrk.id).is_none());
    }

    #[test]
    fn the_retired_list_is_bounded() {
        let mut store = TrustStore::default();
        let first = peer("first", &[Role::Home]);
        store.add(first.clone()).unwrap();
        store.remove("first").unwrap();
        for n in 0..MAX_RETIRED {
            store.add(peer(&format!("d{n}"), &[Role::Home])).unwrap();
            store.remove(&format!("d{n}")).unwrap();
        }
        assert!(store.find_retired(&first.id).is_none(), "the oldest went");
        assert_eq!(store.retired.len(), MAX_RETIRED);
    }

    #[test]
    fn removal_takes_a_name_or_an_id() {
        let mut store = TrustStore::default();
        let wrk = peer("worker", &[Role::Worker]);
        let mac = peer("mac", &[Role::Home]);
        store.add(wrk.clone()).unwrap();
        store.add(mac.clone()).unwrap();
        assert_eq!(store.remove("worker"), Some(wrk));
        assert_eq!(store.remove(&mac.id.to_string()), Some(mac));
        assert_eq!(store.remove("worker"), None);
    }

    #[test]
    fn a_store_from_before_made_lines_still_loads_and_is_written_back_unchanged() {
        let old = "xcom-trust 1\n# ID NAME ROLES\n";
        let mut store = TrustStore::default();
        let wrk = peer("worker", &[Role::Worker]);
        store.add(wrk.clone()).unwrap();
        store.add(peer("mac", &[Role::Home])).unwrap();
        let text = store.render();
        assert!(!text.contains("#made"), "no entry has a record: {text}");
        let loaded = TrustStore::parse(&text).unwrap();
        assert_eq!(loaded.find(&wrk.id).unwrap().made, None);
        assert_eq!(loaded.render(), text, "a load and a save change nothing");
        assert!(TrustStore::parse(old).unwrap().peers().is_empty());
    }

    #[test]
    fn how_and_when_an_entry_was_made_survives_the_file() {
        let mut store = TrustStore::default();
        let mut wrk = peer("worker", &[Role::Worker]);
        wrk.made = Some(Made {
            how: How::Token,
            at: 1_763_346_660,
        });
        store.add(wrk.clone()).unwrap();
        store.add(peer("mac", &[Role::Home])).unwrap();
        let text = store.render();
        assert!(
            text.contains(&format!("#made {} token 1763346660", wrk.id)),
            "{text}"
        );
        assert_eq!(TrustStore::parse(&text).unwrap(), store);
    }

    #[test]
    fn a_made_line_that_does_not_read_is_a_comment_and_grants_nothing() {
        let wrk = peer("worker", &[Role::Worker]);
        for junk in [
            "#made".to_string(),
            format!("#made {} teleport 5", wrk.id),
            format!("#made {} token soon", wrk.id),
            "#made not-an-id token 5".to_string(),
            format!("#made {} token 5 extra", wrk.id),
        ] {
            let text = format!("{HEADER}\n{}\n{junk}\n", wrk.line());
            let loaded = TrustStore::parse(&text).unwrap();
            assert_eq!(loaded.find(&wrk.id).unwrap().made, None, "{junk}");
        }
        let stranger = peer("other", &[Role::Home]);
        let text = format!("{HEADER}\n{}\n#made {} ssh 5\n", wrk.line(), stranger.id);
        assert_eq!(TrustStore::parse(&text).unwrap().peers().len(), 1);
    }

    #[test]
    fn making_an_entry_again_keeps_how_it_was_first_made_and_fills_a_missing_record() {
        let mut store = TrustStore::default();
        let mut wrk = peer("worker", &[Role::Worker]);
        store.add(wrk.clone()).unwrap();
        wrk.made = Some(Made {
            how: How::Code,
            at: 10,
        });
        assert_eq!(store.add(wrk.clone()), Ok(Added::Unchanged));
        assert_eq!(store.find(&wrk.id).unwrap().made, wrk.made);
        let mut later = wrk.clone();
        later.made = Some(Made {
            how: How::Token,
            at: 99,
        });
        assert_eq!(store.add(later.clone()), Ok(Added::Unchanged));
        assert_eq!(
            store.find(&wrk.id).unwrap().made,
            wrk.made,
            "the first way stays"
        );
        later.roles = [Role::Home, Role::Worker].into();
        assert_eq!(store.add(later.clone()), Ok(Added::Changed));
        assert_eq!(
            store.find(&wrk.id).unwrap().made,
            later.made,
            "a new role is a new event"
        );
    }
}

#[cfg(test)]
mod address_tests {
    use super::*;
    use crate::device::DeviceKey;

    fn worker(name: &str) -> Peer {
        Peer {
            id: DeviceKey::generate().unwrap().id(),
            name: name.into(),
            roles: [Role::Worker].into(),
            made: None,
        }
    }

    fn spot(text: &str) -> Spot {
        Spot::parse(text, 7620).unwrap()
    }

    #[test]
    fn declared_addresses_round_trip_in_order_and_an_older_reader_skips_them() {
        let mut store = TrustStore::default();
        let lab = worker("lab-2");
        store.add(lab.clone()).unwrap();
        let spots = vec![spot("lab-2.example.net"), spot("[2001:db8::7]:7700")];
        assert!(store.set_addresses("lab-2", spots.clone()).is_some());
        let text = store.render();
        assert!(text.contains("#addr "), "{text}");
        let back = TrustStore::parse(&text).unwrap();
        assert_eq!(back, store);
        assert_eq!(back.addresses_of(&lab.id), spots);
        // An xcom from before addresses skips every comment line: what it
        // trusts is the store without them.
        let older: String = text
            .lines()
            .filter(|l| !l.starts_with("#addr "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(
            TrustStore::parse(&older).unwrap().peers(),
            back.peers(),
            "the addresses changed who is trusted"
        );
    }

    #[test]
    fn a_damaged_or_foreign_address_line_is_ignored_and_refuses_nothing() {
        let lab = worker("lab-2");
        let other = DeviceKey::generate().unwrap().id();
        let text = format!(
            "{HEADER}\n{}\n#addr {} lab 2\n#addr {}\n#addr {other} 192.0.2.9:7620\n#addr {} 192.0.2.10\n",
            lab.line(),
            lab.id,
            lab.id,
            lab.id
        );
        let store = TrustStore::parse(&text).unwrap();
        assert_eq!(store.addresses_of(&lab.id), vec![spot("192.0.2.10:7620")]);
        assert!(store.addresses_of(&other).is_empty());
    }

    #[test]
    fn removing_a_device_drops_its_addresses_and_pairing_again_keeps_them() {
        let mut store = TrustStore::default();
        let lab = worker("lab-2");
        store.add(lab.clone()).unwrap();
        store.declare(&lab.id, spot("192.0.2.10"));
        let more = Peer {
            roles: [Role::Home, Role::Worker].into(),
            ..lab.clone()
        };
        store.add(more).unwrap();
        assert_eq!(store.addresses_of(&lab.id), vec![spot("192.0.2.10")]);
        store.remove("lab-2");
        assert!(store.addresses_of(&lab.id).is_empty());
        assert!(!store.render().contains("#addr"));
        store.add(lab.clone()).unwrap();
        assert!(store.addresses_of(&lab.id).is_empty());
    }

    #[test]
    fn the_last_declared_comes_first_a_repeat_is_kept_once_and_the_list_is_capped() {
        let mut store = TrustStore::default();
        let lab = worker("lab-2");
        store.add(lab.clone()).unwrap();
        for n in 1..=12 {
            store.declare(&lab.id, spot(&format!("192.0.2.{n}")));
        }
        store.declare(&lab.id, spot("192.0.2.11"));
        let listed = store.addresses_of(&lab.id);
        assert_eq!(listed.len(), MAX_ADDRESSES);
        assert_eq!(listed[0], spot("192.0.2.11"));
        assert_eq!(listed[1], spot("192.0.2.12"));
        assert_eq!(
            listed.iter().filter(|s| **s == spot("192.0.2.11")).count(),
            1
        );
        let unknown = DeviceKey::generate().unwrap().id();
        store.declare(&unknown, spot("192.0.2.99"));
        assert!(store.addresses_of(&unknown).is_empty());
        assert!(store.set_addresses("nobody", vec![]).is_none());
        assert!(store.set_addresses("lab-2", vec![]).is_some());
        assert!(store.addresses_of(&lab.id).is_empty());
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;
    use crate::device::DeviceKey;
    use crate::private_dir::PrivateDir;
    use std::os::unix::fs::PermissionsExt;

    fn worker() -> Peer {
        Peer {
            id: DeviceKey::generate().unwrap().id(),
            name: "worker".into(),
            roles: [Role::Worker].into(),
            made: None,
        }
    }

    fn store_with_a_worker() -> TrustStore {
        let mut store = TrustStore::default();
        store.add(worker()).unwrap();
        store
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn a_store_is_saved_privately_and_read_back() {
        let dir = PrivateDir::create("trust").unwrap();
        let path = dir.path().join("state/xcom/trust");
        let store = store_with_a_worker();
        store.save(&path).unwrap();
        assert_eq!(TrustStore::load(&path).unwrap(), store);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file stays");
    }

    #[test]
    fn a_state_directory_others_can_write_is_refused_with_the_fix() {
        let dir = PrivateDir::create("trust").unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = store_with_a_worker()
            .save(&state.join("trust"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("chmod go-w"), "{err:#}");
        assert!(!state.join("trust").exists(), "nothing was written");
    }

    #[test]
    fn a_link_where_the_temporary_file_goes_is_not_written_through() {
        let dir = PrivateDir::create("trust").unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let planted = state.join(format!(".trust.{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        store_with_a_worker().save(&state.join("trust")).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(TrustStore::load(&state.join("trust")).is_ok());
    }

    #[test]
    fn a_state_directory_another_user_owns_is_refused_with_the_fix() {
        let fault = |owner, mode| Found { owner, mode }.fault(Path::new("/s"), 1000);
        let foreign = fault(0, 0o40755).unwrap();
        assert!(foreign.contains("XCOM_STATE_DIR"), "{foreign}");
        let open = fault(1000, 0o40770).unwrap();
        assert!(open.contains("chmod go-w /s"), "{open}");
        assert_eq!(fault(1000, 0o40700), None);
        assert_eq!(fault(1000, 0o40755), None);
    }

    #[test]
    fn a_link_in_place_of_the_store_is_refused() {
        let dir = PrivateDir::create("trust").unwrap();
        let real = dir.path().join("real");
        store_with_a_worker().save(&real).unwrap();
        let link = dir.path().join("trust");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = format!("{:#}", TrustStore::load(&link).unwrap_err());
        assert!(err.contains("Nobody is trusted"), "{err}");
    }
}
