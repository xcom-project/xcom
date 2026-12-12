//! Discovery and admission: who may work for xcom, and which of them do.
//!
//! A worker source names the candidates. Each one is checked in this
//! order, cheapest first. For SSH, check the source's facts, TCP connect
//! time, existing SSH reach, then the admission cache or `xcom doctor`.
//! For TLS, check pairing first, then reuse a cached pass for the listed
//! endpoint or time the connection before a TLS probe.

pub mod address;
pub mod admission;
pub mod auto;
pub mod reach;
pub mod reference;
pub mod report;
pub mod source;
pub mod tries;

pub use crate::seen;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use self::address::Choice;
use self::admission::{Entry, Identity, Outcome, TlsRoute};
use self::reach::Reach;
use self::source::Candidate;
use crate::device::{self, DeviceId, DeviceKey};
use crate::remote::Target;
use crate::ssh::{Endpoint, WorkerUser};
use crate::tls::TlsEndpoint;
use crate::trust::{Role, TrustStore};
use crate::{doctor, fingerprint, remote, tls};

/// Whether a run may rely on the admission cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    Use,
    /// `--refresh`: run the checks again whatever the cache holds.
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum State {
    #[serde(rename = "admitted")]
    Admitted,
    #[serde(rename = "too far")]
    TooFar,
    #[serde(rename = "no reach")]
    NoReach,
    #[serde(rename = "no key")]
    NoKey,
    #[serde(rename = "doctor failed")]
    DoctorFailed,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Admitted => "admitted",
            State::TooFar => "too far",
            State::NoReach => "no reach",
            State::NoKey => "no key",
            State::DoctorFailed => "doctor failed",
        }
    }
}

/// What the checks found for one candidate.
#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    pub name: String,
    pub state: State,
    pub reason: String,
    /// The address xcom would use: the lowest connect time.
    pub address: Option<String>,
    pub connect_us: Option<u64>,
    /// Thread speed against home's from the reference compile.
    pub speed: Option<f64>,
    /// Seconds since the admission this verdict came from, when it came
    /// from the cache and not from a doctor run now.
    pub cached_for_secs: Option<u64>,
    #[serde(skip)]
    pub route: Option<Route>,
    #[serde(skip)]
    tls_retry: Option<TlsRetry>,
}

/// How a run reaches an admitted worker.
#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    Ssh(Target),
    Tls(TlsEndpoint),
}

/// A worker that passed admission, ready for `xcom run`.
#[derive(Debug, Clone, PartialEq)]
pub struct Admitted {
    pub name: String,
    pub route: Route,
    pub speed: Option<f64>,
    pub(crate) tls_retry: Option<TlsRetry>,
}

/// The original inputs for rechecking a failed cached TLS route.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TlsRetry {
    candidate: Candidate,
    home: Home,
}

impl TlsRetry {
    pub(crate) fn readmit(&self) -> Result<Verdict> {
        judge_late_tls(&self.home, &self.candidate, CachePolicy::Ignore)
    }
}

impl Verdict {
    pub fn admitted(&self) -> Option<Admitted> {
        match (self.state, &self.route) {
            (State::Admitted, Some(route)) => Some(Admitted {
                name: self.name.clone(),
                route: route.clone(),
                speed: self.speed,
                tls_retry: self.tls_retry.clone(),
            }),
            _ => None,
        }
    }

    fn of(candidate: &Candidate) -> Self {
        Verdict {
            name: candidate.name.clone(),
            state: State::Admitted,
            reason: String::new(),
            address: None,
            connect_us: None,
            speed: None,
            cached_for_secs: None,
            route: None,
            tls_retry: None,
        }
    }
}

/// Where the candidates come from.
pub enum Candidates<'a> {
    /// The output of a worker source command.
    Command(&'a str),
    /// Already found, for example by mDNS (`auto`).
    Given(Vec<Candidate>),
}

pub struct Request<'a> {
    pub source: Candidates<'a>,
    /// Holds the session's `known_hosts`, written from the source's keys.
    pub dir: &'a Path,
    pub cache: CachePolicy,
}

/// What home contributes to every admission.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Home {
    arch: &'static str,
    binary: String,
    toolchain: String,
}

impl Home {
    fn gather() -> Result<Self> {
        Self::from_versions(&fingerprint::local())
    }

    pub(crate) fn from_versions(versions: &BTreeMap<String, String>) -> Result<Self> {
        Ok(Home {
            arch: std::env::consts::ARCH,
            binary: remote::own_binary_hash()?,
            toolchain: toolchain_hash(versions),
        })
    }

    fn tls_identity(&self, id: DeviceId) -> Identity {
        Identity {
            host_key: format!("device:{id}"),
            binary: self.binary.clone(),
            toolchain: self.toolchain.clone(),
        }
    }
}

/// Whitespace, line breaks included, collapsed to single spaces, and every
/// other control character dropped: a reason is one line in a table, and some
/// of its text comes from a machine that is not this one. An escape sequence
/// must not reach the terminal.
pub fn one_line(text: &str) -> String {
    let printable: String = text
        .chars()
        .map(|c| match c.is_control() && !c.is_whitespace() {
            true => '\u{0}',
            false => c,
        })
        .filter(|c| *c != '\u{0}')
        .collect();
    printable.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A fingerprint of home's tool versions; any change voids the admissions.
pub fn toolchain_hash(versions: &BTreeMap<String, String>) -> String {
    let mut hash = Sha256::new();
    for (tool, version) in versions {
        hash.update(format!("{tool}\n{version}\n"));
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// A candidate that failed a check: the state and the reason.
type Refusal = (State, String);

/// Judges every candidate of the source. A source that cannot run or gives
/// bad output is an error; a candidate that fails a check is a verdict.
pub fn resolve(request: &Request) -> Result<Vec<Verdict>> {
    match &request.source {
        Candidates::Command(command) => {
            let listing = source::fetch(command)?;
            judge_source(&listing.workers, request.dir, request.cache)
        }
        Candidates::Given(found) => judge_discovered(found, request.dir, request.cache),
    }
}

/// Judges a batch of candidates from a worker source, appending any ssh host
/// keys to `dir/known_hosts` and updating the admission cache.
pub fn judge_source(
    candidates: &[Candidate],
    dir: &Path,
    cache: CachePolicy,
) -> Result<Vec<Verdict>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let known_hosts = append_known_hosts(dir, candidates)?;
    let cache_path = admission::cache_path()?;
    let judge = Judge::new(known_hosts, cache, &cache_path)?;
    Ok(candidates.iter().map(|c| judge.judge(c)).collect())
}

/// Judges one late TLS candidate from a pending source without touching
/// `known_hosts`. Concurrent calls record their outcomes independently.
pub(crate) fn judge_late_tls(
    home: &Home,
    candidate: &Candidate,
    cache_policy: CachePolicy,
) -> Result<Verdict> {
    let cache_path = admission::cache_path()?;
    let checks = TlsChecks {
        home,
        cache_policy,
        cache_path: &cache_path,
        now: admission::now(),
        limit_micros: address::limit_from_env(),
    };
    Ok(judge_candidate(candidate, |verdict| {
        checks.examine(candidate, verdict)
    }))
}

fn judge_candidate(
    candidate: &Candidate,
    examine: impl FnOnce(&mut Verdict) -> Result<(), Refusal>,
) -> Verdict {
    let mut verdict = Verdict::of(candidate);
    if let Err((state, reason)) = examine(&mut verdict) {
        verdict.state = state;
        verdict.reason = reason;
    }
    verdict.reason = one_line(&verdict.reason);
    verdict
}

struct TlsChecks<'a> {
    home: &'a Home,
    cache_policy: CachePolicy,
    cache_path: &'a Path,
    now: u64,
    limit_micros: u64,
}

impl TlsChecks<'_> {
    fn examine(&self, candidate: &Candidate, verdict: &mut Verdict) -> Result<(), Refusal> {
        let Some(port) = candidate.tls() else {
            return Err((
                State::NoKey,
                "a worker that joins after the start must be a TLS worker".to_string(),
            ));
        };
        let id = tls_precheck_for(self.home.arch, candidate)?;
        self.admit_tls_cached(candidate, (port, id), verdict, || {
            nearest_for(self.limit_micros, candidate, port)
        })
    }

    fn admit_tls_cached(
        &self,
        candidate: &Candidate,
        (port, id): (u16, DeviceId),
        verdict: &mut Verdict,
        nearest: impl FnOnce() -> Result<address::Timing, Refusal>,
    ) -> Result<(), Refusal> {
        let identity = self.home.tls_identity(id);
        let cache =
            (self.cache_policy == CachePolicy::Use).then(|| admission::load(self.cache_path));
        let cached = cache
            .as_ref()
            .and_then(|cache| cache.lookup(&candidate.name, &identity, self.now))
            .and_then(|entry| {
                let route = entry.tls_route.as_ref()?;
                (route.port == port
                    && route.connect_us <= self.limit_micros
                    && candidate.addresses.contains(&route.address))
                .then_some((entry, route))
            });
        // A cached pass has already cleared the RTT gate for this endpoint.
        // Starting the session still checks the pin and the worker's Hello.
        let timing = match cached {
            Some((entry, route)) if matches!(entry.outcome, Outcome::Pass { .. }) => {
                address::Timing {
                    address: route.address.clone(),
                    micros: Some(route.connect_us),
                }
            }
            _ => nearest()?,
        };
        let endpoint = TlsEndpoint {
            host: timing.address,
            port,
            pin: Some(id),
        };
        verdict.address = Some(endpoint.host.clone());
        verdict.connect_us = timing.micros;
        let outcome = match cached {
            Some((entry, route)) if route.address == endpoint.host => {
                verdict.cached_for_secs = Some(self.now.saturating_sub(entry.at));
                entry.outcome.clone()
            }
            _ => {
                let outcome = match tls_probe(&endpoint) {
                    Ok(()) => Outcome::Pass { speed: None },
                    Err(reason) => Outcome::Fail { reason },
                };
                let mut entry = Entry::new(identity, outcome.clone(), self.now);
                entry.tls_route = timing.micros.map(|connect_us| TlsRoute {
                    address: endpoint.host.clone(),
                    port,
                    connect_us,
                });
                record_admission(self.cache_path, &candidate.name, entry);
                outcome
            }
        };
        verdict.route = Some(Route::Tls(endpoint));
        match outcome {
            Outcome::Pass { speed } => {
                verdict.speed = speed;
                if verdict.cached_for_secs.is_some() {
                    verdict.tls_retry = Some(TlsRetry {
                        candidate: candidate.clone(),
                        home: self.home.clone(),
                    });
                }
                verdict.reason = format!("over TLS as device {}", id.short());
                Ok(())
            }
            Outcome::Fail { reason } => Err((State::DoctorFailed, reason)),
        }
    }
}

fn record_admission(path: &Path, name: &str, entry: Entry) {
    if let Err(e) = admission::record_in_file(path, name, entry) {
        eprintln!("xcom: cannot keep the admissions: {e:#}");
    }
}

fn judge_discovered(
    candidates: &[Candidate],
    dir: &Path,
    cache: CachePolicy,
) -> Result<Vec<Verdict>> {
    let known_hosts = append_known_hosts(dir, candidates)?;
    let cache_path = admission::cache_path()?;
    let judge = Judge::new(known_hosts, cache, &cache_path)?;
    Ok(judge.discovered(candidates))
}

fn append_known_hosts(dir: &Path, candidates: &[Candidate]) -> Result<PathBuf> {
    use std::io::Write;
    let path = dir.join("known_hosts");
    let text = source::known_hosts_text(candidates);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    if !text.is_empty() {
        file.write_all(text.as_bytes())
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(path)
}

/// Everything fixed for one pass over the candidates.
struct Judge<'a> {
    home: Home,
    known_hosts: PathBuf,
    cache_policy: CachePolicy,
    limit_micros: u64,
    now: u64,
    cache_path: &'a Path,
}

/// How a candidate is logged in to, and what its admission rests on.
struct Access {
    endpoint: Endpoint,
    user: WorkerUser,
    identity: Identity,
}

impl<'a> Judge<'a> {
    fn new(known_hosts: PathBuf, cache_policy: CachePolicy, cache_path: &'a Path) -> Result<Self> {
        Ok(Judge {
            home: Home::gather()?,
            known_hosts,
            cache_policy,
            limit_micros: address::limit_from_env(),
            now: admission::now(),
            cache_path,
        })
    }

    /// Judges candidates found by mDNS, which come as several for one worker:
    /// one for each address of each record. They are tried by `tries`, which
    /// reads and writes no cache; the verdict is one for each worker.
    fn discovered(&self, candidates: &[Candidate]) -> Vec<Verdict> {
        let probe = tries::Probe {
            arch: self.home.arch,
            limit_micros: self.limit_micros,
        };
        let mut workers: Vec<(String, Vec<Candidate>)> = Vec::new();
        for candidate in candidates {
            match workers.iter_mut().find(|(name, _)| *name == candidate.name) {
                Some((_, list)) => list.push(candidate.clone()),
                None => workers.push((candidate.name.clone(), vec![candidate.clone()])),
            }
        }
        workers
            .into_iter()
            .map(|(_, list)| tries::try_worker(&probe, list))
            .collect()
    }

    fn judge(&self, candidate: &Candidate) -> Verdict {
        judge_candidate(candidate, |verdict| self.examine(candidate, verdict))
    }

    fn examine(&self, candidate: &Candidate, verdict: &mut Verdict) -> Result<(), Refusal> {
        if candidate.tls().is_some() {
            return TlsChecks {
                home: &self.home,
                cache_policy: self.cache_policy,
                cache_path: self.cache_path,
                now: self.now,
                limit_micros: self.limit_micros,
            }
            .examine(candidate, verdict);
        }
        let (user, key) = self.precheck(candidate)?;
        let nearest = self.nearest_address(candidate, candidate.ssh_port)?;
        verdict.address = Some(nearest.address.clone());
        verdict.connect_us = nearest.micros;
        let (endpoint, reach) = self.reach_endpoint(candidate, &nearest.address)?;
        verdict.route = Some(Route::Ssh(Target {
            endpoint: endpoint.clone(),
            user,
        }));
        let identity = Identity {
            host_key: key,
            binary: self.home.binary.clone(),
            toolchain: self.home.toolchain.clone(),
        };
        let access = Access {
            endpoint,
            user,
            identity,
        };
        let admission = self.admission_of(candidate, &access);
        verdict.cached_for_secs = admission.cached_for_secs;
        match admission.outcome {
            Outcome::Pass { speed } => {
                verdict.speed = speed;
                verdict.reason = reach_note(&reach);
                Ok(())
            }
            Outcome::Fail { reason } => Err((State::DoctorFailed, reason)),
        }
    }

    /// What the source alone says: the worker account, the architecture
    /// and the host key.
    fn precheck(&self, candidate: &Candidate) -> Result<(WorkerUser, String), Refusal> {
        let user = candidate
            .worker_user()
            .map_err(|why| (State::DoctorFailed, why))?;
        if candidate.arch != self.home.arch {
            return Err((
                State::DoctorFailed,
                format!(
                    "architecture {}, home is {}: proc-macros and output would differ",
                    candidate.arch, self.home.arch
                ),
            ));
        }
        let key = candidate.key().ok_or_else(|| {
            (
                State::NoKey,
                "the source gives no host key, and a sourced worker is never trusted on first use"
                    .to_string(),
            )
        })?;
        Ok((user, key.to_string()))
    }

    /// The address with the lowest connect time, or why none will do.
    fn nearest_address(
        &self,
        candidate: &Candidate,
        port: u16,
    ) -> Result<address::Timing, Refusal> {
        nearest_for(self.limit_micros, candidate, port)
    }

    fn reach_endpoint(
        &self,
        candidate: &Candidate,
        address: &str,
    ) -> Result<(Endpoint, Reach), Refusal> {
        let mut endpoint = Endpoint {
            host: address.to_string(),
            known_hosts: self.known_hosts.clone(),
            control_path: None,
            login: Some(candidate.login.clone()),
            port: Some(candidate.ssh_port),
        };
        let reach = reach::find(&candidate.name, &endpoint).map_err(|why| (State::NoReach, why))?;
        if let Reach::Master(socket) = &reach {
            endpoint.control_path = Some(socket.clone());
        }
        Ok((endpoint, reach))
    }

    /// The cache's answer while it holds, else a doctor run, which is kept.
    fn admission_of(&self, candidate: &Candidate, access: &Access) -> Admission {
        let name = &candidate.name;
        if self.cache_policy == CachePolicy::Use {
            let cache = admission::load(self.cache_path);
            if let Some(entry) = cache.lookup(name, &access.identity, self.now) {
                return Admission {
                    outcome: entry.outcome.clone(),
                    cached_for_secs: Some(self.now.saturating_sub(entry.at)),
                };
            }
        }
        let outcome = doctor_outcome(&access.endpoint, access.user);
        let entry = Entry::new(access.identity.clone(), outcome.clone(), self.now);
        record_admission(self.cache_path, name, entry);
        Admission {
            outcome,
            cached_for_secs: None,
        }
    }
}

/// A judgment of the worker, and how old it is when the cache gave it.
struct Admission {
    outcome: Outcome,
    cached_for_secs: Option<u64>,
}

fn reach_note(reach: &Reach) -> String {
    match reach {
        Reach::Master(socket) => format!("over the master {}", socket.display()),
        Reach::Agent => "through the ssh agent".to_string(),
    }
}

/// The source's facts about a TLS worker: its architecture, and a device ID
/// that is paired as a worker.
fn tls_precheck_for(home_arch: &str, candidate: &Candidate) -> Result<DeviceId, Refusal> {
    if candidate.arch != home_arch {
        return Err((
            State::DoctorFailed,
            format!(
                "architecture {}, home is {}: proc-macros and output would differ",
                candidate.arch, home_arch
            ),
        ));
    }
    let text = candidate
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let text = text.ok_or_else(|| {
        (
            State::NoKey,
            "the source gives a TLS port but no device ID".to_string(),
        )
    })?;
    let id: DeviceId = text.parse().map_err(|e| {
        (
            State::NoKey,
            format!("the source's device ID is not valid: {e}"),
        )
    })?;
    let store = crate::trust::store_path().map_err(|e| (State::NoKey, format!("{e:#}")))?;
    let paired = TrustStore::load(&store).map_err(|e| (State::NoKey, format!("{e:#}")))?;
    match paired.find(&id).is_some_and(|p| p.can(Role::Worker)) {
        true => Ok(id),
        false => Err((
            State::NoKey,
            format!("device {id} is not paired as a worker; pair it: xcom trust add {id} --name {} --role worker", candidate.name),
        )),
    }
}

/// The address with the lowest connect time, or why none will do.
fn nearest_for(
    limit_micros: u64,
    candidate: &Candidate,
    port: u16,
) -> Result<address::Timing, Refusal> {
    nearest_for_with(
        limit_micros,
        candidate,
        port,
        |deadline| address::measure(&candidate.addresses, port, deadline),
        std::thread::sleep,
    )
}

fn nearest_for_with(
    limit_micros: u64,
    candidate: &Candidate,
    port: u16,
    measure_round: impl FnMut(Instant) -> Vec<address::Timing>,
    pause: impl FnMut(std::time::Duration),
) -> Result<address::Timing, Refusal> {
    match address::choose_with_retries(limit_micros, measure_round, pause) {
        Choice::Near(timing) => Ok(timing),
        Choice::Far(timing) => Err((
            State::TooFar,
            format!(
                "{} to {}, the limit is {}",
                address::show(timing.micros.unwrap_or(0)),
                timing.address,
                address::show(limit_micros)
            ),
        )),
        Choice::Silent => Err((
            State::NoReach,
            format!(
                "nothing answers on port {} at {}",
                port,
                candidate.addresses.join(", ")
            ),
        )),
    }
}

/// Starts a plain agent over TLS and reads its Hello.
fn tls_probe(endpoint: &TlsEndpoint) -> Result<(), String> {
    tls_probe_within(endpoint, tls::SETUP_TIMEOUT)
}

/// Gives the dial and the subsequent Hello read their own `setup` windows.
fn tls_probe_within(endpoint: &TlsEndpoint, setup: std::time::Duration) -> Result<(), String> {
    let run = || -> Result<()> {
        let (key, _) = DeviceKey::load_or_create(&device::key_path()?)?;
        let identity = tls::Identity::new(&key)?;
        crate::probe::hello_within(&identity, &crate::trust::store_path()?, endpoint, setup)
            .map(drop)
    };
    run().map_err(|e| format!("{e:#}"))
}

fn doctor_outcome(endpoint: &Endpoint, user: WorkerUser) -> Outcome {
    let found = doctor::admit(endpoint, user);
    match found.first_failure() {
        Some(reason) => Outcome::Fail { reason },
        None if found.ok() => Outcome::Pass { speed: found.speed },
        None => Outcome::Fail {
            reason: "a check did not run".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cached_late_tls_worker_skips_rtt_measurement() {
        use std::cell::Cell;

        let dir = crate::private_dir::PrivateDir::create("late-admission-cache").unwrap();
        let cache_path = dir.path().join("workers.json");
        let home = Home {
            arch: std::env::consts::ARCH,
            binary: "binary".into(),
            toolchain: "toolchain".into(),
        };
        let device = crate::device::DeviceKey::generate().unwrap().id();
        let candidate = source::Candidate {
            name: "late".into(),
            addresses: vec!["127.0.0.1".into()],
            ssh_port: 22,
            login: String::new(),
            worker_account: String::new(),
            host_key: None,
            arch: home.arch.into(),
            device_id: Some(device.to_string()),
            tls_port: Some(7620),
        };
        let mut entry = Entry::new(
            home.tls_identity(device),
            Outcome::Pass { speed: None },
            100,
        );
        entry.tls_route = Some(TlsRoute {
            address: candidate.addresses[0].clone(),
            port: 7620,
            connect_us: 500,
        });
        admission::record_in_file(&cache_path, &candidate.name, entry).unwrap();

        let measured = Cell::new(0);
        let judge = |cache_policy, limit_micros| {
            let checks = TlsChecks {
                home: &home,
                cache_policy,
                cache_path: &cache_path,
                now: 110,
                limit_micros,
            };
            judge_candidate(&candidate, |verdict| {
                checks.admit_tls_cached(&candidate, (7620, device), verdict, || {
                    measured.set(measured.get() + 1);
                    Err((State::TooFar, "jitter".into()))
                })
            })
        };
        let cached = judge(CachePolicy::Use, 1000);
        assert_eq!(measured.get(), 0);
        assert_eq!(cached.cached_for_secs, Some(10));
        assert_eq!(cached.connect_us, Some(500));
        assert_eq!(
            cached.admitted().map(|worker| worker.route),
            Some(Route::Tls(TlsEndpoint {
                host: "127.0.0.1".into(),
                port: 7620,
                pin: Some(device),
            })),
        );
        assert_eq!(judge(CachePolicy::Use, 499).state, State::TooFar);
        assert_eq!(judge(CachePolicy::Ignore, 1000).state, State::TooFar);
        assert_eq!(measured.get(), 2);
    }

    #[test]
    fn the_toolchain_hash_follows_every_tool_version() {
        let rustc = |v: &str| BTreeMap::from([("rustc".to_string(), v.to_string())]);
        assert_eq!(
            toolchain_hash(&rustc("1.99.1")),
            toolchain_hash(&rustc("1.99.1"))
        );
        assert_ne!(
            toolchain_hash(&rustc("1.99.1")),
            toolchain_hash(&rustc("1.99.2"))
        );
        assert_ne!(
            toolchain_hash(&rustc("1.99.1")),
            toolchain_hash(&BTreeMap::new())
        );
    }

    #[test]
    fn a_reason_is_one_line() {
        assert_eq!(
            one_line("bwrap: not found\r\n  (exit 127)\n"),
            "bwrap: not found (exit 127)"
        );
    }

    #[test]
    fn only_an_admitted_verdict_with_a_target_is_a_worker() {
        let candidate = source::parse(
            br#"{"workers":[{"name":"z","addresses":["h"],"login":"l","worker_account":"agents","host_key":"k","arch":"x86_64"}],"pending":false}"#,
        )
        .unwrap()
        .workers
        .remove(0);
        let mut verdict = Verdict::of(&candidate);
        assert!(verdict.admitted().is_none());
        verdict.route = Some(Route::Ssh(Target {
            endpoint: Endpoint {
                host: "h".into(),
                known_hosts: "/k".into(),
                control_path: None,
                login: Some("l".into()),
                port: Some(22),
            },
            user: WorkerUser::Agents,
        }));
        assert_eq!(verdict.admitted().map(|a| a.name), Some("z".to_string()));
        verdict.state = State::TooFar;
        assert!(verdict.admitted().is_none());
    }

    #[test]
    fn a_reason_holds_no_control_character() {
        assert_eq!(one_line("a\u{1b}[2Jb\u{7}\r\nc\td"), "a[2Jb c d");
    }

    fn timing(address: &str, micros: Option<u64>) -> address::Timing {
        address::Timing {
            address: address.into(),
            micros,
        }
    }

    fn run_nearest_rounds(
        rounds: Vec<Vec<address::Timing>>,
    ) -> (
        Result<address::Timing, Refusal>,
        usize,
        Vec<std::time::Duration>,
    ) {
        let candidate = source::Candidate {
            name: "w".into(),
            addresses: vec!["10.0.0.2".into()],
            ssh_port: 22,
            login: String::new(),
            worker_account: String::new(),
            host_key: None,
            arch: std::env::consts::ARCH.into(),
            device_id: None,
            tls_port: Some(7620),
        };
        let mut iter = rounds.into_iter();
        let mut calls = 0;
        let mut pauses = Vec::new();
        let result = nearest_for_with(
            address::LIMIT_MICROS,
            &candidate,
            7620,
            |_| {
                calls += 1;
                iter.next().expect("unexpected extra RTT round")
            },
            |delay| pauses.push(delay),
        );
        (result, calls, pauses)
    }

    #[test]
    fn a_transient_far_spike_passes_when_a_retry_round_is_near() {
        let (result, calls, pauses) = run_nearest_rounds(vec![
            vec![timing("10.0.0.2", Some(3_400))],
            vec![timing("10.0.0.2", Some(400))],
        ]);
        assert_eq!(result, Ok(timing("10.0.0.2", Some(400))));
        assert_eq!(calls, 2);
        assert_eq!(pauses, vec![std::time::Duration::from_millis(100)]);
    }

    #[test]
    fn a_worker_that_stays_far_reports_the_best_reading_across_rounds() {
        let (result, calls, pauses) = run_nearest_rounds(vec![
            vec![timing("10.0.0.2", Some(3_400))],
            vec![timing("10.0.0.2", Some(3_100))],
            vec![timing("10.0.0.2", Some(2_900))],
        ]);
        assert_eq!(
            result,
            Err((
                State::TooFar,
                "2.9 ms to 10.0.0.2, the limit is 1.0 ms".to_string(),
            )),
        );
        assert_eq!(calls, 3);
        assert_eq!(
            pauses,
            vec![
                std::time::Duration::from_millis(100),
                std::time::Duration::from_millis(250),
            ],
        );
    }

    #[test]
    fn a_silent_worker_is_not_retried() {
        let (result, calls, pauses) = run_nearest_rounds(vec![vec![timing("10.0.0.2", None)]]);
        assert_eq!(
            result,
            Err((
                State::NoReach,
                "nothing answers on port 7620 at 10.0.0.2".to_string(),
            )),
        );
        assert_eq!(calls, 1);
        assert!(pauses.is_empty());
    }
}
