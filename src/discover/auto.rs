//! The discovery-backed worker source. `xcom run --workers auto` (and a run
//! with no source and no `--workers`) takes every device this machine has
//! paired as a worker and tries it where it last passed the handshake, where
//! its owner declared it (`xcom trust set NAME --address`), and where mDNS
//! announces it. mDNS crosses no VPN, so the first two are what find a worker
//! there. Every source only says where to connect; the connection is pinned
//! to the paired key.

use std::cell::RefCell;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use super::seen::{self, Seen, Spot};
use super::source::Candidate;
use super::tries::Probe;
use super::State;
use crate::device::DeviceId;
use crate::mdns::{browse, Found, Mode, Network};
use crate::trust::{Role, TrustStore};

/// What a search found.
#[derive(Debug, Default, PartialEq)]
pub struct Search {
    /// One candidate for each spot of a paired worker, in the order to try
    /// them: the remembered one, the declared ones, then each address of each
    /// record. A record's candidate holds the port, the architecture and the
    /// device ID of its own record, so records never lend one another their
    /// fields.
    pub candidates: Vec<Candidate>,
    /// Paired workers with no remembered or declared address that no record
    /// announced.
    pub missing: Vec<String>,
    /// Paired workers whose every record names another architecture than
    /// this machine's, with the architecture they name.
    pub other_arch: Vec<(String, String)>,
    /// Advertisers that are not paired as workers; never used.
    pub ignored: Vec<(String, DeviceId)>,
}

/// The most addresses one paired worker is tried at: what the time budget can
/// try (see `tries`). Keeping more would only fill the list.
pub const MAX_CANDIDATES_PER_WORKER: usize = super::tries::MOST_TRIES;

/// The most tries kept for one announced address, and the most addresses kept
/// from one record. The library does not see the sender of a packet, so the
/// announced address stands for the source: a machine that announces a crowd
/// of records at one address gets this many tries, not the list. The
/// remembered address and the default port are exempt.
pub const MAX_TRIES_PER_ADDRESS: usize = 4;
pub const MAX_ADDRESSES_PER_RECORD: usize = 8;

/// The devices this machine may place work on: paired with the role `worker`.
fn paired_workers(store: &TrustStore) -> Vec<(DeviceId, String)> {
    store
        .peers()
        .iter()
        .filter(|p| p.can(Role::Worker))
        .map(|p| (p.id, p.name.clone()))
        .collect()
}

/// What a match needs besides the records: who is paired and where each was
/// declared (the trust store), which architecture is home's, where each
/// worker last passed the handshake, and the seed that shuffles the records
/// (see `order_tries`).
pub struct Lookup<'a> {
    pub store: &'a TrustStore,
    pub arch: &'a str,
    pub seen: &'a Seen,
    pub seed: u64,
}

/// Matches what the network offered against the paired workers, by device ID.
/// The ID is the only thing that identifies a device, so a device that moved
/// to a new address is the same worker there.
///
/// A device ID is public: it is in every record the device announces. Anyone
/// on the LAN can announce a record with a real worker's ID and any port,
/// address or architecture. So nothing a record says is believed beyond
/// "try this address and port". Each address of each record is its own
/// candidate; the pinned key decides which one is the worker, and the others
/// fail the handshake before this machine sends its own key. A record whose
/// architecture is not home's is passed over, not counted against the worker.
/// Only a record of mode `serve` counts: a machine in a pairing window serves
/// no work. Every advertiser that is not a paired worker is set aside.
pub fn match_found(lookup: &Lookup, found: &[Found]) -> Search {
    let workers = paired_workers(lookup.store);
    let mut search = Search::default();
    for (id, name) in &workers {
        let records: Vec<&Found> = found
            .iter()
            .filter(|f| f.mode == Mode::Serve && f.id == *id)
            .collect();
        match worker_candidates(lookup, (id, name), &records) {
            Offer::Tries(candidates) => search.candidates.extend(candidates),
            Offer::Missing => search.missing.push(name.clone()),
            Offer::OtherArch(arch) => search.other_arch.push((name.clone(), arch)),
        }
    }
    search.ignored = unpaired(&workers, found);
    search
}

/// What the records of one paired worker come to.
enum Offer {
    Tries(Vec<Candidate>),
    Missing,
    OtherArch(String),
}

/// The tries for one worker: where it last passed the pinned handshake, then
/// where its owner declared it, then what mDNS announced (see `order_tries`).
/// The first two need no multicast, so a worker on a VPN is found by them.
/// A spot twice is tried once, at its first place.
fn worker_candidates(lookup: &Lookup, (id, name): (&DeviceId, &str), records: &[&Found]) -> Offer {
    let direct = direct_spots(lookup, id);
    let (usable, other): (Vec<&Found>, Vec<&Found>) =
        records.iter().copied().partition(|f| f.arch == lookup.arch);
    if direct.is_empty() && usable.is_empty() {
        return match other.first() {
            Some(record) => Offer::OtherArch(record.arch.clone()),
            None => Offer::Missing,
        };
    }
    let mut tries: Vec<Candidate> = direct
        .iter()
        .map(|spot| candidate(name, id, spot, lookup.arch))
        .collect();
    for (addr, record) in order_tries(&usable, lookup.seed) {
        let spot = Spot {
            address: addr.to_string(),
            port: record.port,
        };
        if !direct.contains(&spot) {
            tries.push(candidate(name, id, &spot, &record.arch));
        }
    }
    tries.truncate(MAX_CANDIDATES_PER_WORKER);
    Offer::Tries(tries)
}

/// The remembered spot, then the declared addresses, each once. The
/// remembered one is only ever written by a handshake the pinned key signed,
/// and a declared one by the owner, so neither is an attacker's to choose,
/// and both are exempt from the caps on announced records.
fn direct_spots(lookup: &Lookup, id: &DeviceId) -> Vec<Spot> {
    let mut spots: Vec<Spot> = lookup.seen.spot(id).into_iter().collect();
    for spot in lookup.store.addresses_of(id) {
        if !spots.contains(&spot) {
            spots.push(spot);
        }
    }
    spots
}

/// A candidate for one spot of a paired worker. An address that no record
/// announced has no architecture of its own, so it carries home's: the
/// probe's handshake decides whether the worker is there, and placement
/// compares the toolchains before any work goes to it.
fn candidate(name: &str, id: &DeviceId, at: &Spot, arch: &str) -> Candidate {
    Candidate {
        name: name.to_string(),
        addresses: vec![at.address.clone()],
        ssh_port: 22,
        login: String::new(),
        worker_account: String::new(),
        host_key: None,
        arch: arch.to_string(),
        device_id: Some(id.to_string()),
        tls_port: Some(at.port),
    }
}

/// The advertisers of mode `serve` that are not paired workers, once each.
fn unpaired(workers: &[(DeviceId, String)], found: &[Found]) -> Vec<(String, DeviceId)> {
    let mut out: Vec<(String, DeviceId)> = Vec::new();
    for record in found.iter().filter(|f| f.mode == Mode::Serve) {
        let known = workers.iter().any(|(id, _)| *id == record.id);
        let listed = out.iter().any(|(_, id)| *id == record.id);
        if !known && !listed {
            out.push((record.name.clone(), record.id));
        }
    }
    out
}

/// The order to try one worker's announced addresses in, after its direct
/// spots (`direct_spots`). Anyone can announce a record, and an address or an
/// instance name that sorts first is theirs to choose, so neither decides the
/// order. The tries are grouped by announced address: at most
/// `MAX_TRIES_PER_ADDRESS` tries (distinct ports) from each address, and at
/// most `MAX_ADDRESSES_PER_RECORD` addresses from each record. The groups are
/// shuffled by `seed`, and the first try of each group comes before the
/// second of any.
pub fn order_tries<'a>(records: &[&'a Found], seed: u64) -> Vec<(Ipv4Addr, &'a Found)> {
    let mut shuffled: Vec<&'a Found> = records.to_vec();
    shuffle(&mut shuffled, seed);
    let mut groups = by_address(&shuffled);
    shuffle(&mut groups, seed.rotate_left(17));
    let mut tries = round_robin(&groups);
    tries.truncate(MAX_CANDIDATES_PER_WORKER);
    tries
}

/// The tries grouped by announced address. An address and port twice is one
/// try, and one address keeps `MAX_TRIES_PER_ADDRESS` of them.
fn by_address<'a>(records: &[&'a Found]) -> Vec<Vec<(Ipv4Addr, &'a Found)>> {
    let mut groups: Vec<(Ipv4Addr, Vec<(Ipv4Addr, &'a Found)>)> = Vec::new();
    for record in records {
        let mut addresses = record.addresses.clone();
        addresses.sort();
        addresses.dedup();
        for addr in addresses.into_iter().take(MAX_ADDRESSES_PER_RECORD) {
            let at = match groups.iter().position(|(key, _)| *key == addr) {
                Some(at) => at,
                None => {
                    groups.push((addr, Vec::new()));
                    groups.len() - 1
                }
            };
            let tries = &mut groups[at].1;
            let twice = tries.iter().any(|(_, r)| r.port == record.port);
            let exempt = record.port == crate::tls::DEFAULT_PORT;
            if !twice && (exempt || tries.len() < MAX_TRIES_PER_ADDRESS) {
                tries.push((addr, record));
            }
        }
    }
    groups.into_iter().map(|(_, tries)| tries).collect()
}

/// One try from each source, then the second of each, and so on; an address
/// and port twice is tried once.
fn round_robin<'a>(sources: &[Vec<(Ipv4Addr, &'a Found)>]) -> Vec<(Ipv4Addr, &'a Found)> {
    let mut tries: Vec<(Ipv4Addr, &Found)> = Vec::new();
    let longest = sources.iter().map(Vec::len).max().unwrap_or(0);
    for rank in 0..longest {
        for source in sources {
            let Some((addr, record)) = source.get(rank) else {
                continue;
            };
            let twice = tries
                .iter()
                .any(|(a, r)| a == addr && r.port == record.port);
            if !twice {
                tries.push((*addr, *record));
            }
        }
    }
    tries
}

/// Fisher-Yates with a xorshift generator: one seed gives one order, which a
/// test needs, and a seed from the system's random source gives an order
/// nobody on the network can predict.
fn shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = seed | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state % (i as u64 + 1)) as usize);
    }
}

fn random_seed() -> u64 {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 8];
    match SystemRandom::new().fill(&mut bytes) {
        Ok(()) => u64::from_le_bytes(bytes),
        Err(_) => std::time::UNIX_EPOCH
            .elapsed()
            .map_or(1, |d| d.as_nanos() as u64),
    }
}

/// How long a search listens, after it has what it needs, for a record that
/// is still on its way.
const SETTLE: Duration = Duration::from_millis(400);

/// Browses for up to `wait`. With no paired worker there is nothing to look
/// for, and no wait.
///
/// The search ends early only when every paired worker has answered a pinned
/// handshake at the address it last passed one at, and a record announces
/// that address again. A record alone proves nothing: anyone can announce an
/// old address, and a worker that has moved would then never be looked for.
/// If the handshake at that address fails, the note is dropped and the search
/// listens for the whole of `wait`. Without a note it cannot tell a forged
/// record that answered first from the real one that is late, so it listens
/// the whole time too. The cost is up to `wait` on a first run; once a worker
/// has been reached, a run waits `SETTLE`.
pub fn find(net: &Network, store: &TrustStore, wait: Duration) -> Result<Search> {
    let workers = paired_workers(store);
    if workers.is_empty() {
        return Ok(Search::default());
    }
    let seen_path = seen::path().ok();
    let seen = load_seen(&seen_path);
    let checks = SpotChecks::new();
    let heard_and_answering = |found: &[Found]| {
        workers.iter().all(|(id, name)| {
            let Some(spot) = seen.spot(id) else {
                return false;
            };
            let announced = found.iter().any(|f| {
                f.mode == Mode::Serve
                    && f.id == *id
                    && f.port == spot.port
                    && f.addresses.iter().any(|a| a.to_string() == spot.address)
            });
            announced && checks.answers((id, name), &spot, &seen_path)
        })
    };
    let found = browse(net, wait, SETTLE, heard_and_answering)?;
    // A note the handshake disproved is gone from the file by now.
    let seen = load_seen(&seen_path);
    let lookup = Lookup {
        store,
        arch: std::env::consts::ARCH,
        seen: &seen,
        seed: random_seed(),
    };
    Ok(match_found(&lookup, &found))
}

fn load_seen(path: &Option<PathBuf>) -> Seen {
    path.as_ref().map(|p| seen::load(p)).unwrap_or_default()
}

/// The pinned handshakes made at remembered addresses, once each.
struct SpotChecks {
    probe: Probe,
    done: RefCell<Vec<(DeviceId, bool)>>,
}

impl SpotChecks {
    fn new() -> Self {
        SpotChecks {
            probe: Probe {
                arch: std::env::consts::ARCH,
                limit_micros: super::address::limit_from_env(),
            },
            done: RefCell::new(Vec::new()),
        }
    }

    /// Whether the worker passes the pinned handshake at `spot`. A failure
    /// drops the note.
    fn answers(
        &self,
        (id, name): (&DeviceId, &str),
        spot: &Spot,
        seen_path: &Option<PathBuf>,
    ) -> bool {
        let known = self
            .done
            .borrow()
            .iter()
            .find(|(d, _)| d == id)
            .map(|(_, a)| *a);
        if let Some(answered) = known {
            return answered;
        }
        let at = candidate(name, id, spot, std::env::consts::ARCH);
        let answered = self.probe.verdict(&at).state == State::Admitted;
        if let (false, Some(path)) = (answered, seen_path) {
            let _ = seen::forget(path, id);
        }
        self.done.borrow_mut().push((*id, answered));
        answered
    }
}

/// True when this machine has paired a worker, so a search can find one.
pub fn has_paired_workers(store: &TrustStore) -> bool {
    !paired_workers(store).is_empty()
}
