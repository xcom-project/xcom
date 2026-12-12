//! `xcom pair`: the command that pairs two machines by comparing a code.
//! Results go to stdout, as lines for people or one JSON object per line for
//! programs (`--json`); questions, notes and errors go to stderr. A program
//! answers the code question on stdin with a line `y` or `n`.

use std::io::IsTerminal;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rustix::event::{poll, PollFd, PollFlags};
use serde_json::json;

use crate::device::DeviceId;
use crate::mdns::{self, Advert, Advertiser, Found, Mode, Network};
use crate::pair::dial::pair_with;
use crate::pair::store::role_of_peer;
use crate::pair::window::{Settings, Window};
use crate::pair::{Local, Paired, Request, Ui, MAX_WINDOW};
use crate::tls::{Identity, TlsEndpoint, DEFAULT_PORT};
use crate::trust::{self, Added, Role};

/// How long `xcom pair` listens for pairing windows. Always the whole time:
/// stopping at the first would hide a second window.
const SEARCH: Duration = Duration::from_millis(2500);

/// Pair this machine with another by comparing a six-digit code on both
/// screens. On one machine run `xcom pair --accept`; on the other run
/// `xcom pair` (it finds the first by mDNS) or `xcom pair HOST[:PORT]`
/// (an address, for networks with no multicast, such as a tailnet).
#[derive(clap::Args)]
pub struct PairArgs {
    /// The address of a machine that runs `xcom pair --accept`. Without
    /// it, this machine looks for one by mDNS.
    #[arg(value_name = "HOST[:PORT]", conflicts_with_all = ["accept", "list", "token", "via_ssh"])]
    pub host: Option<String>,
    /// Wait for the other machine instead of connecting to it. Opens a
    /// window of at most two minutes and advertises it by mDNS.
    #[arg(long, conflicts_with_all = ["list", "token", "via_ssh"])]
    pub accept: bool,
    /// Make a join token and wait for one machine to use it. Prints the line
    /// to run on the machine that joins: `xcom join ADDRESS HOME-ID -`, with
    /// the secret fed on stdin.
    /// No code is compared and nobody reads the other screen.
    #[arg(long, conflicts_with_all = ["list", "via_ssh"])]
    pub token: bool,
    /// Make a token and run `xcom join` on HOST over ssh. ssh's own host-key
    /// check of HOST is the second lock.
    #[arg(long, value_name = "HOST", conflicts_with = "list")]
    pub via_ssh: Option<String>,
    /// With --via-ssh: first push this xcom to HOST, checked by sha256.
    /// HOST must run the same operating system and architecture as this
    /// machine; otherwise install xcom there yourself.
    #[arg(long, requires = "via_ssh")]
    pub install: bool,
    /// With --token or --via-ssh: how long the token lives, as 90s, 10m or
    /// 1h. Default 10m, at most 1h.
    #[arg(long = "for", value_name = "TIME")]
    pub life: Option<String>,
    /// With --token or --via-ssh: the address the joining machine dials.
    /// Default: this machine's address on the route to the joining machine.
    #[arg(long, value_name = "HOST")]
    pub advertise: Option<String>,
    /// The role this machine plays: `worker` (the other machine may place
    /// work here) or `home` (this machine places work there). Default:
    /// worker with --accept, home without. The other machine never sets it.
    /// With --token or --via-ssh the machine that joins takes the other role.
    #[arg(
        long = "as",
        value_enum,
        value_name = "ROLE",
        conflicts_with = "join_as"
    )]
    pub as_role: Option<Role>,
    /// With --token or --via-ssh: the role of the machine that joins, by
    /// default `worker`: this machine is then its home. The same as giving
    /// --as the other role.
    #[arg(long, value_enum, value_name = "ROLE")]
    pub join_as: Option<Role>,
    /// Deprecated: use --as, or --join-as with --token or --via-ssh, where
    /// --role named the machine that joins.
    #[arg(long, value_enum, hide = true, conflicts_with_all = ["as_role", "join_as"])]
    pub role: Option<Role>,
    /// With --accept, --token or --via-ssh: where to listen.
    #[arg(long, default_value = "0.0.0.0:7620", value_name = "ADDR:PORT")]
    pub listen: String,
    /// With --accept: seconds the window stays open, at most 120.
    #[arg(long = "window", default_value_t = 120, value_name = "SECS")]
    pub window_secs: u64,
    /// What to call the other machine here, in place of the name it gave.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Only list the pairing windows on the network.
    #[arg(long)]
    pub list: bool,
    /// Print one JSON object per line for programs; answer the code
    /// question with a line `y` or `n` on stdin.
    #[arg(long)]
    pub json: bool,
    /// With --accept: do not advertise the window by mDNS.
    #[arg(long)]
    pub no_mdns: bool,
}

impl PairArgs {
    fn makes_token(&self) -> bool {
        self.token || self.via_ssh.is_some()
    }

    /// The role of this machine in a pairing that waits or dials. `--role`
    /// meant this on `xcom pair` and `xcom pair --accept`.
    fn this_role(&self) -> Option<Role> {
        self.as_role.or(self.role)
    }

    /// The role of the machine that joins a token. `--role` meant this on
    /// `--token` and `--via-ssh`.
    pub(crate) fn joiner_role(&self) -> Role {
        match (self.join_as, self.as_role, self.role) {
            (Some(joiner), _, _) | (None, None, Some(joiner)) => joiner,
            (None, Some(mine), _) => role_of_peer(mine),
            (None, None, None) => Role::Worker,
        }
    }

    fn deprecation(&self) -> Option<String> {
        let old = self.role?;
        let new = match self.makes_token() {
            true => format!("--join-as {old}"),
            false => format!("--as {old}"),
        };
        Some(format!(
            "xcom pair: --role is deprecated and will be removed; use {new}"
        ))
    }
}

pub fn run(args: PairArgs) -> Result<()> {
    if let Some(warning) = args.deprecation() {
        eprintln!("{warning}");
    }
    let output = Output { json: args.json };
    let result = dispatch(&args, &output);
    if let (Err(e), true) = (&result, args.json) {
        println!("{}", json!({"event": "failed", "error": format!("{e:#}")}));
    }
    result
}

fn dispatch(args: &PairArgs, output: &Output) -> Result<()> {
    if args.list {
        return list_windows(output);
    }
    if args.join_as.is_some() && !args.makes_token() {
        bail!(
            "--join-as names the machine that joins a token, so it goes with --token or \
             --via-ssh. To set this machine's role, use --as ROLE"
        );
    }
    if args.token || args.via_ssh.is_some() {
        return crate::token_cmd::run(args, output);
    }
    let (key, _) = crate::device_cmd::own_key()?;
    // The role is this machine's own choice. A window that offers the
    // connecting machine a role is not obeyed: `xcom pair` is a home, which
    // places work on the other machine, unless --as says otherwise.
    let default_role = match args.accept {
        true => Role::Worker,
        false => Role::Home,
    };
    let local = Local {
        identity: Identity::new(&key)?,
        role: args.this_role().unwrap_or(default_role),
        name: mdns::local_name(),
        store: trust::store_path()?,
        chosen_name: args.name.clone(),
    };
    match args.accept {
        true => accept(args, local, output),
        false => connect(args, local, output),
    }
}

/// Stdout and stderr, in the form a person or a program reads.
#[derive(Clone, Copy)]
pub(crate) struct Output {
    json: bool,
}

impl Output {
    pub(crate) fn new(json: bool) -> Self {
        Output { json }
    }

    pub(crate) fn is_json(&self) -> bool {
        self.json
    }

    pub(crate) fn event(&self, human: &str, program: serde_json::Value) {
        match self.json {
            true => println!("{program}"),
            false => eprintln!("{human}"),
        }
    }

    /// The result, which a person may pipe: on stdout in both forms.
    pub(crate) fn paired(&self, paired: &Paired) {
        let roles: Vec<&str> = paired.peer.roles.iter().map(|r| r.label()).collect();
        let change = match paired.added {
            Added::New => "new",
            Added::Changed => "changed",
            Added::Unchanged => "unchanged",
        };
        match self.json {
            true => println!(
                "{}",
                json!({
                    "event": "paired",
                    "name": paired.peer.name,
                    "device_id": paired.peer.id.to_string(),
                    "roles": roles,
                    "change": change,
                })
            ),
            false => println!(
                "paired {} ({}) as {}: {}",
                paired.peer.name,
                paired.peer.id.short(),
                roles.join("+"),
                match paired.my_role {
                    Role::Home => "you may place work on it",
                    Role::Worker => "it may place work on this machine",
                }
            ),
        }
    }
}

fn accept(args: &PairArgs, local: Local, output: &Output) -> Result<()> {
    let role = local.role;
    let id = local.identity.id();
    let name = local.name.clone();
    let length = Duration::from_secs(args.window_secs.min(MAX_WINDOW.as_secs()));
    let window = Window::open(local, Settings::new(args.listen.clone(), length))?;
    let addr = window.local_addr()?;
    let _advertised = advertise(args, id, &name, role, addr, output);
    output.event(
        &format!(
            "xcom pair: waiting up to {} s on {addr} as {name} ({id}), pairing as a {role}.\n  \
             On the other machine run: xcom pair{}",
            length.as_secs(),
            hint_address(addr)
        ),
        json!({
            "event": "waiting",
            "listen": addr.to_string(),
            "device_id": id.to_string(),
            "name": name,
            "role": role.label(),
            "window_secs": length.as_secs(),
        }),
    );
    let paired = window.run(Arc::new(Terminal { output: *output }))?;
    output.paired(&paired);
    Ok(())
}

fn hint_address(addr: SocketAddr) -> String {
    match addr.ip().is_unspecified() {
        true => format!("   (or: xcom pair THIS-MACHINE:{})", addr.port()),
        false => format!("   (or: xcom pair {addr})"),
    }
}

/// Advertises the window by mDNS. A machine on a network with no multicast
/// still pairs by address, so a failure here is a note and not an error.
fn advertise(
    args: &PairArgs,
    id: DeviceId,
    name: &str,
    role: Role,
    addr: SocketAddr,
    output: &Output,
) -> Option<Advertiser> {
    if args.no_mdns {
        return None;
    }
    let advert = Advert {
        mode: Mode::Pair,
        id,
        name: name.to_string(),
        port: addr.port(),
        role: Some(role),
        address: (!addr.ip().is_unspecified()).then_some(addr.ip()),
    };
    match Advertiser::start(&Network::from_env(), &advert) {
        Ok(up) => Some(up),
        Err(e) => {
            output.event(
                &format!("xcom pair: not advertising ({e:#}); the other machine needs the address"),
                json!({"event": "note", "message": format!("not advertising: {e:#}")}),
            );
            None
        }
    }
}

fn connect(args: &PairArgs, local: Local, output: &Output) -> Result<()> {
    let endpoint = match &args.host {
        Some(host) => TlsEndpoint::parse(host).context(
            "the address is HOST or HOST:PORT, such as 192.0.2.41:7620 or worker.tailnet:7620",
        )?,
        None => choose_window(&local, output)?,
    };
    let paired = pair_with(&local, &endpoint, MAX_WINDOW, &Terminal { output: *output })?;
    note_spot(&endpoint, &paired);
    if args.host.is_some() {
        declare_spot(&endpoint, &paired);
    }
    output.paired(&paired);
    Ok(())
}

/// The pairing windows on the network, every record kept: a forged record
/// that copies a real one's name or ID is one more line to choose from, not
/// a replacement.
fn windows_on_network(own: DeviceId) -> Result<Vec<Found>> {
    let found = mdns::browse(&Network::from_env(), SEARCH, SEARCH, |_| false)?;
    Ok(found
        .into_iter()
        .filter(|f| f.mode == Mode::Pair && f.id != own)
        .collect())
}

fn describe_way(way: &Way) -> String {
    let f = &way.found;
    let role = f
        .role
        .map_or(String::new(), |r| format!(", pairing as a {r}"));
    format!(
        "{} ({}) at {}:{}{role}",
        f.name,
        f.id.short(),
        way.addr,
        f.port
    )
}

fn describe(f: &Found) -> String {
    let role = f
        .role
        .map_or(String::new(), |r| format!(", pairing as a {r}"));
    let addrs: Vec<String> = f.addresses.iter().map(|a| a.to_string()).collect();
    format!(
        "{} ({}) at {}:{}{role}",
        f.name,
        f.id.short(),
        addrs.join(","),
        f.port
    )
}

/// One address of one record.
struct Way {
    found: Found,
    addr: std::net::Ipv4Addr,
}

/// One way to each record that accepts a connection now: the first of its
/// addresses that answers, all tried at once. An address on a docker bridge
/// or an old lease answers nobody. A machine on two networks (a Mac on Wi-Fi
/// and Ethernet) announces one record at both addresses, which is one
/// machine; records are never merged, since any record may be forged.
fn reachable_ways(windows: &[Found]) -> Vec<Way> {
    let tries: Vec<_> = windows
        .iter()
        .map(|found| {
            let found = found.clone();
            std::thread::spawn(move || first_answering(&found).map(|addr| Way { found, addr }))
        })
        .collect();
    tries
        .into_iter()
        .filter_map(|t| t.join().ok().flatten())
        .collect()
}

/// The first of `found`'s addresses, in its sorted order, that accepts a
/// connection within a second; every address is tried at once.
fn first_answering(found: &Found) -> Option<std::net::Ipv4Addr> {
    let port = found.port;
    let tries: Vec<_> = found
        .addresses
        .iter()
        .map(|&addr| {
            std::thread::spawn(move || {
                let to = SocketAddr::new(IpAddr::V4(addr), port);
                TcpStream::connect_timeout(&to, Duration::from_secs(1))
                    .is_ok()
                    .then_some(addr)
            })
        })
        .collect();
    tries.into_iter().find_map(|t| t.join().ok().flatten())
}

fn choose_window(local: &Local, output: &Output) -> Result<TlsEndpoint> {
    let all = windows_on_network(local.identity.id())?;
    let (fit, same_role): (Vec<Found>, Vec<Found>) = all
        .iter()
        .cloned()
        .partition(|w| w.role != Some(local.role));
    let ways = reachable_ways(&fit);
    let way = match ways.len() {
        0 => bail!("{}", nothing_to_pair_with(local.role, &all, &same_role)),
        1 => &ways[0],
        _ => &ways[ask_which(&ways, output.json)?],
    };
    output.event(
        &format!("xcom pair: found {}", describe_way(way)),
        json!({"event": "found", "name": way.found.name,
               "device_id": way.found.id.to_string(), "port": way.found.port}),
    );
    Ok(TlsEndpoint {
        host: way.addr.to_string(),
        port: way.found.port,
        pin: None,
    })
}

/// A worker just paired is reached at the address and port the pairing
/// connected to, a name or an address: noted, so the first search has a
/// remembered spot and no forged record can displace it.
fn note_spot(endpoint: &TlsEndpoint, paired: &Paired) {
    if let (Role::Home, Ok(path)) = (paired.my_role, crate::seen::path()) {
        let spot = crate::seen::Spot {
            address: endpoint.host.clone(),
            port: endpoint.port,
        };
        let _ = crate::seen::remember(&path, &paired.peer.id, spot);
    }
}

/// A worker paired at an address a person typed is declared there too. The
/// remembered spot follows the last handshake, so an mDNS find on a LAN would
/// replace a VPN address in it; a declared one stays until `xcom trust set`
/// changes it.
fn declare_spot(endpoint: &TlsEndpoint, paired: &Paired) {
    if let (Role::Home, Ok(path)) = (paired.my_role, crate::trust::store_path()) {
        let spot = crate::seen::Spot {
            address: endpoint.host.clone(),
            port: endpoint.port,
        };
        let shown = spot.to_string();
        let declared =
            crate::trust::TrustStore::update(&path, |store| store.declare(&paired.peer.id, spot));
        if let Err(e) = declared {
            eprintln!(
                "xcom pair: paired, but the address was not recorded ({e:#}); record it with: \
                 xcom trust set {} --address {shown}",
                paired.peer.name
            );
        }
    }
}

fn nothing_to_pair_with(mine: Role, all: &[Found], same_role: &[Found]) -> String {
    let other = match mine {
        Role::Home => Role::Worker,
        Role::Worker => Role::Home,
    };
    if !same_role.is_empty() {
        let lines: Vec<String> = same_role
            .iter()
            .map(|w| format!("  {}", describe(w)))
            .collect();
        return format!(
            "every pairing window found pairs as a {mine}, as this machine does:\n{}\n`xcom pair` \
             is a home unless --as says otherwise. If this machine is to be the {other}, run \
             xcom pair --as {other}",
            lines.join("\n")
        );
    }
    match all.is_empty() {
        true => format!(
            "no pairing window found on this network. On the other machine run \
             `xcom pair --accept`, then run this again. If this network passes no multicast \
             (a tailnet, a VPN, or a firewall that drops UDP 5353), give its address: \
             xcom pair HOST:{DEFAULT_PORT}"
        ),
        false => "a pairing window was announced, but none of its addresses answers; check that \
                  the other machine is still waiting, or give its address: xcom pair HOST:PORT"
            .to_string(),
    }
}

/// More than one record answers. Any of them may be forged, since an announcement is
/// anyone's to make, so a person chooses, and the code and IDs on the next
/// screen say whether it was the right one.
fn ask_which(ways: &[Way], json: bool) -> Result<usize> {
    let lines: Vec<String> = ways
        .iter()
        .enumerate()
        .map(|(n, w)| format!("  {}  {}", n + 1, describe_way(w)))
        .collect();
    if json || !std::io::stdin().is_terminal() {
        bail!(
            "{} machines are waiting to pair:\n{}\nname the one you mean: xcom pair HOST:PORT",
            ways.len(),
            lines.join("\n")
        );
    }
    eprintln!(
        "Several machines are waiting to pair:\n{}",
        lines.join("\n")
    );
    eprint!("Pair with which one? [1-{}] ", ways.len());
    let answer = read_line_within(Duration::from_secs(60)).unwrap_or_default();
    match answer.trim().parse::<usize>() {
        Ok(n) if (1..=ways.len()).contains(&n) => Ok(n - 1),
        _ => bail!("no machine chosen; nothing was paired"),
    }
}

/// `xcom pair --list`: the windows on the network, and nothing else.
fn list_windows(output: &Output) -> Result<()> {
    let own = crate::device_cmd::own_key()?.0.id();
    let windows = windows_on_network(own)?;
    match output.json {
        true => {
            let rows: Vec<_> = windows
                .iter()
                .map(|w| {
                    json!({
                        "name": w.name,
                        "device_id": w.id.to_string(),
                        "role": w.role.map(|r| r.label()),
                        "addresses": w.addresses.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                        "port": w.port,
                    })
                })
                .collect();
            println!("{}", json!({"windows": rows}));
        }
        false if windows.is_empty() => {
            eprintln!("no pairing window found; on the other machine run: xcom pair --accept")
        }
        false => windows.iter().for_each(|w| println!("{}", describe(w))),
    }
    Ok(())
}

/// The person at this terminal, or the program on the other end of it.
struct Terminal {
    output: Output,
}

impl Ui for Terminal {
    fn ask(&self, request: &Request, within: Duration) -> bool {
        let peer = &request.seen.name;
        let pairs_as = request
            .will_pair
            .roles
            .iter()
            .map(|r| r.label())
            .collect::<Vec<_>>();
        match self.output.json {
            true => println!(
                "{}",
                json!({
                    "event": "code",
                    "code": request.seen.code.digits(),
                    "from": request.from,
                    "own": {"name": request.own_name, "device_id": request.own.to_string()},
                    "peer": {"name": peer, "device_id": request.peer.to_string()},
                    "peer_roles": pairs_as,
                    "answer_within_secs": within.as_secs(),
                })
            ),
            false => eprintln!(
                "\n      Code: {}\n\n  This machine:   {} ({})\n  Other machine:  {peer} ({}) at {}\n\n  \
                 The other screen must show the same code, and the same two IDs the other way \
                 round.\n  It will be trusted as: {}.",
                request.seen.code,
                request.own_name,
                request.own.for_comparison(),
                request.peer.for_comparison(),
                request.from,
                pairs_as.join("+")
            ),
        }
        if !self.output.json {
            eprint!("  Does the other machine show the same code? [y/N] ");
        }
        let answer = read_line_within(within).unwrap_or_default();
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }

    fn note(&self, line: &str) {
        self.output.event(
            &format!("xcom pair: {line}"),
            json!({"event": "note", "message": line}),
        );
    }
}

/// One line from stdin, or nothing when `within` passes or stdin ends. It
/// reads a byte at a time so no later line is held in a buffer where the
/// next call's `poll` cannot see it.
fn read_line_within(within: Duration) -> Option<String> {
    let end = Instant::now() + within;
    let stdin = rustix::stdio::stdin();
    let mut line = Vec::new();
    loop {
        let left = end.checked_duration_since(Instant::now())?;
        let wait = rustix::fs::Timespec {
            tv_sec: left.as_secs().min(i64::MAX as u64) as i64,
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
        match poll(&mut fds, Some(&wait)) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return None,
        }
        let mut byte = [0u8; 1];
        match rustix::io::read(stdin, &mut byte) {
            Ok(0) => return None,
            Ok(_) if byte[0] == b'\n' => return Some(String::from_utf8_lossy(&line).into()),
            Ok(_) => line.push(byte[0]),
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    fn window(addresses: Vec<Ipv4Addr>, port: u16) -> Found {
        Found {
            instance: "desk-mac._xcom._tcp.local.".into(),
            mode: Mode::Pair,
            id: DeviceId::of_spki(b"a machine on two networks"),
            name: "desk-mac".into(),
            version: 1,
            arch: "x86_64".into(),
            role: Some(Role::Worker),
            port,
            addresses,
        }
    }

    // A Mac on Wi-Fi and Ethernet announces one window at two addresses:
    // that is one machine, not two to choose between.
    #[test]
    fn one_window_at_two_addresses_is_one_way_to_it() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let both = vec![Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 0, 0, 2)];
        let ways = reachable_ways(&[window(both, port)]);
        assert_eq!(ways.len(), 1, "one record became {} ways", ways.len());
        assert_eq!(ways[0].addr, Ipv4Addr::new(127, 0, 0, 1));
    }

    // Two records stay two, even with one name, one ID and one address: either
    // may be forged, so a person still chooses. Both use 127.0.0.1 because
    // macOS has no 127.0.0.2 on its loopback, so a connect to it fails there.
    #[test]
    fn two_windows_stay_two_ways() {
        let listener = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let one = window(vec![Ipv4Addr::new(127, 0, 0, 1)], port);
        let two = window(vec![Ipv4Addr::new(127, 0, 0, 1)], port);
        assert_eq!(reachable_ways(&[one, two]).len(), 2);
    }
}
