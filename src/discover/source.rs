//! The worker source: a command that prints who may work for xcom. xcom
//! does not read a host registry itself; an adapter does.

use std::collections::HashSet;
use std::fmt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use anyhow::{bail, Context, Result};
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::ssh::{self, WorkerUser};

pub const SOURCE_ENV: &str = "XCOM_WORKER_SOURCE";

/// One worker the source offers. The source's JSON is
/// `{"workers": [Candidate, ...], "pending": bool}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub name: String,
    /// Tried in order of connect time; any host name or IP address.
    pub addresses: Vec<String>,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    /// The ssh login. Not needed for a TLS worker.
    #[serde(default)]
    pub login: String,
    /// The account that runs placed processes: `agents`, or the login itself.
    /// A TLS worker runs them as whoever runs `xcom serve`.
    #[serde(default)]
    pub worker_account: String,
    /// `ssh-ed25519 AAAA...`. Without it the worker is not admitted.
    #[serde(default)]
    pub host_key: Option<String>,
    pub arch: String,
    /// The worker's device ID. With `tls_port`, the worker is reached over
    /// TLS and this is the one device it must be.
    #[serde(default)]
    pub device_id: Option<String>,
    /// The port where `xcom serve` listens. Present: a TLS worker.
    #[serde(default)]
    pub tls_port: Option<u16>,
}

fn default_ssh_port() -> u16 {
    22
}

/// What a worker source prints: its candidates, and whether more may follow.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub workers: Vec<Candidate>,
    pub pending: bool,
}

const EXPECTED_SHAPE: &str = "expected {\"workers\": [{name, addresses, ssh_port, login, worker_account, host_key, arch, device_id, tls_port}], \"pending\": true|false}";
const MISSING_PENDING: &str = "the worker source's answer has no \"pending\" field; a source must print \"pending\": false when its list is final, or true when more workers may follow";

/// Starts the source with `sh -c` in its own process group, so the caller can
/// kill the shell and anything it started on shutdown.
pub fn spawn(command: &str) -> Result<Child> {
    Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0)
        .spawn()
        .with_context(|| format!("cannot run the worker source `{command}`"))
}

/// Checks a finished source process's status and parses its stdout.
pub fn finish(command: &str, status: ExitStatus, stdout: &[u8]) -> Result<Listing> {
    if !status.success() {
        bail!("the worker source `{command}` failed ({status}); run it by hand to see why");
    }
    parse(stdout).with_context(|| format!("the worker source `{command}` gave bad output"))
}

/// Runs the source with `sh -c` and reads its listing.
pub fn fetch(command: &str) -> Result<Listing> {
    let out = Command::new("sh")
        .args(["-c", command])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("cannot run the worker source `{command}`"))?;
    finish(command, out.status, &out.stdout)
}

#[derive(Deserialize)]
struct RawListing {
    #[serde(default)]
    workers: Option<serde_json::Value>,
    #[serde(default)]
    pending: Option<serde_json::Value>,
}

/// Validates that no JSON object anywhere in a source answer repeats a key.
struct NoDuplicateKeys;

impl<'de> Deserialize<'de> for NoDuplicateKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct NoDupVisitor;

        impl<'de> Visitor<'de> for NoDupVisitor {
            type Value = NoDuplicateKeys;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value without duplicate keys")
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_i64<E>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_u64<E>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_f64<E>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_str<E>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(NoDuplicateKeys)
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<NoDuplicateKeys>()?.is_some() {}
                Ok(NoDuplicateKeys)
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom(format!("duplicate key \"{key}\"")));
                    }
                    let _ = map.next_value::<NoDuplicateKeys>()?;
                }
                Ok(NoDuplicateKeys)
            }
        }

        deserializer.deserialize_any(NoDupVisitor)
    }
}

fn first_non_space(json: &[u8]) -> Option<u8> {
    json.iter().copied().find(|b| !b.is_ascii_whitespace())
}

pub fn parse(json: &[u8]) -> Result<Listing> {
    if let Err(e) = serde_json::from_slice::<NoDuplicateKeys>(json) {
        if e.is_data() {
            return Err(e.into());
        }
        return Err(e).context(EXPECTED_SHAPE);
    }
    if first_non_space(json) != Some(b'{') {
        bail!("{MISSING_PENDING}");
    }
    let raw: RawListing = serde_json::from_slice(json).context(EXPECTED_SHAPE)?;
    let Some(pending) = raw.pending.and_then(|v| v.as_bool()) else {
        bail!("{MISSING_PENDING}");
    };
    let workers: Vec<Candidate> =
        serde_json::from_value(raw.workers.context(EXPECTED_SHAPE)?).context(EXPECTED_SHAPE)?;
    for candidate in &workers {
        candidate.validate()?;
    }
    let mut names: Vec<&str> = workers.iter().map(|c| c.name.as_str()).collect();
    names.sort_unstable();
    if let Some(pair) = names.windows(2).find(|p| p[0] == p[1]) {
        bail!("worker '{}' appears twice", pair[0]);
    }
    Ok(Listing { workers, pending })
}

impl Candidate {
    /// The name becomes a file name in the socket directory, so it holds
    /// no path separator; every word that reaches ssh is one ssh cannot
    /// read as an option.
    fn validate(&self) -> Result<()> {
        let name_ok = !self.name.is_empty()
            && !self.name.starts_with('.')
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !name_ok {
            bail!("'{}' is not a worker name", self.name);
        }
        if self.addresses.is_empty() {
            bail!("worker '{}' has no address", self.name);
        }
        for address in &self.addresses {
            ssh::check_host(address).with_context(|| format!("worker '{}'", self.name))?;
        }
        if self.tls_port.is_some() {
            return Ok(());
        }
        ssh::check_host(&self.login).with_context(|| format!("worker '{}' login", self.name))?;
        Ok(())
    }

    /// The device ID and port of a TLS worker, when the source gives a port.
    pub fn tls(&self) -> Option<u16> {
        self.tls_port
    }

    /// True when the source gives both a TLS port and a non-empty device ID.
    pub fn is_tls_worker(&self) -> bool {
        self.tls_port.is_some()
            && self
                .device_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
    }

    /// The account that runs placed processes, or why xcom cannot use it.
    pub fn worker_user(&self) -> Result<WorkerUser, String> {
        match self.worker_account.as_str() {
            "agents" => Ok(WorkerUser::Agents),
            account if account == self.login => Ok(WorkerUser::Login),
            other => Err(format!(
                "worker account '{other}' is neither agents nor the ssh login '{}'",
                self.login
            )),
        }
    }

    /// The source's key, or nothing when it gave none or an empty one.
    pub fn key(&self) -> Option<&str> {
        self.host_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
    }
}

/// `known_hosts` lines for every candidate that has a key, one per address.
/// ssh looks a non-default port up as `[address]:port`.
pub fn known_hosts_text(candidates: &[Candidate]) -> String {
    let mut text = String::new();
    for candidate in candidates.iter().filter(|c| c.tls_port.is_none()) {
        let Some(key) = candidate.key() else { continue };
        for address in &candidate.addresses {
            match candidate.ssh_port {
                22 => text.push_str(&format!("{address} {key}\n")),
                port => text.push_str(&format!("[{address}]:{port} {key}\n")),
            }
        }
    }
    text
}

/// Where a source command can come from, strongest first.
#[derive(Default)]
pub struct Settings {
    pub flag: Option<String>,
    pub env: Option<String>,
    pub config: Option<String>,
}

/// The source command: the flag, else the environment, else the config file.
pub fn pick(settings: Settings) -> Option<String> {
    [settings.flag, settings.env, settings.config]
        .into_iter()
        .flatten()
        .map(|c| c.trim().to_string())
        .find(|c| !c.is_empty())
}

/// `$XDG_CONFIG_HOME/xcom/config.json`, or `~/.config/xcom/config.json`.
pub fn config_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(base.join("xcom/config.json"))
}

/// The `worker_source` of the config file. A missing file is no setting.
pub fn from_config(path: &Path) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Config {
        worker_source: Option<String>,
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let config: Config = serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is not {{\"worker_source\": \"COMMAND\"}}",
            path.display()
        )
    })?;
    Ok(config.worker_source)
}

/// The source command in force, or none: then only `--workers` names workers.
pub fn configured(flag: Option<String>) -> Result<Option<String>> {
    let env = std::env::var(SOURCE_ENV).ok();
    let config = match config_path() {
        Some(path) => from_config(&path)?,
        None => None,
    };
    Ok(pick(Settings { flag, env, config }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = r#"{"workers":[{"name":"worker","addresses":["192.0.2.41","100.1.2.3"],
        "login":"user","worker_account":"agents","host_key":"ssh-ed25519 AAAAkey","arch":"x86_64"}],"pending":false}"#;

    #[test]
    fn a_source_gives_workers_with_the_default_port() {
        let listing = parse(ONE.as_bytes()).unwrap();
        assert!(!listing.pending);
        assert_eq!(listing.workers.len(), 1);
        assert_eq!(listing.workers[0].ssh_port, 22);
        assert_eq!(listing.workers[0].key(), Some("ssh-ed25519 AAAAkey"));
        assert_eq!(listing.workers[0].worker_user(), Ok(WorkerUser::Agents));
    }

    #[test]
    fn pending_is_checked_before_deserializing_workers() {
        for json in [r#"{"workers":[{}]}"#, r#"{"pending":0,"workers":[{}]}"#] {
            let err = parse(json.as_bytes()).unwrap_err();
            assert_eq!(format!("{err:#}"), MISSING_PENDING);
        }
    }

    #[test]
    fn pending_is_required_and_unknown_fields_are_ignored() {
        let pending = parse(br#"{"workers":[],"pending":true,"extra":1}"#).unwrap();
        assert!(pending.pending);
        assert!(pending.workers.is_empty());

        let done = parse(br#"{"workers":[],"pending":false}"#).unwrap();
        assert!(!done.pending);

        let err = parse(br#"{"workers":[]}"#).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("pending"), "{text}");

        for non_object in [
            b"[[],false]".as_slice(),
            b"[[],true]",
            b"null",
            b"false",
            b"42",
            br#"{"workers":[],"pending":"false"}"#,
        ] {
            let err = parse(non_object).unwrap_err();
            assert_eq!(format!("{err:#}"), MISSING_PENDING);
        }

        let with_extra = ONE.replace("\"arch\":\"x86_64\"", "\"arch\":\"x86_64\",\"cores\":8");
        let listing = parse(with_extra.as_bytes()).unwrap();
        assert!(!listing.pending);
        assert_eq!(listing.workers.len(), 1);
    }

    #[test]
    fn a_name_or_address_ssh_could_read_as_an_option_is_refused() {
        for bad in [
            ONE.replace("\"worker\"", "\"../worker\""),
            ONE.replace("192.0.2.41", "-oProxyCommand=x"),
            ONE.replace("\"user\"", "\"-l\""),
            ONE.replace("[\"192.0.2.41\",\"100.1.2.3\"]", "[]"),
        ] {
            assert!(parse(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn duplicate_keys_anywhere_in_a_source_answer_are_refused() {
        let cases = [
            (
                r#"{"workers":[],"pending":true,"pending":false}"#,
                "pending",
            ),
            (r#"{"workers":[],"workers":[],"pending":false}"#, "workers"),
            (
                r#"{"workers":[],"pending":true,"extra":1,"extra":2}"#,
                "extra",
            ),
            (
                r#"{"workers":[{"name":"w","addresses":["127.0.0.1"],"arch":"x86_64","tls_port":7620,"device_id":"a","device_id":"b"}],"pending":false}"#,
                "device_id",
            ),
            (
                r#"{"workers":[{"name":"w","addresses":["127.0.0.1"],"arch":"x86_64","tls_port":7620,"device_id":"a","extra":1,"extra":2}],"pending":false}"#,
                "extra",
            ),
            (
                r#"{"workers":[{"name":"w","addresses":["127.0.0.1"],"arch":"x86_64","tls_port":7620,"device_id":"a","meta":{"k":1,"k":2}}],"pending":false}"#,
                "k",
            ),
        ];
        for (input, key) in cases {
            let err = parse(input.as_bytes()).unwrap_err();
            let text = format!("{err:#}");
            assert!(
                text.contains("duplicate") && text.contains(key),
                "expected duplicate key error naming {key}, got: {text}"
            );
        }

        let padded = parse(b" \n\t {\"workers\":[],\"pending\":true}\n").unwrap();
        assert!(padded.pending);
        let padded_array = parse(b"  [[],false]").unwrap_err();
        assert_eq!(format!("{padded_array:#}"), MISSING_PENDING);
    }

    #[test]
    fn two_workers_of_one_name_are_refused() {
        let twice = ONE.replace("}]", "},{\"name\":\"worker\",\"addresses\":[\"h\"],\"login\":\"l\",\"worker_account\":\"agents\",\"arch\":\"x86_64\"}]");
        let err = parse(twice.as_bytes()).unwrap_err();
        assert!(format!("{err}").contains("twice"), "{err}");
    }

    #[test]
    fn the_worker_account_is_agents_or_the_login() {
        let mut c = parse(ONE.as_bytes()).unwrap().workers.remove(0);
        c.worker_account = "user".into();
        assert_eq!(c.worker_user(), Ok(WorkerUser::Login));
        c.worker_account = "root".into();
        assert!(c.worker_user().is_err());
    }

    #[test]
    fn known_hosts_has_a_line_per_address_and_none_without_a_key() {
        let mut keyed = parse(ONE.as_bytes()).unwrap().workers.remove(0);
        keyed.ssh_port = 2222;
        let mut keyless = keyed.clone();
        keyless.name = "t".into();
        keyless.host_key = Some("  ".into());
        let text = known_hosts_text(&[keyed, keyless]);
        assert_eq!(
            text,
            "[192.0.2.41]:2222 ssh-ed25519 AAAAkey\n[100.1.2.3]:2222 ssh-ed25519 AAAAkey\n"
        );
    }

    #[test]
    fn a_tls_worker_needs_no_ssh_login_and_has_no_known_hosts_line() {
        let tls = r#"{"workers":[{"name":"worker","addresses":["192.0.2.41"],
            "device_id":"X","tls_port":7620,"arch":"x86_64"}],"pending":false}"#;
        let workers = parse(tls.as_bytes()).unwrap().workers;
        assert_eq!(workers[0].tls(), Some(7620));
        assert_eq!(known_hosts_text(&workers), "");
        let no_login = ONE.replace("\"login\":\"user\",", "");
        assert!(parse(no_login.as_bytes()).is_err());
    }

    #[test]
    fn the_flag_beats_the_environment_beats_the_config() {
        let some = |s: &str| Some(s.to_string());
        let with = |flag, env, config| pick(Settings { flag, env, config });
        assert_eq!(with(some("a"), some("b"), some("c")), some("a"));
        assert_eq!(with(None, some("b"), some("c")), some("b"));
        assert_eq!(with(None, some(" "), some("c")), some("c"));
        assert_eq!(with(None, None, None), None);
    }

    #[test]
    fn a_missing_config_is_no_setting_and_a_bad_one_is_an_error() {
        let dir = crate::private_dir::PrivateDir::create("cfg").unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(from_config(&path).unwrap(), None);
        std::fs::write(&path, r#"{"worker_source":"host-src"}"#).unwrap();
        assert_eq!(from_config(&path).unwrap(), Some("host-src".into()));
        std::fs::write(&path, "worker_source = 1").unwrap();
        assert!(from_config(&path).is_err());
    }
}
