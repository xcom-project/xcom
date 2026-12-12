//! One ssh master connection per worker, checked against xcom's own pinned
//! `known_hosts`, and commands run over it.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

/// The user that runs placed processes on the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum WorkerUser {
    /// The `agents` account, through `sudo -n -u agents`.
    Agents,
    /// The ssh login user itself.
    #[value(name = "self")]
    Login,
}

impl WorkerUser {
    /// The words that run a command as this user, before the command.
    ///
    /// A `RUSTUP_TOOLCHAIN` set at home goes along, through `env` because
    /// sudo refuses a bare assignment, so the worker's `rustc` is the one home
    /// was told to use. Without it the worker answers with the user's rustup
    /// default, and a worker whose default is newer than home's is refused.
    /// Read once: the pin is part of the run.
    pub fn prefix(self) -> &'static [OsString] {
        static AGENTS: OnceLock<Vec<OsString>> = OnceLock::new();
        static LOGIN: OnceLock<Vec<OsString>> = OnceLock::new();
        let cell = match self {
            WorkerUser::Agents => &AGENTS,
            WorkerUser::Login => &LOGIN,
        };
        cell.get_or_init(|| self.prefix_pinned(std::env::var_os("RUSTUP_TOOLCHAIN")))
    }

    fn prefix_pinned(self, toolchain: Option<OsString>) -> Vec<OsString> {
        let mut words: Vec<OsString> = match self {
            WorkerUser::Agents => ["sudo", "-n", "-u", "agents"].map(OsString::from).into(),
            WorkerUser::Login => Vec::new(),
        };
        if let Some(toolchain) = toolchain.filter(|t| !t.is_empty()) {
            let mut assignment = OsString::from("RUSTUP_TOOLCHAIN=");
            assignment.push(toolchain);
            words.extend([OsString::from("env"), assignment]);
        }
        words
    }

    pub fn name(self) -> &'static str {
        match self {
            WorkerUser::Agents => "agents",
            WorkerUser::Login => "self",
        }
    }
}

/// Names xcom's state directory outright, ahead of `XDG_STATE_HOME`. It moves
/// only xcom's own files, so a command that xcom runs keeps the caller's
/// `XDG_STATE_HOME`.
pub const STATE_DIR_ENV: &str = "XCOM_STATE_DIR";

/// xcom's state directory: `$XCOM_STATE_DIR`, else `$XDG_STATE_HOME/xcom`, or
/// `~/.local/state/xcom`.
pub fn state_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(STATE_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let state = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .context("none of XCOM_STATE_DIR, XDG_STATE_HOME and HOME is set")?;
            PathBuf::from(home).join(".local/state")
        }
    };
    Ok(state.join("xcom"))
}

/// The host keys pinned for a worker named by hand: `known_hosts` in the
/// state directory.
pub fn known_hosts_path() -> Result<PathBuf> {
    Ok(state_dir()?.join("known_hosts"))
}

/// Names a master that something else opened. Every ssh to a worker then
/// multiplexes over it, so xcom never authenticates by itself (M7 runs from
/// a box that holds no key for the worker).
pub const CONTROL_PATH_ENV: &str = "XCOM_SSH_CONTROL_PATH";

/// The shared master's socket, when `XCOM_SSH_CONTROL_PATH` is set and not empty.
pub fn control_path_from_env() -> Option<PathBuf> {
    std::env::var_os(CONTROL_PATH_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Names a directory of control sockets, one per sourced worker, each named
/// as the worker. A master in it belongs to whoever opened it, like the one
/// in `XCOM_SSH_CONTROL_PATH`.
pub const CONTROL_DIR_ENV: &str = "XCOM_SSH_CONTROL_DIR";

/// The socket directory, when `XCOM_SSH_CONTROL_DIR` is set and not empty.
pub fn control_dir_from_env() -> Option<PathBuf> {
    std::env::var_os(CONTROL_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// A host name or address that ssh cannot read as an option.
pub fn check_host(host: &str) -> Result<()> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || ".-_:".contains(c);
    if host.is_empty() || host.starts_with('-') || !host.chars().all(allowed) {
        bail!("'{host}' is not a host name or address");
    }
    Ok(())
}

/// Options for every connection: no prompt, and only xcom's pinned keys.
pub(crate) fn trust_options(known_hosts: &Path) -> Vec<OsString> {
    let mut kh = OsString::from("UserKnownHostsFile=");
    kh.push(known_hosts);
    let mut opts: Vec<OsString> = Vec::new();
    for opt in [
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        "GlobalKnownHostsFile=/dev/null",
        "UpdateHostKeys=no",
        "ConnectTimeout=10",
        "ServerAliveInterval=5",
        "ServerAliveCountMax=3",
    ] {
        opts.extend(["-o".into(), opt.into()]);
    }
    opts.extend(["-o".into(), kh]);
    opts
}

/// A worker to reach, and the file that holds its pinned key.
#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub known_hosts: PathBuf,
    /// The socket of a master xcom did not open; see `CONTROL_PATH_ENV`.
    pub control_path: Option<PathBuf>,
    /// The ssh login, when the worker's source names one; else ssh's default.
    pub login: Option<String>,
    /// The ssh port, when the worker's source names one.
    pub port: Option<u16>,
}

impl Endpoint {
    /// `-l LOGIN -p PORT` for what the source named.
    fn identity_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        if let Some(login) = &self.login {
            args.extend(["-l".into(), login.into()]);
        }
        if let Some(port) = self.port {
            args.extend(["-p".into(), port.to_string().into()]);
        }
        args
    }
}

/// Logs in to the worker with whatever the ssh agent offers and runs `true`.
/// It reaches the box only through a credential somebody else loaded; it
/// never asks for one.
pub fn probe_login(endpoint: &Endpoint) -> Result<()> {
    check_host(&endpoint.host)?;
    let out = Command::new("ssh")
        .args(trust_options(&endpoint.known_hosts))
        .args(endpoint.identity_args())
        .arg("-T")
        .arg(&endpoint.host)
        .args(["--", "true"])
        .stdin(Stdio::null())
        .output()
        .context("cannot run ssh")?;
    match out.status.success() {
        true => Ok(()),
        false => bail!("{}", last_line(&String::from_utf8_lossy(&out.stderr))),
    }
}

/// The last non-empty line of ssh's stderr: its verdict, after any warning
/// banner such as the one for a changed host key.
fn last_line(stderr: &str) -> &str {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("ssh gave no reason")
}

/// An open master connection. Dropping an owned master closes the
/// connection, which ends every channel on it. A shared master belongs to
/// whoever opened it and stays open; ending a channel on it means ending
/// the ssh client that carries the channel.
pub struct Master {
    pub host: String,
    ctl: PathBuf,
    closed: AtomicBool,
    owned: bool,
    pre_expands: OnceLock<bool>,
}

impl Master {
    /// Opens the master; `dir` holds its control socket and log.
    pub fn open(endpoint: &Endpoint, dir: &Path) -> Result<Self> {
        let host = endpoint.host.as_str();
        check_host(host)?;
        if let Some(path) = &endpoint.control_path {
            return Self::attach(host, path);
        }
        let ctl = dir.join(format!("{host}.ctl"));
        let log = dir.join(format!("{host}.ssh.log"));
        let status = Command::new("ssh")
            .args(trust_options(&endpoint.known_hosts))
            .args(["-o", "ControlPersist=no", "-M", "-S"])
            .arg(&ctl)
            .args(endpoint.identity_args())
            .arg("-fN")
            .arg("-E")
            .arg(&log)
            .arg(host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("cannot run ssh")?;
        if !status.success() {
            bail!("{}", open_failure(endpoint, &log));
        }
        Ok(Master {
            host: host.to_string(),
            ctl,
            closed: AtomicBool::new(false),
            owned: true,
            pre_expands: OnceLock::new(),
        })
    }

    /// Fails, naming the socket, unless a master answers on `path`. Run before
    /// any worker starts: a worker that cannot be reached is otherwise left
    /// out and the run goes on at home.
    pub fn require_shared(host: &str, path: &Path) -> Result<()> {
        Self::attach(host, path).map(drop)
    }

    /// Joins the master listening on `path`. A missing or dead socket is an
    /// error here and never a direct connection: no box is reached by
    /// falling back.
    fn attach(host: &str, path: &Path) -> Result<Self> {
        let master = Master {
            host: host.to_string(),
            ctl: path.to_path_buf(),
            closed: AtomicBool::new(false),
            owned: false,
            pre_expands: OnceLock::new(),
        };
        if !master.is_alive() {
            bail!(
                "no ssh master answers on {path} ({CONTROL_PATH_ENV}); reopen it with \
                 ssh -M -S {path} -o ControlPersist=12h -fN {host}",
                path = path.display()
            );
        }
        Ok(master)
    }

    /// `ssh` running `argv` on the worker over this master. The words are
    /// quoted for the remote shell.
    pub fn command(&self, argv: &[&OsStr]) -> Command {
        let line = match self.pre_expands() {
            true => pre_expansion_safe_line(argv),
            false => shell_line(argv),
        };
        self.raw_command(line)
    }

    fn raw_command(&self, line: OsString) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.args(self.client_options())
            .arg("-T")
            .arg(&self.host)
            .arg("--")
            .arg(line);
        cmd
    }

    /// Whether the worker expands `$` and backquotes in the command line
    /// before its shell parses the quotes. a Windows host does: Windows OpenSSH
    /// hands the line to `bash.exe` inside double quotes, so `'$d'` arrives
    /// empty. Asked once per master; a failed probe answers no, and the
    /// command that follows reports the failure.
    fn pre_expands(&self) -> bool {
        *self.pre_expands.get_or_init(|| {
            let probe = self
                .raw_command(OsString::from("printf %s '$$'"))
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            probe.is_ok_and(|out| out.status.success() && out.stdout != b"$$")
        })
    }

    /// Runs `argv` on the worker; its stdout on success.
    pub fn run(&self, argv: &[&OsStr]) -> Result<String> {
        let out = self
            .command(argv)
            .stdin(Stdio::null())
            .output()
            .context("cannot run ssh")?;
        output_text(out).with_context(|| format!("on {}: {}", self.host, display(argv)))
    }

    /// The `-e` value that makes rsync use this master.
    pub fn rsync_shell(&self) -> String {
        format!(
            "ssh -S {} -o ControlMaster=no -o BatchMode=yes",
            self.ctl.display()
        )
    }

    fn client_options(&self) -> Vec<OsString> {
        let mut path = OsString::from("ControlPath=");
        path.push(&self.ctl);
        let mut opts: Vec<OsString> = vec!["-o".into(), path];
        opts.extend(["-o", "ControlMaster=no", "-o", "BatchMode=yes"].map(OsString::from));
        if !self.owned {
            // ssh connects by itself when the socket is gone. With no
            // method left to try, that attempt fails instead of reaching
            // the box with a key from the agent.
            opts.extend(["-o", "PreferredAuthentications=none"].map(OsString::from));
        }
        opts
    }
}

impl Drop for Master {
    fn drop(&mut self) {
        self.close();
    }
}

impl Master {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Asks the master whether it still runs.
    pub fn is_alive(&self) -> bool {
        if self.is_closed() {
            return false;
        }
        Command::new("ssh")
            .arg("-S")
            .arg(&self.ctl)
            .args(["-O", "check"])
            .arg(&self.host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Ends an owned master and every channel on it; a shared master stays
    /// open. A second call does nothing.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) || !self.owned {
            return;
        }
        let _ = Command::new("ssh")
            .arg("-S")
            .arg(&self.ctl)
            .args(["-O", "exit"])
            .arg(&self.host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn open_failure(endpoint: &Endpoint, log: &Path) -> String {
    let (host, known_hosts) = (&endpoint.host, &endpoint.known_hosts);
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let last = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output");
    match text.contains("Host key verification failed") {
        true => format!(
            "host key of {host} is not pinned in {} or does not match; run `xcom doctor {host}`",
            known_hosts.display()
        ),
        false => format!("cannot open ssh to {host}: {last}"),
    }
}

/// The remote command's stdout, or an error carrying its stderr.
pub fn output_text(out: Output) -> Result<String> {
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{} ({})", stderr.trim(), out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// One shell command line that runs `argv` word for word.
pub fn shell_line(argv: &[&OsStr]) -> OsString {
    let words: Vec<Vec<u8>> = argv.iter().map(|w| shell_quote(w.as_bytes())).collect();
    OsString::from_vec(words.join(&b' '))
}

/// `shell_line` for a worker that expands the line before parsing it: a
/// line that holds anything the expansion changes is sent as base64, which
/// it leaves alone, and sourced through bash's process substitution so the
/// command keeps ssh's stdin and the shell's exit status.
fn pre_expansion_safe_line(argv: &[&OsStr]) -> OsString {
    let line = shell_line(argv);
    if !line.as_bytes().iter().any(|b| b"$`\\\"".contains(b)) {
        return line;
    }
    format!(". <(echo {} | base64 -d)", base64(line.as_bytes())).into()
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n =
            chunk.iter().fold(0u32, |acc, &b| acc << 8 | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            match i <= chunk.len() {
                true => out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

fn shell_quote(word: &[u8]) -> Vec<u8> {
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"/._-=:,+@%".contains(b);
    if !word.is_empty() && word.iter().all(plain) {
        return word.to_vec();
    }
    let mut out = vec![b'\''];
    for &b in word {
        match b {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
    out
}

fn display(argv: &[&OsStr]) -> String {
    String::from_utf8_lossy(shell_line(argv).as_bytes()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_line_keeps_every_word_whole() {
        let argv: Vec<&OsStr> = ["sh", "-c", "echo 'a b'; exit", "", "x y"]
            .iter()
            .map(OsStr::new)
            .collect();
        let mut script = OsString::from("printf '[%s]' ");
        script.push(shell_line(&argv));
        let out = Command::new("sh").arg("-c").arg(script).output().unwrap();
        assert_eq!(out.stdout, b"[sh][-c][echo 'a b'; exit][][x y]");
    }

    /// Runs `line` the way a Windows host's ssh does: expanded once inside
    /// double quotes, then parsed by bash.
    fn through_pre_expanding_hop(line: &OsStr, stdin: &[u8]) -> Output {
        let mut hop = OsString::from("eval \"");
        hop.push(line);
        hop.push("\"");
        let mut child = Command::new("bash")
            .arg("-c")
            .arg(hop)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), stdin).unwrap();
        child.wait_with_output().unwrap()
    }

    const SCRIPT: &str = "x=1; printf '[%s]' \"$x\" `echo b` \\$; cat; exit 3";

    #[test]
    fn a_pre_expanding_hop_empties_the_variables_of_a_plain_line() {
        let argv = ["sh", "-c", SCRIPT].map(OsStr::new);
        let out = through_pre_expanding_hop(&shell_line(&argv), b"in");
        assert_ne!(String::from_utf8_lossy(&out.stdout), "[1][b][$]in");
    }

    // The line runs in a Linux worker's bash. macOS's /bin/bash 3.2 cannot
    // source a process substitution, so this test needs Linux.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pre_expansion_safe_line_keeps_the_script_stdin_and_exit_status() {
        let argv = ["sh", "-c", SCRIPT].map(OsStr::new);
        let out = through_pre_expanding_hop(&pre_expansion_safe_line(&argv), b"in");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "[1][b][$]in");
        assert_eq!(out.status.code(), Some(3));
    }

    #[test]
    fn a_line_the_hop_leaves_alone_is_sent_as_is() {
        let argv = ["sudo", "-n", "-u", "agents", "true", "a b"].map(OsStr::new);
        assert_eq!(pre_expansion_safe_line(&argv), shell_line(&argv));
    }

    #[test]
    fn base64_matches_rfc_4648() {
        for (plain, coded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), coded, "{plain}");
        }
    }

    #[test]
    fn a_host_cannot_be_an_option() {
        assert!(check_host("192.0.2.43").is_ok());
        assert!(check_host("host-a.lan").is_ok());
        for bad in ["-oProxyCommand=x", "a b", "", "h;rm"] {
            assert!(check_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_missing_shared_master_is_an_error_that_names_the_socket() {
        let endpoint = Endpoint {
            host: "192.0.2.1".into(),
            known_hosts: "/nonexistent/known_hosts".into(),
            control_path: Some("/nonexistent/xcom-test.sock".into()),
            login: None,
            port: None,
        };
        let Err(err) = Master::open(&endpoint, Path::new("/nonexistent")) else {
            panic!("no master listens on that socket");
        };
        let text = format!("{err:#}");
        assert!(text.contains("/nonexistent/xcom-test.sock"), "{text}");
        assert!(text.contains("reopen"), "{text}");
    }

    #[test]
    fn a_shared_master_is_reached_by_its_socket_and_never_by_a_login() {
        let shared = Master {
            host: "192.0.2.1".into(),
            ctl: "/run/worker.sock".into(),
            closed: AtomicBool::new(false),
            owned: false,
            pre_expands: OnceLock::new(),
        };
        let opts: Vec<String> = shared
            .client_options()
            .iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect();
        for want in [
            "ControlPath=/run/worker.sock",
            "ControlMaster=no",
            "PreferredAuthentications=none",
        ] {
            assert!(opts.iter().any(|o| o == want), "{want} in {opts:?}");
        }
        // Closing it must leave the master open: nothing runs `-O exit`.
        shared.close();
        assert!(shared.is_closed());
    }

    #[test]
    fn a_toolchain_pin_at_home_reaches_the_worker_user() {
        let pin = Some(OsString::from("1.99.1"));
        let words = |user: WorkerUser, pin| -> Vec<String> {
            user.prefix_pinned(pin)
                .iter()
                .map(|w| w.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            words(WorkerUser::Agents, pin.clone()),
            [
                "sudo",
                "-n",
                "-u",
                "agents",
                "env",
                "RUSTUP_TOOLCHAIN=1.99.1"
            ]
        );
        assert_eq!(
            words(WorkerUser::Login, pin),
            ["env", "RUSTUP_TOOLCHAIN=1.99.1"]
        );
        assert_eq!(
            words(WorkerUser::Agents, None),
            ["sudo", "-n", "-u", "agents"]
        );
        assert!(words(WorkerUser::Login, Some(OsString::new())).is_empty());
    }

    #[test]
    fn ssh_last_line_is_its_verdict() {
        let banner = "@@@@@\r\n@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\r\n\
                      Offending key in /k:1\r\nHost key verification failed.\r\n\n";
        assert_eq!(last_line(banner), "Host key verification failed.");
        assert_eq!(last_line(""), "ssh gave no reason");
    }

    #[test]
    fn a_sourced_login_and_port_become_ssh_arguments() {
        let endpoint = Endpoint {
            host: "192.0.2.1".into(),
            known_hosts: "/k".into(),
            control_path: None,
            login: Some("user".into()),
            port: Some(2222),
        };
        assert_eq!(
            endpoint.identity_args(),
            ["-l", "user", "-p", "2222"].map(OsString::from)
        );
        let bare = Endpoint {
            login: None,
            port: None,
            ..endpoint
        };
        assert!(bare.identity_args().is_empty());
    }

    #[test]
    fn known_hosts_lives_under_the_state_directory() {
        // Reads the environment of this test process only.
        let path = known_hosts_path().unwrap();
        assert!(path.ends_with("xcom/known_hosts"), "{}", path.display());
    }
}
