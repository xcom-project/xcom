//! Where each paired worker last passed the pinned handshake. Discovery tries
//! that address first. The file only orders the tries: nothing in it grants
//! trust, a stale or damaged file costs a few connection attempts, and only a
//! handshake that the pinned key signed ever writes to it.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::net::{IpAddr, Ipv6Addr};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::device::DeviceId;

/// Where a worker can be reached: a host name, an IPv4 or an IPv6 address
/// (without brackets), and a port. A name is resolved at each connection, so
/// a name whose address changes still works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spot {
    /// Earlier files held only IPv4 addresses, which serde writes as the same
    /// string, so they load unchanged.
    pub address: String,
    pub port: u16,
}

impl Spot {
    /// `HOST`, `HOST:PORT`, `IPV6`, or `[IPV6]:PORT`; `default_port` when no
    /// port is given.
    pub fn parse(text: &str, default_port: u16) -> Result<Spot> {
        let (address, port) = split_host_port(text.trim())?;
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .with_context(|| format!("'{p}' is not a port"))?,
            None => default_port,
        };
        check_address(address)?;
        Ok(Spot {
            address: address.to_string(),
            port,
        })
    }

    /// The address as `to_socket_addrs` takes it: an IPv6 address is bare.
    pub fn of_ip(ip: IpAddr, port: u16) -> Spot {
        Spot {
            address: ip.to_canonical().to_string(),
            port,
        }
    }
}

/// `[IPV6]:PORT` and `HOST:PORT` split at the port; a bare IPv6 address has
/// no port.
fn split_host_port(text: &str) -> Result<(&str, Option<&str>)> {
    if let Some(rest) = text.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .with_context(|| format!("'{text}' has no closing ']'"))?;
        return match after {
            "" => Ok((host, None)),
            _ => match after.strip_prefix(':') {
                Some(port) => Ok((host, Some(port))),
                None => bail!("'{text}': expected ':PORT' after ']'"),
            },
        };
    }
    if text.parse::<Ipv6Addr>().is_ok() {
        return Ok((text, None));
    }
    Ok(match text.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    })
}

/// A host name or an IP address. Nothing else reaches the resolver, a log
/// line or the trust store.
fn check_address(address: &str) -> Result<()> {
    if address.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && l.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    let name = address.strip_suffix('.').unwrap_or(address);
    match !name.is_empty() && name.len() <= 253 && name.split('.').all(label_ok) {
        true => Ok(()),
        false => bail!("'{address}' is not a host name or an IP address"),
    }
}

/// `HOST:PORT`, or `[IPV6]:PORT`: the form `parse` reads back.
impl fmt::Display for Spot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.address.contains(':') {
            true => write!(f, "[{}]:{}", self.address, self.port),
            false => write!(f, "{}:{}", self.address, self.port),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    workers: BTreeMap<String, Spot>,
}

impl Seen {
    pub fn spot(&self, id: &DeviceId) -> Option<Spot> {
        self.workers.get(&id.to_string()).cloned()
    }

    pub fn set(&mut self, id: &DeviceId, spot: Spot) {
        self.workers.insert(id.to_string(), spot);
    }

    pub fn unset(&mut self, id: &DeviceId) {
        self.workers.remove(&id.to_string());
    }
}

/// `seen` in xcom's state directory.
pub fn path() -> Result<PathBuf> {
    Ok(crate::ssh::state_dir()?.join("seen"))
}

/// The file at `path`. A missing, unreadable or damaged file is an empty one.
pub fn load(path: &Path) -> Seen {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Notes that `id` passed the pinned handshake at `spot`. Written through a
/// private temporary file and a rename, so a reader sees one whole file; two
/// runs at once may lose one note, which costs a few tries.
pub fn remember(path: &Path, id: &DeviceId, spot: Spot) -> Result<()> {
    let mut seen = load(path);
    if seen.spot(id).as_ref() == Some(&spot) {
        return Ok(());
    }
    seen.set(id, spot);
    write(path, &seen)
}

/// Drops the note for `id`, as when the address it names no longer answers
/// the pinned handshake.
pub fn forget(path: &Path, id: &DeviceId) -> Result<()> {
    let mut seen = load(path);
    if seen.spot(id).is_none() {
        return Ok(());
    }
    seen.unset(id);
    write(path, &seen)
}

fn write(path: &Path, seen: &Seen) -> Result<()> {
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let dir = path.parent().context("the path has no directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".seen.{}.{call}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(serde_json::to_string(seen)?.as_bytes())?;
        file.sync_all()
    })();
    let done = written.and_then(|()| std::fs::rename(&temp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done.with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_forgotten_address_is_gone() {
        use super::*;
        let dir = crate::private_dir::PrivateDir::create("seen-forget").unwrap();
        let path = dir.path().join("xcom/seen");
        let id = crate::device::DeviceKey::generate().unwrap().id();
        let spot = Spot {
            address: "10.0.0.5".into(),
            port: 7620,
        };
        remember(&path, &id, spot).unwrap();
        forget(&path, &id).unwrap();
        assert_eq!(load(&path).spot(&id), None);
        forget(&path, &id).unwrap();
    }

    use super::*;
    use crate::device::DeviceKey;

    #[test]
    fn a_noted_address_comes_back_and_a_damaged_file_is_empty() {
        let dir = crate::private_dir::PrivateDir::create("seen").unwrap();
        let path = dir.path().join("xcom/seen");
        let id = DeviceKey::generate().unwrap().id();
        let spot = Spot {
            address: "192.0.2.41".into(),
            port: 7620,
        };
        assert_eq!(load(&path).spot(&id), None);
        remember(&path, &id, spot.clone()).unwrap();
        assert_eq!(load(&path).spot(&id), Some(spot));
        let moved = Spot {
            address: "192.0.2.99".into(),
            port: 7620,
        };
        remember(&path, &id, moved.clone()).unwrap();
        assert_eq!(load(&path).spot(&id), Some(moved));
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path).spot(&id), None);
    }

    #[test]
    fn a_file_written_when_spots_were_ipv4_only_loads() {
        let dir = crate::private_dir::PrivateDir::create("seen-old").unwrap();
        let path = dir.path().join("seen");
        let id = DeviceKey::generate().unwrap().id();
        std::fs::write(
            &path,
            format!(r#"{{"workers":{{"{id}":{{"address":"192.0.2.10","port":7620}}}}}}"#),
        )
        .unwrap();
        let spot = load(&path).spot(&id).unwrap();
        assert_eq!((spot.address.as_str(), spot.port), ("192.0.2.10", 7620));
    }

    #[test]
    fn a_name_and_an_ipv6_address_are_remembered() {
        let dir = crate::private_dir::PrivateDir::create("seen-names").unwrap();
        let path = dir.path().join("seen");
        let (a, b) = (
            DeviceKey::generate().unwrap().id(),
            DeviceKey::generate().unwrap().id(),
        );
        let named = Spot::parse("lab-2.example.net:7621", 7620).unwrap();
        let v6 = Spot::parse("[2001:db8::7]:7620", 7620).unwrap();
        remember(&path, &a, named.clone()).unwrap();
        remember(&path, &b, v6.clone()).unwrap();
        assert_eq!(load(&path).spot(&a), Some(named));
        assert_eq!(load(&path).spot(&b), Some(v6));
    }

    #[test]
    fn a_spot_reads_every_form_and_writes_the_one_it_reads_back() {
        let cases = [
            ("lab-2", "lab-2", 7620),
            ("lab-2.example.net:7700", "lab-2.example.net", 7700),
            ("192.0.2.10", "192.0.2.10", 7620),
            ("192.0.2.10:9000", "192.0.2.10", 9000),
            ("::1", "::1", 7620),
            ("2001:db8::7", "2001:db8::7", 7620),
            ("[2001:db8::7]", "2001:db8::7", 7620),
            ("[::1]:9000", "::1", 9000),
        ];
        for (text, address, port) in cases {
            let spot = Spot::parse(text, 7620).unwrap();
            assert_eq!(
                (spot.address.as_str(), spot.port),
                (address, port),
                "{text}"
            );
            assert_eq!(Spot::parse(&spot.to_string(), 1).unwrap(), spot, "{text}");
        }
    }

    #[test]
    fn a_spot_that_is_not_a_host_and_a_port_is_refused() {
        for text in [
            "",
            ":7620",
            "lab-2:0",
            "lab-2:http",
            "lab-2:70000",
            "-oProxyCommand=x",
            "lab 2",
            "lab-2/7620",
            "[::1",
            "[::1]7620",
            "a..b",
            "lab\n2",
        ] {
            assert!(Spot::parse(text, 7620).is_err(), "{text:?} was taken");
        }
    }

    #[test]
    fn an_ipv4_address_mapped_into_ipv6_is_kept_as_ipv4() {
        let mapped: IpAddr = "::ffff:192.0.2.10".parse().unwrap();
        assert_eq!(Spot::of_ip(mapped, 7620).address, "192.0.2.10");
    }
}
