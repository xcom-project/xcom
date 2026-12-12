//! `xcom id`, `xcom trust` and `xcom serve`: the commands that manage this
//! machine's device and its pairings. Results go to stdout, in a table for
//! people or one JSON object for programs; notes and errors go to stderr.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::device::{self, DeviceId, DeviceKey};
use crate::mdns;
#[cfg(target_os = "linux")]
use crate::serve::{Server, ServerSettings};
#[cfg(target_os = "linux")]
use crate::tls::Identity;
use crate::trust::{self, Added, How, Made, Peer, Role, TrustStore};

pub(crate) fn own_key() -> Result<(DeviceKey, PathBuf)> {
    let path = device::key_path()?;
    let (key, created) = DeviceKey::load_or_create(&path)?;
    if created {
        eprintln!("xcom: made this machine's device key at {}", path.display());
    }
    Ok((key, path))
}

#[derive(Serialize)]
struct IdReport {
    device_id: String,
    key_file: PathBuf,
}

/// Prints this machine's device ID: the ID alone for people, so that
/// `xcom id | pbcopy` works, or a JSON object.
pub fn id(json: bool) -> Result<()> {
    let (key, path) = own_key()?;
    match json {
        true => println!(
            "{}",
            serde_json::to_string(&IdReport {
                device_id: key.id().to_string(),
                key_file: path
            })?
        ),
        false => println!("{}", key.id()),
    }
    Ok(())
}

pub struct TrustAdd {
    pub id: String,
    pub name: String,
    pub roles: Vec<Role>,
}

pub fn trust_add(add: TrustAdd) -> Result<()> {
    let id: DeviceId = add.id.parse().context("not a device ID")?;
    let peer = Peer {
        id,
        name: add.name,
        roles: add.roles.into_iter().collect::<BTreeSet<_>>(),
        made: Some(Made::now(How::Manual)),
    };
    let roles = role_text(&peer);
    let (name, short) = (peer.name.clone(), id.short());
    let path = trust::store_path()?;
    let outcome = TrustStore::update(&path, |store| store.add(peer))??;
    match outcome {
        Added::New => println!("paired {name} ({short}) as {roles}"),
        Added::Changed => println!("updated {name} ({short}): now {roles}"),
        Added::Unchanged => println!("{name} ({short}) was already paired as {roles}"),
    }
    Ok(())
}

pub fn trust_remove(target: &str) -> Result<()> {
    let path = trust::store_path()?;
    let removed = TrustStore::update(&path, |store| store.remove(target))?;
    match removed {
        Some(peer) => {
            println!(
                "removed {} ({}); a running `xcom serve` ends its sessions within a second",
                peer.name,
                peer.id.short()
            );
            Ok(())
        }
        None => {
            anyhow::bail!("no paired device is named or numbered '{target}'; see `xcom trust list`")
        }
    }
}

/// Replaces where the device named `target` can be reached without mDNS.
/// No addresses forgets them all. Every address is read before the store is
/// touched, so one bad address changes nothing.
pub fn trust_set(target: &str, addresses: &[String]) -> Result<()> {
    let spots = addresses
        .iter()
        .map(|text| crate::seen::Spot::parse(text, crate::tls::DEFAULT_PORT))
        .collect::<Result<Vec<_>>>()
        .context("an address is HOST, HOST:PORT or [IPV6]:PORT")?;
    if spots.len() > trust::MAX_ADDRESSES {
        anyhow::bail!(
            "{} addresses given; at most {} are kept, since each costs a try within the 8 s \
             a search gives one worker",
            spots.len(),
            trust::MAX_ADDRESSES
        );
    }
    let path = trust::store_path()?;
    let set = TrustStore::update(&path, |store| {
        let peer = store.set_addresses(target, spots)?;
        Some((store.addresses_of(&peer.id), peer))
    })?;
    let Some((kept, peer)) = set else {
        anyhow::bail!("no paired device is named or numbered '{target}'; see `xcom trust list`");
    };
    match kept.is_empty() {
        true => println!(
            "{} ({}): no declared address; found where it was last reached, or by mDNS",
            peer.name,
            peer.id.short()
        ),
        false => println!(
            "{} ({}): `--workers auto` tries it at {}, after the address it last reached it at",
            peer.name,
            peer.id.short(),
            address_text(&kept)
        ),
    }
    Ok(())
}

/// `HOST:PORT` joined by commas, or `-` for none.
fn address_text(spots: &[crate::seen::Spot]) -> String {
    match spots.is_empty() {
        true => "-".to_string(),
        false => spots
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(","),
    }
}

#[derive(Serialize)]
struct Listed<'a> {
    devices: Vec<DeviceRow<'a>>,
}

#[derive(Serialize)]
struct DeviceRow<'a> {
    name: &'a str,
    device_id: String,
    roles: Vec<&'static str>,
    /// How the entry was made (`code`, `token`, `ssh`, `manual`); absent for
    /// an entry made before xcom recorded it.
    via: Option<&'static str>,
    /// When, in seconds since the Unix epoch.
    at: Option<u64>,
    /// Where it can be reached without mDNS, as `HOST:PORT` or
    /// `[IPV6]:PORT`, in the order they are tried.
    addresses: Vec<String>,
}

fn role_text(peer: &Peer) -> String {
    let roles: Vec<&str> = peer.roles.iter().map(|r| r.label()).collect();
    roles.join("+")
}

pub fn trust_list(json: bool) -> Result<()> {
    let store = TrustStore::load(&trust::store_path()?)?;
    if json {
        let devices = store
            .peers()
            .iter()
            .map(|p| DeviceRow {
                name: &p.name,
                device_id: p.id.to_string(),
                roles: p.roles.iter().map(|r| r.label()).collect(),
                via: p.made.map(|m| m.how.label()),
                at: p.made.map(|m| m.at),
                addresses: store
                    .addresses_of(&p.id)
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            })
            .collect();
        println!("{}", serde_json::to_string(&Listed { devices })?);
        return Ok(());
    }
    if store.peers().is_empty() {
        eprintln!("no paired devices; pair one with: xcom trust add ID --name NAME --role worker");
        return Ok(());
    }
    println!("{}", table(&store));
    Ok(())
}

const TABLE_HEAD: [&str; 6] = [
    "NAME",
    "ROLES",
    "VIA",
    "WHEN (UTC)",
    "ADDRESSES",
    "DEVICE ID",
];

/// The devices as a table: name, roles, how and when each was made, the
/// declared addresses, and ID. An entry from before xcom recorded how it was
/// made, or with no declared address, shows `-`.
fn table(store: &TrustStore) -> String {
    let rows: Vec<[String; 6]> = store
        .peers()
        .iter()
        .map(|p| {
            let (via, when) = match p.made {
                Some(m) => (m.how.label().to_string(), utc(m.at)),
                None => ("-".to_string(), "-".to_string()),
            };
            let addresses = address_text(&store.addresses_of(&p.id));
            [
                p.name.clone(),
                role_text(p),
                via,
                when,
                addresses,
                p.id.to_string(),
            ]
        })
        .collect();
    let head = TABLE_HEAD.map(String::from);
    let width = |col: usize| {
        rows.iter()
            .chain(std::iter::once(&head))
            .map(|r| r[col].len())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..5).map(width).collect();
    std::iter::once(&head)
        .chain(rows.iter())
        .map(|r| {
            let cells: Vec<String> = (0..5)
                .map(|c| format!("{:<w$}", r[c], w = widths[c]))
                .collect();
            format!("{}  {}", cells.join("  "), r[5])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `2026-11-17 02:31` for seconds since the Unix epoch, in UTC. The civil
/// date comes from the days-since-epoch algorithm of H. Hinnant.
fn utc(at: u64) -> String {
    let days = (at / 86_400) as i64;
    let secs = at % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs / 3_600,
        secs % 3_600 / 60
    )
}

pub struct ServeArgs {
    pub listen: String,
    pub max_sessions: usize,
    pub json: bool,
    /// Announce this worker by mDNS. Skipped for a loopback address, which
    /// no other machine can reach.
    pub advertise: bool,
}

/// Where a machine that cannot run work still says it is here: listens and
/// announces by mDNS, and closes every connection unanswered. This is what
/// `xcom serve` is on a platform with no worker (macOS). It lets another
/// machine's `xcom discover` find this one by its device ID; it starts no
/// agent, so no run can be placed here.
pub fn announce_only(args: ServeArgs) -> Result<()> {
    let (key, _) = own_key()?;
    let listener = std::net::TcpListener::bind(&args.listen).with_context(|| {
        format!(
            "cannot listen on {}; give ADDR:PORT, such as 192.0.2.5:7620",
            args.listen
        )
    })?;
    let addr = listener.local_addr()?;
    match args.json {
        true => println!(
            "{}",
            serde_json::json!({"listening": addr.to_string(), "device_id": key.id().to_string()})
        ),
        false => eprintln!(
            "xcom serve: listening on {addr} as {}; this platform cannot run work, so it only \
             announces itself",
            key.id()
        ),
    }
    let _announced = announce(&args, key.id(), addr);
    for connection in listener.incoming() {
        drop(connection);
    }
    Ok(())
}

/// Listens until the process is killed.
#[cfg(target_os = "linux")]
pub fn serve(args: ServeArgs) -> Result<()> {
    let (key, _) = own_key()?;
    let identity = Identity::new(&key)?;
    let agent_exe = std::env::current_exe().context("cannot find xcom's own executable")?;
    let server = Server::bind(
        identity,
        ServerSettings {
            listen: args.listen.clone(),
            store: trust::store_path()?,
            agent_exe,
            sessions: crate::serve::default_sessions_dir()?,
            max_sessions: args.max_sessions,
            setup_timeout: crate::serve::DEFAULT_SETUP_TIMEOUT,
            refusal_window: crate::serve::DEFAULT_REFUSAL_WINDOW,
        },
    )?;
    let addr = server.local_addr()?;
    match args.json {
        true => println!(
            "{}",
            serde_json::json!({"listening": addr.to_string(), "device_id": key.id().to_string()})
        ),
        false => eprintln!("xcom serve: listening on {addr} as {}", key.id()),
    }
    if addr.ip().is_loopback() {
        eprintln!(
            "xcom serve: loopback only; other machines cannot reach it (use --listen ADDR:PORT)"
        );
    }
    let _announced = announce(&args, key.id(), addr);
    server.serve();
    Ok(())
}

/// Announces a running `xcom serve` by mDNS, unless it is loopback only or
/// the owner said not to. A network with no multicast still works by address,
/// so a failure here is a note.
fn announce(
    args: &ServeArgs,
    id: DeviceId,
    addr: std::net::SocketAddr,
) -> Option<mdns::Advertiser> {
    if !args.advertise || addr.ip().is_loopback() {
        return None;
    }
    let advert = mdns::Advert {
        mode: mdns::Mode::Serve,
        id,
        name: mdns::local_name(),
        port: addr.port(),
        role: None,
        address: (!addr.ip().is_unspecified()).then_some(addr.ip()),
    };
    match mdns::Advertiser::start(&mdns::Network::from_env(), &advert) {
        Ok(up) => {
            if !args.json {
                eprintln!(
                    "xcom serve: announced by mDNS as {} (--no-mdns stops this)",
                    advert.name
                );
            }
            Some(up)
        }
        Err(e) => {
            eprintln!("xcom serve: not announced by mDNS ({e:#}); homes need the address");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_reads_as_a_utc_date() {
        assert_eq!(utc(0), "1970-01-01 00:00");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00");
        assert_eq!(utc(1_763_346_660), "2025-11-17 02:31");
    }
}
