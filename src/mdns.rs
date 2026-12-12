//! mDNS and DNS-SD ([RFC 6762], [RFC 6763]): how a machine says "I serve" or
//! "I am in a pairing window", and how another finds it. Discovery is a hint.
//! Anyone on the LAN can forge any record here, so nothing found here grants
//! trust: the TLS check against the trust store decides, and a pairing is
//! decided by a person comparing a code.
//!
//! The service type is `_xcom._tcp`. The SRV record gives the port. The TXT
//! record holds exactly these keys, and nothing else:
//!
//! | Key | Value |
//! |---|---|
//! | `v` | the frame protocol version (`5`) |
//! | `id` | the full device ID |
//! | `name` | a short name: the host name, as `check_name` accepts it |
//! | `mode` | `serve` (a running `xcom serve`) or `pair` (a pairing window) |
//! | `arch` | the CPU architecture, as `std::env::consts::ARCH` says it |
//! | `role` | in a pairing window only: the role the machine will play |
//!
//! No path, no user name and no key (only the hash of it) is advertised.
//!
//! [RFC 6762]: https://www.rfc-editor.org/rfc/rfc6762
//! [RFC 6763]: https://www.rfc-editor.org/rfc/rfc6763

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use mdns_sd::{IfKind, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::device::DeviceId;
use crate::protocol::PROTOCOL_VERSION;
use crate::trust::{check_name, Role};

pub const SERVICE: &str = "_xcom._tcp.local.";

/// The TXT keys, in one place so the test that checks what is advertised and
/// the code that advertises it cannot drift apart.
pub const TXT_KEYS: [&str; 6] = ["v", "id", "name", "mode", "arch", "role"];

/// A port below this is not a port `xcom serve` or a pairing window would
/// choose; a record naming one is a forged pointer at some other service.
const MIN_PORT: u16 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Serve,
    Pair,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Serve => "serve",
            Mode::Pair => "pair",
        }
    }

    fn parse(text: &str) -> Option<Mode> {
        match text {
            "serve" => Some(Mode::Serve),
            "pair" => Some(Mode::Pair),
            _ => None,
        }
    }
}

/// Where mDNS runs. A test uses its own port, so it never meets the system's
/// responder on 5353.
#[derive(Debug, Clone)]
pub struct Network {
    pub port: u16,
    /// Loopback only, for tests: every announcement goes out on loopback,
    /// whatever address it claims, and a record that says 127.0.0.1 is
    /// believed. Off in production, where a record that says 127.0.0.1 is
    /// never a worker on another machine.
    pub loopback: bool,
}

/// The environment variable that moves xcom's mDNS to a private UDP port and
/// onto loopback, so a test never meets the system's responder on 5353.
pub const TEST_PORT_VAR: &str = "XCOM_MDNS_TEST_PORT";

impl Network {
    /// The network commands use: standard mDNS, unless a test set
    /// `XCOM_MDNS_TEST_PORT`.
    pub fn from_env() -> Self {
        match std::env::var(TEST_PORT_VAR)
            .ok()
            .and_then(|p| p.parse().ok())
        {
            Some(port) => Network {
                port,
                loopback: true,
            },
            None => Network::standard(),
        }
    }

    pub fn standard() -> Self {
        Network {
            port: mdns_sd::MDNS_PORT,
            loopback: false,
        }
    }
}

/// What a machine advertises.
#[derive(Debug, Clone)]
pub struct Advert {
    pub mode: Mode,
    pub id: DeviceId,
    pub name: String,
    pub port: u16,
    /// Pairing windows only.
    pub role: Option<Role>,
    /// The one address the listener is bound to. None: every address of this
    /// machine, kept current as they change.
    pub address: Option<IpAddr>,
}

/// What the TXT record of `advert` holds, as key and value.
pub fn txt_of(advert: &Advert) -> Vec<(&'static str, String)> {
    let mut txt = vec![
        ("v", PROTOCOL_VERSION.to_string()),
        ("id", advert.id.to_string()),
        ("name", advert.name.clone()),
        ("mode", advert.mode.label().to_string()),
        ("arch", std::env::consts::ARCH.to_string()),
    ];
    if let (Mode::Pair, Some(role)) = (advert.mode, advert.role) {
        txt.push(("role", role.label().to_string()));
    }
    txt
}

/// This machine's name for itself: its host name as a device name, or
/// `xcom` when the host name is not usable as one.
pub fn local_name() -> String {
    let nodename = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .to_string();
    short_name(&nodename)
}

/// The first label of `host`, in lower case, cut to 32 characters, with every
/// character a device name cannot hold turned into '-'.
pub fn short_name(host: &str) -> String {
    let first = host.split('.').next().unwrap_or_default();
    let cleaned: String = first
        .chars()
        .take(32)
        .map(
            |c| match c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                true => c.to_ascii_lowercase(),
                false => '-',
            },
        )
        .collect();
    let trimmed = cleaned.trim_start_matches(['-', '.']);
    match check_name(trimmed) {
        Ok(()) => trimmed.to_string(),
        Err(_) => "xcom".to_string(),
    }
}

fn daemon(net: &Network) -> Result<ServiceDaemon> {
    let daemon =
        ServiceDaemon::new_with_port(net.port).map_err(|e| anyhow!("cannot start mDNS: {e}"))?;
    let mut off = vec![IfKind::IPv6];
    if !net.loopback {
        off.push(IfKind::LoopbackV4);
    }
    for kind in off {
        daemon
            .disable_interface(kind)
            .map_err(|e| anyhow!("cannot set mDNS interfaces: {e}"))?;
    }
    Ok(daemon)
}

/// A running advertisement. Dropping it says goodbye and stops the daemon.
pub struct Advertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Advertiser {
    pub fn start(net: &Network, advert: &Advert) -> Result<Self> {
        let daemon = daemon(net)?;
        let id = advert.id.to_string();
        let instance = format!(
            "{}-{}-{}",
            advert.name,
            id[..7].to_ascii_lowercase(),
            advert.mode.label()
        );
        // The host name is made from the device ID: no clash with the machine's
        // own record, and it says nothing the TXT record does not.
        let host = format!("xcom-{}.local.", id[..7].to_ascii_lowercase());
        let txt = txt_of(advert);
        let ip = advert.address.map(|a| a.to_string()).unwrap_or_default();
        let mut info = ServiceInfo::new(
            SERVICE,
            &instance,
            &host,
            ip.as_str(),
            advert.port,
            &txt[..],
        )
        .map_err(|e| anyhow!("cannot describe the service: {e}"))?;
        // The instance name holds the device ID, so no other machine has it.
        info.set_requires_probe(false);
        match (net.loopback, advert.address) {
            // A test announces from loopback whatever address it claims, so
            // it can move a device to a new address on a box with one.
            (true, _) => info.set_interfaces(vec![IfKind::LoopbackV4]),
            (false, Some(ip)) => info.set_interfaces(vec![IfKind::Addr(ip)]),
            (false, None) => info = info.enable_addr_auto(),
        }
        let fullname = info.get_fullname().to_string();
        daemon
            .register(info)
            .map_err(|e| anyhow!("cannot advertise: {e}"))?;
        Ok(Advertiser { daemon, fullname })
    }

    /// The name this advertisement is known by on the network.
    pub fn fullname(&self) -> &str {
        &self.fullname
    }
}

impl Drop for Advertiser {
    fn drop(&mut self) {
        // The goodbye packet lets browsers drop the record at once.
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_millis(500));
        }
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(Duration::from_millis(500));
        }
    }
}

/// A machine found on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The record's full name on the network. Two machines can announce the
    /// same one; each record is kept.
    pub instance: String,
    pub mode: Mode,
    pub id: DeviceId,
    pub name: String,
    pub version: u32,
    pub arch: String,
    pub role: Option<Role>,
    pub port: u16,
    /// IPv4 addresses, sorted.
    pub addresses: Vec<Ipv4Addr>,
}

fn usable(addr: &Ipv4Addr, loopback: bool) -> bool {
    !addr.is_unspecified()
        && !addr.is_multicast()
        && !addr.is_broadcast()
        && !addr.is_link_local()
        && (loopback || !addr.is_loopback())
}

/// The longest `arch` a record may carry.
const MAX_ARCH: usize = 32;

/// An architecture name as Rust spells one: ASCII letters, digits, '-', '_'
/// and '.', and short. The value reaches a terminal in a worker's verdict, so
/// anything else, an escape sequence above all, drops the whole record.
fn check_arch(arch: &str) -> Result<()> {
    let ok = !arch.is_empty()
        && arch.len() <= MAX_ARCH
        && arch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    match ok {
        true => Ok(()),
        false => bail!("'arch' is not an architecture name"),
    }
}

/// Reads one resolved record. A record that is not ours, or not well formed,
/// is `Err` with the reason; the caller ignores it, and the reason, which may
/// hold the record's own text, is never shown.
pub fn parse(service: &ResolvedService, loopback: bool) -> Result<Found> {
    let text = |key: &str| {
        service
            .get_property_val_str(key)
            .map(str::to_string)
            .with_context(|| format!("no '{key}' in the TXT record"))
    };
    let mode = Mode::parse(&text("mode")?).context("'mode' is neither serve nor pair")?;
    let id: DeviceId = text("id")?.parse().context("'id' is not a device ID")?;
    let name = text("name")?;
    check_name(&name).map_err(|_| anyhow!("'name' is not a device name"))?;
    let version: u32 = text("v")?.parse().context("'v' is not a number")?;
    let role = match service.get_property_val_str("role") {
        Some(r) => Some(r.parse::<Role>().map_err(|e| anyhow!(e))?),
        None => None,
    };
    let port = service.get_port();
    if port < MIN_PORT {
        bail!("port {port} is not one xcom uses");
    }
    let mut addresses: Vec<Ipv4Addr> = service
        .get_addresses()
        .iter()
        .filter_map(|a| match a.to_ip_addr() {
            IpAddr::V4(v4) if usable(&v4, loopback) => Some(v4),
            _ => None,
        })
        .collect();
    addresses.sort();
    if addresses.is_empty() {
        bail!("no usable IPv4 address");
    }
    let arch = text("arch")?;
    check_arch(&arch)?;
    Ok(Found {
        instance: service.get_fullname().to_string(),
        mode,
        id,
        name,
        version,
        arch,
        role,
        port,
        addresses,
    })
}

/// Listens for up to `wait`. Once `enough` says what was found is all that
/// was needed, it listens `quiet` longer for any record that is still on its
/// way, so a forged record that answers first cannot hide a real one. Returns
/// every distinct record, a forged one that copies a real one's name
/// included: the caller decides, and a person may be the one to choose.
pub fn browse(
    net: &Network,
    wait: Duration,
    quiet: Duration,
    enough: impl Fn(&[Found]) -> bool,
) -> Result<Vec<Found>> {
    let daemon = daemon(net)?;
    let events = daemon
        .browse(SERVICE)
        .map_err(|e| anyhow!("cannot search the network: {e}"))?;
    let deadline = Instant::now() + wait;
    let mut end = deadline;
    let mut seen: Vec<(String, Found)> = Vec::new();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let event = match events.recv_timeout(left) {
            Ok(event) => event,
            Err(_) => break,
        };
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let Ok(found) = parse(&service, net.loopback) else {
                    continue;
                };
                let fullname = service.get_fullname().to_string();
                if !seen.iter().any(|(n, f)| *n == fullname && *f == found) {
                    seen.push((fullname, found));
                }
            }
            ServiceEvent::ServiceRemoved(_, fullname) => seen.retain(|(n, _)| *n != fullname),
            _ => continue,
        }
        let all: Vec<Found> = seen.iter().map(|(_, f)| f.clone()).collect();
        end = match enough(&all) {
            true => deadline.min(Instant::now() + quiet),
            false => deadline,
        };
    }
    let _ = daemon.stop_browse(SERVICE);
    if let Ok(done) = daemon.shutdown() {
        let _ = done.recv_timeout(Duration::from_millis(500));
    }
    Ok(seen.into_iter().map(|(_, f)| f).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceKey;

    fn advert(mode: Mode) -> Advert {
        Advert {
            mode,
            id: DeviceKey::generate().unwrap().id(),
            name: "worker".into(),
            port: 7620,
            role: Some(Role::Worker),
            address: None,
        }
    }

    #[test]
    fn the_txt_record_holds_a_fixed_set_of_keys_and_nothing_about_files_or_users() {
        let serve: Vec<&str> = txt_of(&advert(Mode::Serve))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(serve, ["v", "id", "name", "mode", "arch"]);
        let pair: Vec<&str> = txt_of(&advert(Mode::Pair))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert_eq!(pair, ["v", "id", "name", "mode", "arch", "role"]);
        for key in pair {
            assert!(TXT_KEYS.contains(&key), "{key}");
        }
        let all = txt_of(&advert(Mode::Pair));
        let joined: String = all.iter().map(|(k, v)| format!("{k}={v};")).collect();
        let user = std::env::var("USER").unwrap_or_else(|_| "nobody-set".into());
        assert!(!joined.contains('/'), "a path in the TXT record: {joined}");
        assert!(
            user.len() < 3 || !joined.contains(&user),
            "the user name in the TXT record: {joined}"
        );
        let home = std::env::var("HOME").unwrap_or_else(|_| "/nowhere".into());
        assert!(!joined.contains(&home));
    }

    #[test]
    fn a_serve_advert_does_not_carry_a_role() {
        let keys: Vec<&str> = txt_of(&advert(Mode::Serve))
            .iter()
            .map(|(k, _)| *k)
            .collect();
        assert!(!keys.contains(&"role"));
    }

    #[test]
    fn a_host_name_becomes_a_short_device_name() {
        assert_eq!(short_name("Worker.local"), "worker");
        assert_eq!(short_name("MacBook Pro"), "macbook-pro");
        assert_eq!(short_name("-odd"), "odd");
        assert_eq!(short_name(""), "xcom");
        assert_eq!(short_name("a".repeat(80).as_str()).len(), 32);
        assert!(check_name(&local_name()).is_ok());
    }

    #[test]
    fn unusable_addresses_are_dropped() {
        for bad in [
            "0.0.0.0",
            "224.0.0.251",
            "255.255.255.255",
            "169.254.1.1",
            "127.0.0.1",
        ] {
            assert!(!usable(&bad.parse().unwrap(), false), "{bad}");
        }
        assert!(usable(&"127.0.0.1".parse().unwrap(), true));
        assert!(usable(&"192.0.2.41".parse().unwrap(), false));
        assert!(usable(&"100.64.0.73".parse().unwrap(), false));
    }
}
