//! `xcom doctor HOST...`: one line per prerequisite of a worker, each
//! failure with its fix. It never trusts a host key on its own: a missing
//! pin prints the offered key and the command that pins it.

use std::ffi::{OsStr, OsString};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Serialize;

use crate::broker::export_report;
use crate::broker::ExportPolicy;
use crate::device;
use crate::discover::reference;
use crate::fingerprint;
use crate::private_dir::PrivateDir;
use crate::ssh::{self, output_text, Endpoint, Master, WorkerUser};
use crate::tls;
use crate::trust;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct DoctorArgs {
    pub hosts: Vec<String>,
    pub user: WorkerUser,
    pub json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    /// Not run, because a check it needs failed.
    Skip,
    /// Did not work, and the design has a fallback for it.
    Warn,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub check: &'static str,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HostReport {
    pub host: String,
    pub checks: Vec<Check>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub ok: bool,
    pub hosts: Vec<HostReport>,
}

/// Exit 0 only when every check of every host passes.
pub fn run(args: &DoctorArgs) -> i32 {
    print_report(&hosts_report(&args.hosts, args.user), args.json)
}

/// `xcom doctor` with no worker: this machine's device key and trust store.
pub fn run_local(json: bool) -> i32 {
    print_report(&local_report(), json)
}

/// The checks of each worker in `hosts`.
pub fn hosts_report(hosts: &[String], user: WorkerUser) -> Report {
    Report::of(hosts.iter().map(|h| examine(h, user)).collect())
}

/// The checks of this machine alone.
pub fn local_report() -> Report {
    Report::of(vec![HostReport {
        host: "this machine".into(),
        checks: vec![check_device_key(), check_trust_store()],
    }])
}

fn print_report(report: &Report, json: bool) -> i32 {
    match json {
        true => println!("{}", serde_json::to_string(report).unwrap_or_default()),
        false => print!("{}", report.human()),
    }
    match report.ok {
        true => 0,
        false => 1,
    }
}

/// Reads the key only; a missing key is made on first use, not by a check.
fn check_device_key() -> Check {
    const NAME: &str = "device_key";
    let path = match device::key_path() {
        Ok(path) => path,
        Err(e) => return fail(NAME, format!("{e:#}"), "set HOME or XDG_STATE_HOME"),
    };
    match device::check_private_file(&path) {
        Err(device::KeyFileProblem::Missing) => warn(
            NAME,
            format!(
                "none yet at {}; `xcom id`, `xcom serve` or a tls: worker makes it",
                path.display()
            ),
        ),
        Err(problem) => fail(
            NAME,
            problem.to_string(),
            format!("chmod 600 {}", path.display()),
        ),
        Ok(()) => match device::DeviceKey::load(&path) {
            Ok(key) => pass(NAME, format!("{} ({})", key.id(), path.display())),
            Err(e) => fail(
                NAME,
                format!("{e:#}"),
                "move the file away; `xcom id` makes a new device",
            ),
        },
    }
}

fn check_trust_store() -> Check {
    const NAME: &str = "trust_store";
    let path = match trust::store_path() {
        Ok(path) => path,
        Err(e) => return fail(NAME, format!("{e:#}"), "set HOME or XDG_STATE_HOME"),
    };
    match trust::TrustStore::load(&path) {
        Err(e) => fail(
            NAME,
            format!("{e:#}"),
            "restore the file from a copy, or remove it and pair again with `xcom trust add`",
        ),
        Ok(store) if store.peers().is_empty() => warn(
            NAME,
            format!("no paired devices in {}; pair one with `xcom trust add ID --name NAME --role worker`", path.display()),
        ),
        Ok(store) => {
            let peers: Vec<String> = store
                .peers()
                .iter()
                .map(|p| {
                    let roles: Vec<&str> = p.roles.iter().map(|r| r.label()).collect();
                    format!("{} ({})", p.name, roles.join("+"))
                })
                .collect();
            pass(NAME, format!("{} paired: {}", peers.len(), peers.join(", ")))
        }
    }
}

/// The checks of a worker reached over TLS: it answers, a device is paired
/// to be it, and a session starts an agent that speaks this protocol.
fn examine_tls(host: &str, spec: &str) -> HostReport {
    let report = |checks| HostReport {
        host: host.into(),
        checks,
    };
    let endpoint = match tls::TlsEndpoint::parse(spec) {
        Ok(endpoint) => endpoint,
        Err(e) => {
            return report(vec![fail(
                "host",
                format!("{e:#}"),
                "write it as tls:HOST or tls:HOST:PORT",
            )])
        }
    };
    let reachable = check_tls_reachable(&endpoint);
    let reached = reachable.status == Status::Pass;
    let paired = check_worker_paired();
    let paired_ok = paired.status == Status::Pass;
    let session = match (reached, paired_ok) {
        (true, true) => check_tls_session(&endpoint),
        (false, _) => skip("tls_session", "tls_reachable"),
        (true, false) => skip("tls_session", "a paired worker"),
    };
    report(vec![reachable, paired, session])
}

fn check_tls_reachable(endpoint: &tls::TlsEndpoint) -> Check {
    const NAME: &str = "tls_reachable";
    let (host, port) = (endpoint.host.as_str(), endpoint.port);
    let connected = (host, port)
        .to_socket_addrs()
        .map(|mut addrs| addrs.any(|a| TcpStream::connect_timeout(&a, CONNECT_TIMEOUT).is_ok()))
        .unwrap_or(false);
    match connected {
        true => pass(NAME, format!("port {port} answers")),
        false => fail(
            NAME,
            format!(
                "{host}:{port} does not answer within {}s",
                CONNECT_TIMEOUT.as_secs()
            ),
            format!(
                "start `xcom serve --listen {host}:{port}` on the worker, and check its firewall"
            ),
        ),
    }
}

fn check_worker_paired() -> Check {
    const NAME: &str = "worker_paired";
    let loaded = trust::store_path().and_then(|p| trust::TrustStore::load(&p));
    match loaded {
        Err(e) => fail(
            NAME,
            format!("{e:#}"),
            "see the trust_store check of `xcom doctor`",
        ),
        Ok(store) => {
            let workers: Vec<&str> = store
                .peers()
                .iter()
                .filter(|p| p.can(trust::Role::Worker))
                .map(|p| p.name.as_str())
                .collect();
            match workers.is_empty() {
                true => fail(
                    NAME,
                    "no device is paired as a worker",
                    "on the worker run `xcom id`, then here `xcom trust add ID --name NAME --role worker`",
                ),
                false => pass(NAME, workers.join(", ")),
            }
        }
    }
}

fn check_tls_session(endpoint: &tls::TlsEndpoint) -> Check {
    const NAME: &str = "tls_session";
    let run = || -> anyhow::Result<String> {
        let (key, _) = device::DeviceKey::load_or_create(&device::key_path()?)?;
        let identity = tls::Identity::new(&key)?;
        let (hello, peer) = crate::probe::hello(&identity, &trust::store_path()?, endpoint)?;
        let rustc = fingerprint::headline(hello.fingerprints.get("rustc"));
        Ok(format!(
            "device {peer}: protocol {}, {} threads, {rustc}",
            hello.version, hello.threads
        ))
    };
    match run() {
        Ok(detail) => pass(NAME, detail),
        Err(e) => fail(
            NAME,
            format!("{e:#}"),
            "pair both ways: each machine lists the other in `xcom trust list`",
        ),
    }
}

/// `xcom doctor --exports`: what a run started in this directory would
/// export. Exit 0 whenever the list is made.
pub fn run_exports(policy: &ExportPolicy, json: bool) -> i32 {
    let report = match export_report::report(policy) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("xcom: {e:#}");
            return 1;
        }
    };
    match json {
        true => println!("{}", serde_json::to_string(&report).unwrap_or_default()),
        false => print!("{}", report.human()),
    }
    0
}

impl Report {
    pub fn of(hosts: Vec<HostReport>) -> Self {
        let ok = hosts
            .iter()
            .flat_map(|h| &h.checks)
            .all(|c| matches!(c.status, Status::Pass | Status::Warn));
        Report { ok, hosts }
    }

    pub fn human(&self) -> String {
        let mut out = String::new();
        for host in &self.hosts {
            out.push_str(&format!("{}\n", host.host));
            host.checks.iter().for_each(|c| out.push_str(&c.human()));
        }
        out
    }
}

impl Check {
    fn human(&self) -> String {
        let status = match self.status {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
            Status::Warn => "WARN",
        };
        let mut line = format!("  {status}  {:<18} {}\n", self.check, self.detail);
        if let Some(fix) = &self.fix {
            let fix = fix.replace('\n', "\n        ");
            line.push_str(&format!("        fix: {fix}\n"));
        }
        line
    }
}

fn pass(check: &'static str, detail: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Pass,
        detail: detail.into(),
        fix: None,
    }
}

fn fail(check: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Fail,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

fn warn(check: &'static str, detail: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Warn,
        detail: detail.into(),
        fix: None,
    }
}

fn skip(check: &'static str, needs: &str) -> Check {
    Check {
        check,
        status: Status::Skip,
        detail: format!("needs {needs}"),
        fix: None,
    }
}

/// Checks that run over ssh, in order.
const REMOTE_CHECKS: [&str; 5] = [
    "sudo_agents",
    "bwrap_userns",
    "fuse",
    "rustc",
    "reference_compile",
];

fn examine(host: &str, user: WorkerUser) -> HostReport {
    if let Some(spec) = host.strip_prefix("tls:") {
        return examine_tls(host, spec);
    }
    let mut checks = Vec::new();
    if let Err(e) = ssh::check_host(host) {
        checks.push(fail(
            "host",
            format!("{e:#}"),
            "give a host name or an IP address",
        ));
        return HostReport {
            host: host.into(),
            checks,
        };
    }
    let reachable = check_reachable(host);
    let reached = reachable.status == Status::Pass;
    checks.push(reachable);
    let known_hosts = match ssh::known_hosts_path() {
        Ok(path) => path,
        Err(e) => {
            checks.push(fail(
                "host_key_pinned",
                format!("{e:#}"),
                "set HOME or XDG_STATE_HOME",
            ));
            return HostReport {
                host: host.into(),
                checks,
            };
        }
    };
    let pinned = check_pinned(host, &known_hosts, reached);
    let pinned_ok = pinned.status == Status::Pass;
    checks.push(pinned);
    let endpoint = Endpoint {
        host: host.into(),
        known_hosts,
        control_path: ssh::control_path_from_env(),
        login: None,
        port: None,
    };
    match (reached, pinned_ok) {
        (true, true) => checks.extend(remote_checks(&endpoint, user).checks),
        (true, false) => checks.extend(skip_all("a pinned host key")),
        (false, _) => checks.extend(skip_all("ssh reachable")),
    }
    HostReport {
        host: host.into(),
        checks,
    }
}

fn skip_all(needs: &str) -> Vec<Check> {
    std::iter::once("ssh_login")
        .chain(REMOTE_CHECKS)
        .map(|c| skip(c, needs))
        .collect()
}

fn check_reachable(host: &str) -> Check {
    const NAME: &str = "ssh_reachable";
    let addrs = match (host, 22).to_socket_addrs() {
        Ok(addrs) => addrs.collect::<Vec<_>>(),
        Err(e) => {
            return fail(
                NAME,
                format!("cannot resolve {host}: {e}"),
                "check the name, or use the IP address",
            )
        }
    };
    let connected = addrs
        .iter()
        .any(|a| TcpStream::connect_timeout(a, CONNECT_TIMEOUT).is_ok());
    match connected {
        true => pass(NAME, "port 22 answers"),
        false => fail(
            NAME,
            format!(
                "port 22 does not answer within {}s",
                CONNECT_TIMEOUT.as_secs()
            ),
            "check that the worker is up and sshd listens on port 22",
        ),
    }
}

fn check_pinned(host: &str, known_hosts: &Path, reachable: bool) -> Check {
    const NAME: &str = "host_key_pinned";
    if is_pinned(host, known_hosts) {
        return pass(NAME, format!("in {}", known_hosts.display()));
    }
    let detail = format!("no key for {host} in {}", known_hosts.display());
    if !reachable {
        return fail(
            NAME,
            detail,
            "make the worker reachable, then run xcom doctor again",
        );
    }
    match offered_key(host) {
        Ok(offer) => fail(NAME, detail, pin_instruction(&offer, known_hosts)),
        Err(e) => fail(
            NAME,
            detail,
            format!("the worker offered no key ({e:#}); check its sshd"),
        ),
    }
}

fn is_pinned(host: &str, known_hosts: &Path) -> bool {
    known_hosts.exists()
        && Command::new("ssh-keygen")
            .arg("-F")
            .arg(host)
            .arg("-f")
            .arg(known_hosts)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// The key a worker offers, as a known_hosts line and its fingerprint.
pub struct OfferedKey {
    pub line: String,
    pub fingerprint: String,
}

fn offered_key(host: &str) -> anyhow::Result<OfferedKey> {
    let scan = Command::new("ssh-keyscan")
        .args(["-T", "5", "-t", "ed25519", host])
        .stderr(Stdio::null())
        .output()?;
    let text = output_text(scan)?;
    let line = text
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("ssh-keyscan returned no ed25519 key"))?
        .to_string();
    let fingerprint = fingerprint_of(&line)?;
    Ok(OfferedKey { line, fingerprint })
}

fn fingerprint_of(line: &str) -> anyhow::Result<String> {
    use std::io::Write;
    let mut child = Command::new("ssh-keygen")
        .args(["-l", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("ssh-keygen has no stdin"))?
        .write_all(format!("{line}\n").as_bytes())?;
    let text = output_text(child.wait_with_output()?)?;
    let words: Vec<&str> = text.split_whitespace().collect();
    Ok(words.get(1).unwrap_or(&text.trim()).to_string())
}

/// The fix for a missing pin: compare on the worker first, then append.
pub fn pin_instruction(offer: &OfferedKey, known_hosts: &Path) -> String {
    let dir = known_hosts.parent().unwrap_or(Path::new("."));
    format!(
        "the worker offers ed25519 key {}. Compare it with the output of\n  \
         ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub\n\
         run on the worker's own console. Only if they match, pin it:\n  \
         mkdir -p {} && echo '{}' >> {}",
        offer.fingerprint,
        dir.display(),
        offer.line,
        known_hosts.display()
    )
}

/// What the checks over ssh found: every check, and the worker's thread
/// speed when the reference compile gave one.
pub struct RemoteOutcome {
    pub checks: Vec<Check>,
    pub speed: Option<f64>,
}

impl RemoteOutcome {
    fn failed(checks: Vec<Check>) -> Self {
        RemoteOutcome {
            checks,
            speed: None,
        }
    }

    pub fn ok(&self) -> bool {
        self.checks
            .iter()
            .all(|c| matches!(c.status, Status::Pass | Status::Warn))
    }

    /// The first failed check, as `name: detail`, for a one-line reason.
    pub fn first_failure(&self) -> Option<String> {
        let failed = self.checks.iter().find(|c| c.status == Status::Fail)?;
        Some(format!("{}: {}", failed.check, failed.detail))
    }
}

/// The checks an admission rests on, over the endpoint's own reach.
pub fn admit(endpoint: &Endpoint, user: WorkerUser) -> RemoteOutcome {
    remote_checks(endpoint, user)
}

fn remote_checks(endpoint: &Endpoint, user: WorkerUser) -> RemoteOutcome {
    let dir = match PrivateDir::create("doctor") {
        Ok(dir) => dir,
        Err(e) => {
            return RemoteOutcome::failed(vec![fail(
                "ssh_login",
                format!("cannot create a temporary directory: {e}"),
                "check TMPDIR",
            )])
        }
    };
    let master = match Master::open(endpoint, dir.path()) {
        Ok(master) => master,
        Err(e) => {
            let mut checks = vec![fail("ssh_login", format!("{e:#}"), LOGIN_FIX)];
            checks.extend(REMOTE_CHECKS.map(|c| skip(c, "ssh login")));
            return RemoteOutcome::failed(checks);
        }
    };
    let worker = OnWorker {
        master: &master,
        user,
    };
    let mut checks = vec![
        pass("ssh_login", "BatchMode login with the pinned key"),
        worker.check_sudo(),
        worker.check_bwrap(),
        worker.check_fuse(),
    ];
    let rustc = worker.check_rustc();
    let same_rustc = rustc.status == Status::Pass;
    checks.push(rustc);
    let (reference, speed) = match same_rustc {
        true => worker.check_reference(),
        false => (skip("reference_compile", "the same rustc as home"), None),
    };
    checks.push(reference);
    RemoteOutcome { checks, speed }
}

const LOGIN_FIX: &str = "load a key that logs in to the worker into your ssh agent (from \
    another box, connect with ssh -A); if the message names the host key, the pin no longer \
    matches the worker: check the worker's key on its console and replace the pinned line";

struct OnWorker<'a> {
    master: &'a Master,
    user: WorkerUser,
}

impl OnWorker<'_> {
    /// Runs `script` with `sh -c` as the worker user; stderr on failure.
    fn script(&self, script: &str) -> anyhow::Result<String> {
        let mut argv: Vec<&OsStr> = self.user.prefix().iter().map(OsString::as_os_str).collect();
        argv.extend(["sh", "-c", script].map(OsStr::new));
        self.master.run(&argv)
    }

    fn check_sudo(&self) -> Check {
        const NAME: &str = "sudo_agents";
        if self.user == WorkerUser::Login {
            return pass(NAME, "not needed with --worker-user self");
        }
        let argv = ["sudo", "-n", "-u", "agents", "true"].map(OsStr::new);
        match self.master.run(&argv) {
            Ok(_) => pass(NAME, "sudo -n -u agents true"),
            Err(e) => fail(
                NAME,
                format!("{e:#}"),
                "create the agents user, and a sudoers rule that lets the ssh user run any \
                 command as agents without a password; or use --worker-user self",
            ),
        }
    }

    fn check_bwrap(&self) -> Check {
        const NAME: &str = "bwrap_userns";
        let probe = "bwrap --unshare-user --unshare-pid --unshare-net --dev-bind / / true";
        match self.script(probe) {
            Ok(_) => pass(NAME, format!("bwrap runs as {}", self.user.name())),
            Err(e) => fail(
                NAME,
                format!("{e:#}"),
                "install bubblewrap and allow unprivileged user namespaces \
                 (user.max_user_namespaces above 0; kernel.unprivileged_userns_clone=1 where it exists)",
            ),
        }
    }

    fn check_fuse(&self) -> Check {
        const NAME: &str = "fuse";
        let probe = "command -v fusermount3 >/dev/null || { echo 'fusermount3 is not on PATH' >&2; exit 1; }; \
                     [ -c /dev/fuse ] || { echo '/dev/fuse is missing' >&2; exit 1; }; \
                     [ -r /dev/fuse ] && [ -w /dev/fuse ] || { echo '/dev/fuse is not readable and writable' >&2; exit 1; }";
        match self.script(probe) {
            Ok(_) => pass(NAME, "fusermount3 and /dev/fuse"),
            Err(e) => fail(
                NAME,
                format!("{e:#}"),
                "install fuse3 (fusermount3, setuid) and make /dev/fuse mode 0666",
            ),
        }
    }

    /// Compiles the reference crate here and there; the ratio of CPU
    /// seconds is the thread speed. A failure is a warning: the spin probe
    /// then sets the speed.
    fn check_reference(&self) -> (Check, Option<f64>) {
        const NAME: &str = "reference_compile";
        let measured = reference::home_cpu_seconds().and_then(|home| {
            let out = self
                .script(&reference::script())
                .map_err(|e| format!("{e:#}"))?;
            let worker = reference::best_cpu_seconds(&out).map_err(|e| format!("{e:#}"))?;
            Ok((home, worker))
        });
        match measured {
            Ok((home, worker)) => {
                let speed = reference::speed_ratio(home, worker);
                let detail = format!("speed {speed:.2} (home {home:.2} s, worker {worker:.2} s)");
                (pass(NAME, detail), Some(speed))
            }
            Err(why) => (
                warn(NAME, format!("{why}; the spin probe sets the speed")),
                None,
            ),
        }
    }

    fn check_rustc(&self) -> Check {
        const NAME: &str = "rustc";
        let home = fingerprint::local().remove("rustc");
        let worker = self.script("rustc -vV").map(|v| v.trim().to_string());
        let headline = |v: &str| v.lines().next().unwrap_or("").to_string();
        match (home, worker) {
            (None, _) => fail(NAME, "no rustc on this box", "install rustup here first"),
            (Some(h), Ok(w)) if h == w => pass(NAME, headline(&h)),
            (Some(h), Ok(w)) => fail(
                NAME,
                format!("home has {}, worker has {}", headline(&h), headline(&w)),
                format!(
                    "as {} on the worker: rustup default {}",
                    self.user.name(),
                    release_of(&h)
                ),
            ),
            (Some(h), Err(e)) => fail(
                NAME,
                format!("{e:#}"),
                format!(
                    "as {} on the worker: install rustup, then rustup default {}",
                    self.user.name(),
                    release_of(&h)
                ),
            ),
        }
    }
}

/// The `release:` line of `rustc -vV`, which names the toolchain to install.
fn release_of(version: &str) -> &str {
    version
        .lines()
        .find_map(|l| l.strip_prefix("release: "))
        .unwrap_or("stable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skip_fails_the_report() {
        let host = HostReport {
            host: "h".into(),
            checks: vec![pass("a", ""), skip("b", "a")],
        };
        assert!(!Report::of(vec![host]).ok);
        let host = HostReport {
            host: "h".into(),
            checks: vec![pass("a", "")],
        };
        assert!(Report::of(vec![host]).ok);
    }

    #[test]
    fn the_pin_instruction_names_the_key_and_the_file() {
        let offer = OfferedKey {
            line: "10.0.0.2 ssh-ed25519 AAAAkey".into(),
            fingerprint: "SHA256:abc".into(),
        };
        let fix = pin_instruction(&offer, Path::new("/s/xcom/known_hosts"));
        assert!(fix.contains("SHA256:abc"), "{fix}");
        assert!(
            fix.ends_with(
                "mkdir -p /s/xcom && echo '10.0.0.2 ssh-ed25519 AAAAkey' >> /s/xcom/known_hosts"
            ),
            "{fix}"
        );
    }

    #[test]
    fn release_names_the_toolchain() {
        assert_eq!(
            release_of("rustc 1.99.1 (x)\nhost: h\nrelease: 1.99.1\n"),
            "1.99.1"
        );
    }
}
