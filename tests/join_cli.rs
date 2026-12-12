#![cfg(target_os = "linux")]
//! `xcom pair --token`, `xcom pair --via-ssh` and `xcom join` as a person or
//! a program runs them: real processes with their own state directories over
//! TLS on loopback. ssh is a shim that runs the remote command on this box
//! as the worker, so the whole path runs without an sshd.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::Value;

mod common;
mod support;

const XCOM: &str = common::XCOM;
const WAIT: Duration = Duration::from_secs(20);

fn state_dir(name: &str) -> support::Tmp {
    support::Tmp::new("xcom-join-cli", name)
}

fn xcom(state: &Path) -> Command {
    let mut cmd = Command::new(XCOM);
    cmd.env("XDG_STATE_HOME", state)
        .env("HOME", state)
        .env_remove("XDG_CACHE_HOME");
    cmd
}

fn run(state: &Path, args: &[&str]) -> Output {
    xcom(state)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn stdout_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&out.stdout)))
}

fn device_id(state: &Path) -> String {
    String::from_utf8(run(state, &["id"]).stdout)
        .unwrap()
        .trim()
        .to_string()
}

fn trust_list(state: &Path) -> Value {
    stdout_json(&run(state, &["trust", "list", "--json"]))
}

/// The entry for `id` in a `trust list --json`.
fn entry(list: &Value, id: &str) -> Value {
    list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == id)
        .unwrap_or_else(|| panic!("{id} is not in {list}"))
        .clone()
}

/// A child whose stdout lines can be waited for.
struct Proc {
    child: Child,
    lines: Receiver<String>,
}

impl Proc {
    fn start(mut cmd: Command) -> Proc {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Proc { child, lines }
    }

    fn event(&self, kind: &str) -> Value {
        loop {
            let line = self
                .lines
                .recv_timeout(WAIT)
                .unwrap_or_else(|e| panic!("no '{kind}' event: {e}"));
            let value: Value = serde_json::from_str(&line).unwrap_or_else(|_| panic!("{line}"));
            if value["event"] == kind {
                return value;
            }
        }
    }

    fn finish(mut self) -> (i32, String) {
        let status = self.child.wait().unwrap();
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut stderr).unwrap();
        (status.code().unwrap_or(-1), stderr)
    }
}

fn token_process(home: &Path, extra: &[&str]) -> (Proc, Value) {
    let mut cmd = xcom(home);
    cmd.args(["pair", "--token", "--listen", "127.0.0.1:0", "--json"])
        .args(extra);
    let proc = Proc::start(cmd);
    let token = proc.event("token");
    (proc, token)
}

/// Stops a token process that has printed its line and returns what it said
/// on stderr.
fn stop(mut proc: Proc) -> String {
    let _ = proc.child.kill();
    proc.finish().1
}

#[test]
fn join_as_names_the_role_of_the_machine_that_joins() {
    let home = state_dir("join-as");
    let (proc, token) = token_process(&home, &["--join-as", "home"]);
    assert_eq!(token["role"], "home");
    stop(proc);
}

#[test]
fn as_on_a_token_names_this_machine_and_the_joiner_takes_the_other_role() {
    let home = state_dir("as-home");
    let (proc, token) = token_process(&home, &["--as", "worker"]);
    assert_eq!(token["role"], "home", "this machine is the worker");
    stop(proc);
    let (proc, token) = token_process(&home, &["--as", "home"]);
    assert_eq!(token["role"], "worker", "this machine is the home");
    stop(proc);
}

#[test]
fn the_old_role_flag_on_a_token_still_names_the_joiner_and_warns() {
    let home = state_dir("old-role");
    let (proc, token) = token_process(&home, &["--role", "home"]);
    assert_eq!(token["role"], "home");
    let said = stop(proc);
    assert!(
        said.contains("deprecated") && said.contains("--join-as home"),
        "the warning names the new flag: {said}"
    );
}

#[test]
fn as_and_join_as_together_are_refused() {
    let home = state_dir("both-flags");
    let out = run(
        &home,
        &["pair", "--token", "--as", "home", "--join-as", "home"],
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(said.contains("cannot be used with"), "{said}");
}

#[test]
fn join_as_without_a_token_is_refused_with_the_way_out() {
    let home = state_dir("join-as-alone");
    let out = run(&home, &["pair", "--join-as", "home"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(said.contains("--token") && said.contains("--as"), "{said}");
}

#[test]
fn a_token_made_on_one_state_dir_joins_a_machine_of_another() {
    let (home, worker) = (state_dir("home"), state_dir("worker"));
    let (home_id, worker_id) = (device_id(&home), device_id(&worker));
    let (proc, token) = token_process(&home, &["--for", "5m"]);
    assert_eq!(token["role"], "worker");
    assert_eq!(token["expires_in_secs"], 300);
    assert_eq!(token["device_id"], home_id.as_str());
    let secret = token["secret"].as_str().unwrap();
    assert_eq!(secret.len(), 32, "128 bits as hex");
    let address = token["address"].as_str().unwrap();
    assert_eq!(
        token["join"],
        format!("printf '%s\\n' {secret} | xcom join {address} {home_id} -").as_str()
    );

    let joined = run(&worker, &["join", address, &home_id, secret, "--json"]);
    assert!(
        joined.status.success(),
        "{}",
        String::from_utf8_lossy(&joined.stderr)
    );
    let on_worker = stdout_json(&joined);
    assert_eq!(on_worker["event"], "paired");
    assert_eq!(on_worker["roles"], serde_json::json!(["home"]));
    let on_home = proc.event("paired");
    assert_eq!(on_home["roles"], serde_json::json!(["worker"]));
    assert_eq!(proc.finish().0, 0);

    let at_home = entry(&trust_list(&home), &worker_id);
    let at_worker = entry(&trust_list(&worker), &home_id);
    assert_eq!(
        (at_home["via"].as_str(), at_worker["via"].as_str()),
        (Some("token"), Some("token"))
    );
    assert!(at_home["at"].as_u64().unwrap() > 1_700_000_000);
}

#[test]
fn the_secret_given_as_a_dash_is_read_from_stdin_and_a_wrong_one_pairs_nothing() {
    let (home, worker) = (state_dir("dash-home"), state_dir("dash-worker"));
    let home_id = device_id(&home);
    let (proc, token) = token_process(&home, &[]);
    let address = token["address"].as_str().unwrap();
    let secret = token["secret"].as_str().unwrap();

    let attempt = |text: &str| {
        let mut child = xcom(&worker)
            .args(["join", address, &home_id, "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{text}").unwrap();
        child.wait_with_output().unwrap()
    };
    let wrong = attempt(&"ab".repeat(16));
    assert_eq!(wrong.status.code(), Some(125));
    let said = String::from_utf8_lossy(&wrong.stderr);
    assert!(said.contains("the secret was not accepted"), "{said}");
    assert_eq!(trust_list(&worker)["devices"].as_array().unwrap().len(), 0);

    let mut right = attempt(secret);
    for _ in 0..50 {
        if right.status.success() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        right = attempt(secret);
    }
    assert!(
        right.status.success(),
        "{}",
        String::from_utf8_lossy(&right.stderr)
    );
    assert_eq!(proc.finish().0, 0);
}

/// A directory with an `ssh` that runs the remote command on this box as a
/// worker with its own state directory, and `xcom` on the remote PATH.
struct FakeSsh {
    scratch: common::Scratch,
}

impl FakeSsh {
    /// The directory that holds the `ssh` shim.
    fn dir(&self) -> &Path {
        self.scratch.path()
    }
}

fn fake_ssh(worker_state: &Path, xcom_on_path: bool) -> FakeSsh {
    let scratch = common::Scratch::new("fake-ssh");
    let bin = scratch.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    if xcom_on_path {
        std::os::unix::fs::symlink(XCOM, bin.join("xcom")).unwrap();
    }
    let body = format!(
        "for a in \"$@\"; do [ \"$a\" = \"-O\" ] && exit 0; done\n\
         for last; do :; done\n\
         export SSH_CONNECTION='127.0.0.1 50000 127.0.0.1 22'\n\
         export XDG_STATE_HOME='{state}' HOME='{state}'\n\
         export PATH='{bin}':'{path}'\n\
         exec sh -c \"$last\"\n",
        state = worker_state.display(),
        bin = bin.display(),
        path = std::env::var("PATH").unwrap(),
    );
    let shim = scratch.path().join("ssh");
    std::fs::write(&shim, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    FakeSsh { scratch }
}

fn via_ssh(home: &Path, ssh: &FakeSsh, extra: &[&str]) -> Output {
    let path = format!("{}:{}", ssh.dir().display(), std::env::var("PATH").unwrap());
    xcom(home)
        .env("PATH", path)
        .env("XCOM_SSH_CONTROL_PATH", ssh.dir().join("ctl"))
        .args(["pair", "--via-ssh", "worker-box", "--listen", "127.0.0.1:0"])
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn via_ssh_pairs_a_worker_without_anyone_reading_a_code_on_it() {
    let (home, worker) = (state_dir("ssh-home"), state_dir("ssh-worker"));
    let (home_id, worker_id) = (device_id(&home), device_id(&worker));
    let ssh = fake_ssh(&worker, true);
    let out = via_ssh(&home, &ssh, &["--json"]);
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "{said}\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let lines = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !lines.contains("secret"),
        "the secret is never printed: {lines}"
    );
    assert!(lines.contains("\"event\":\"paired\""), "{lines}");

    let at_home = entry(&trust_list(&home), &worker_id);
    let at_worker = entry(&trust_list(&worker), &home_id);
    assert_eq!(at_home["via"], "ssh");
    assert_eq!(at_home["roles"], serde_json::json!(["worker"]));
    assert_eq!(at_worker["via"], "token");
    assert_eq!(at_worker["roles"], serde_json::json!(["home"]));
}

#[test]
fn via_ssh_install_pushes_this_binary_checked_by_sha256_and_runs_the_pushed_copy() {
    let (home, worker) = (state_dir("inst-home"), state_dir("inst-worker"));
    let worker_id = device_id(&worker);
    let ssh = fake_ssh(&worker, false);
    let out = via_ssh(&home, &ssh, &["--install", "--json"]);
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "{said}");
    let cache = worker.join(".cache/xcom/bin");
    let pushed: Vec<_> = std::fs::read_dir(&cache).unwrap().flatten().collect();
    assert_eq!(
        pushed.len(),
        1,
        "one binary, in a directory named by its hash"
    );
    let name = pushed[0].file_name().into_string().unwrap();
    assert_eq!(name.len(), 64);
    assert_eq!(
        std::fs::read(pushed[0].path().join("xcom")).unwrap(),
        std::fs::read(XCOM).unwrap()
    );
    assert_eq!(entry(&trust_list(&home), &worker_id)["via"], "ssh");
}

#[test]
fn via_ssh_to_a_machine_without_xcom_says_to_install_and_pairs_nothing() {
    let (home, worker) = (state_dir("none-home"), state_dir("none-worker"));
    let ssh = fake_ssh(&worker, false);
    let out = via_ssh(&home, &ssh, &[]);
    assert_eq!(out.status.code(), Some(125));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("--install"), "{said}");
    assert_eq!(trust_list(&home)["devices"].as_array().unwrap().len(), 0);
}

#[test]
fn an_old_trust_file_loads_lists_without_a_record_and_keeps_its_lines_when_one_is_added() {
    let state = state_dir("old");
    let dir = state.join("xcom");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("trust");
    let old = std::fs::read_to_string("tests/fixtures/trust-v1").unwrap();
    std::fs::write(&file, &old).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let list = trust_list(&state);
    assert_eq!(list["devices"].as_array().unwrap().len(), 2, "{list}");
    let wrk = entry(
        &list,
        "L7YC7QC-LJ6YVOL-YQDDHKJ-CDN72TS-MXQRQ3E-OPT3NNT-MMHZ7QA-M452CAV",
    );
    assert!(
        wrk["via"].is_null() && wrk["at"].is_null(),
        "no record is not a made-up one"
    );
    let table = String::from_utf8(run(&state, &["trust", "list"]).stdout).unwrap();
    assert!(table.contains("VIA") && table.contains("WHEN"), "{table}");
    assert!(table.lines().nth(1).unwrap().contains("  -  "), "{table}");

    let me = device_id(&state_dir("old-other"));
    let added = run(
        &state,
        &["trust", "add", &me, "--name", "new", "--role", "worker"],
    );
    assert!(added.status.success());
    let after = std::fs::read_to_string(&file).unwrap();
    for line in old.lines().filter(|l| !l.starts_with('#')) {
        assert!(after.contains(line), "{line} survives in {after}");
    }
    assert_eq!(entry(&trust_list(&state), &me)["via"], "manual");
}
