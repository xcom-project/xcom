//! `xcom discover`: which paired devices are on this network now, found by
//! mDNS and matched by device ID. It connects to nothing. A device that is
//! not paired is counted and never named: a record is anyone's to announce.

use std::time::Duration;

use anyhow::Result;
use serde_json::json;

use crate::device::DeviceId;
use crate::mdns::{self, Found, Mode, Network};
use crate::trust::{self, Peer, TrustStore};

/// How long to listen. The whole time: stopping at the first would hide the
/// rest.
const LISTEN: Duration = Duration::from_millis(2500);

/// One paired device that answered.
struct Seen<'a> {
    peer: &'a Peer,
    found: &'a Found,
}

fn matches<'a>(store: &'a TrustStore, found: &'a [Found], own: DeviceId) -> Vec<Seen<'a>> {
    found
        .iter()
        .filter(|f| f.id != own)
        .filter_map(|f| store.find(&f.id).map(|peer| Seen { peer, found: f }))
        .collect()
}

pub fn run(json: bool) -> Result<()> {
    let own = crate::device_cmd::own_key()?.0.id();
    let store = TrustStore::load(&trust::store_path()?)?;
    let found = mdns::browse(&Network::from_env(), LISTEN, LISTEN, |_| false)?;
    let seen = matches(&store, &found, own);
    let others = found
        .iter()
        .filter(|f| f.id != own && store.find(&f.id).is_none())
        .count();
    match json {
        true => println!("{}", report(&seen, others)),
        false => print!("{}", table(&seen, others)),
    }
    Ok(())
}

fn roles(peer: &Peer) -> String {
    let all: Vec<&str> = peer.roles.iter().map(|r| r.label()).collect();
    all.join("+")
}

fn addresses(found: &Found) -> String {
    let all: Vec<String> = found
        .addresses
        .iter()
        .map(|a| format!("{a}:{}", found.port))
        .collect();
    all.join(",")
}

fn mode(found: &Found) -> &'static str {
    match found.mode {
        Mode::Serve => "serve",
        Mode::Pair => "pairing window",
    }
}

fn report(seen: &[Seen], others: usize) -> serde_json::Value {
    let devices: Vec<_> = seen
        .iter()
        .map(|s| {
            json!({
                "name": s.peer.name,
                "device_id": s.peer.id.to_string(),
                "roles": s.peer.roles.iter().map(|r| r.label()).collect::<Vec<_>>(),
                "mode": mode(s.found),
                "addresses": s.found.addresses.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                "port": s.found.port,
            })
        })
        .collect();
    json!({"devices": devices, "unpaired_announcers": others})
}

fn table(seen: &[Seen], others: usize) -> String {
    let mut out = String::new();
    if seen.is_empty() {
        out.push_str("no paired device answered on this network\n");
    } else {
        out.push_str("NAME  ROLES  MODE  ADDRESS  DEVICE ID\n");
        for s in seen {
            out.push_str(&format!(
                "{}  {}  {}  {}  {}\n",
                s.peer.name,
                roles(s.peer),
                mode(s.found),
                addresses(s.found),
                s.peer.id
            ));
        }
    }
    if others > 0 {
        out.push_str(&format!(
            "({others} announcers that are not paired were ignored)\n"
        ));
    }
    out
}
