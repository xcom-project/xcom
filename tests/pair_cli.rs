#![cfg(target_os = "linux")]
//! `xcom pair` as a person or a program runs it: two real processes with
//! their own state directories, talking over loopback, answering the code
//! question on stdin.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use serde_json::Value;

mod support;

const XCOM: &str = env!("CARGO_BIN_EXE_xcom");
const WAIT: Duration = Duration::from_secs(20);

fn state_dir(name: &str) -> support::Tmp {
    support::Tmp::new("xcom-pair-cli", name)
}

struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Proc {
    fn start(state: &Path, args: &[&str]) -> Proc {
        Proc::start_env(state, args, &[])
    }

    fn start_env(state: &Path, args: &[&str], envs: &[(&str, &str)]) -> Proc {
        let mut child = Command::new(XCOM)
            .args(args)
            .envs(envs.iter().copied())
            .env("XDG_STATE_HOME", state)
            .env("HOME", state)
            .env_remove("XDG_CACHE_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let stdin = child.stdin.take();
        Proc {
            child,
            stdin,
            lines,
        }
    }

    /// The next event named `kind`; earlier ones are skipped.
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

    fn answer(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{text}").unwrap();
        stdin.flush().unwrap();
    }

    fn finish(mut self) -> i32 {
        drop(self.stdin.take());
        self.child.wait().unwrap().code().unwrap_or(-1)
    }
}

fn trust_list(state: &Path) -> Value {
    let out = Command::new(XCOM)
        .args(["trust", "list", "--json"])
        .env("XDG_STATE_HOME", state)
        .env("HOME", state)
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap()
}

fn start_pair(wrk: &Path, mac: &Path) -> (Proc, Proc, Value) {
    let waiting = Proc::start(
        wrk,
        &[
            "pair",
            "--accept",
            "--as",
            "worker",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "60",
            "--json",
        ],
    );
    let opened = waiting.event("waiting");
    let addr = opened["listen"].as_str().unwrap().to_string();
    let dialer = Proc::start(mac, &["pair", &addr, "--json"]);
    (waiting, dialer, opened)
}

#[test]
fn two_processes_that_show_one_code_and_get_y_pair_with_opposite_roles() {
    let (wrk, mac) = (state_dir("worker"), state_dir("mac"));
    let (mut waiting, mut dialer, opened) = start_pair(&wrk, &mac);
    assert_eq!(opened["role"], "worker");
    assert!(opened["window_secs"].as_u64().unwrap() <= 120);
    let (on_wrk, on_mac) = (waiting.event("code"), dialer.event("code"));
    assert_eq!(on_wrk["code"], on_mac["code"]);
    assert_eq!(on_wrk["code"].as_str().unwrap().len(), 6);
    waiting.answer("y");
    dialer.answer("y");
    let (paired_wrk, paired_mac) = (waiting.event("paired"), dialer.event("paired"));
    assert_eq!(waiting.finish(), 0);
    assert_eq!(dialer.finish(), 0);
    let noted = std::fs::read_to_string(mac.join("xcom/seen")).unwrap_or_default();
    assert!(
        noted.contains("127.0.0.1"),
        "the pairing noted the worker's spot: {noted}"
    );
    assert_eq!(paired_mac["roles"], serde_json::json!(["worker"]));
    assert_eq!(paired_wrk["roles"], serde_json::json!(["home"]));
    let mac_trusts = trust_list(&mac);
    assert_eq!(
        mac_trusts["devices"][0]["roles"],
        serde_json::json!(["worker"])
    );
    let wrk_trusts = trust_list(&wrk);
    assert_eq!(
        wrk_trusts["devices"][0]["roles"],
        serde_json::json!(["home"])
    );
    assert_eq!(
        mac_trusts["devices"][0]["device_id"],
        on_mac["peer"]["device_id"]
    );
}

#[test]
fn one_n_pairs_nothing_and_both_exit_with_an_error() {
    let (wrk, mac) = (state_dir("worker-n"), state_dir("mac-n"));
    let (mut waiting, mut dialer, _) = start_pair(&wrk, &mac);
    waiting.event("code");
    dialer.event("code");
    waiting.answer("y");
    dialer.answer("n");
    let failed = dialer.event("failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("nothing was paired"),
        "{failed}"
    );
    assert_ne!(dialer.finish(), 0);
    // The window stays open for another try; end it.
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
    assert_eq!(trust_list(&mac)["devices"], serde_json::json!([]));
    assert_eq!(trust_list(&wrk)["devices"], serde_json::json!([]));
}

#[test]
fn an_address_with_no_window_says_what_to_run() {
    let mac = state_dir("mac-none");
    let out = Command::new(XCOM)
        .args(["pair", "127.0.0.1:1"])
        .env("XDG_STATE_HOME", &mac)
        .env("HOME", &mac)
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("xcom pair --accept"), "{stderr}");
    assert!(out.stdout.is_empty(), "nothing on stdout: {:?}", out.stdout);
}

#[test]
fn a_window_of_one_second_closes_and_says_so() {
    let wrk = state_dir("worker-short");
    let started = std::time::Instant::now();
    let out = Command::new(XCOM)
        .args([
            "pair",
            "--accept",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "1",
        ])
        .env("XDG_STATE_HOME", &wrk)
        .env("HOME", &wrk)
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(started.elapsed() < Duration::from_secs(5));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("window is closed"), "{stderr}");
}

#[test]
fn a_window_asked_for_an_hour_is_cut_to_two_minutes() {
    let wrk = state_dir("worker-cap");
    let waiting = Proc::start(
        &wrk,
        &[
            "pair",
            "--accept",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "3600",
            "--json",
        ],
    );
    let opened = waiting.event("waiting");
    assert_eq!(opened["window_secs"], 120);
    let mut waiting = waiting;
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
}

/// The code screen names both machines, so a person can tell which window
/// this machine reached and which machine reached this window.
#[test]
fn each_code_event_names_both_machines_the_other_screen_must_show_swapped() {
    let (wrk, mac) = (state_dir("worker-ids"), state_dir("mac-ids"));
    let (mut waiting, mut dialer, opened) = start_pair(&wrk, &mac);
    let (on_wrk, on_mac) = (waiting.event("code"), dialer.event("code"));
    assert_eq!(on_wrk["own"]["device_id"], opened["device_id"]);
    assert_eq!(
        on_mac["peer"]["device_id"], opened["device_id"],
        "the window's ID is on the dialer's screen"
    );
    assert_eq!(on_wrk["peer"]["device_id"], on_mac["own"]["device_id"]);
    waiting.answer("n");
    dialer.answer("n");
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
    let _ = dialer.finish();
}

#[test]
fn the_human_code_screen_shows_both_short_ids_beside_the_digits() {
    let (wrk, mac) = (state_dir("worker-human"), state_dir("mac-human"));
    let waiting = Proc::start(
        &wrk,
        &[
            "pair",
            "--accept",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "30",
            "--json",
        ],
    );
    let opened = waiting.event("waiting");
    let addr = opened["listen"].as_str().unwrap();
    let window_id = opened["device_id"].as_str().unwrap()[..7].to_string();
    let mut dialer = Command::new(XCOM)
        .args(["pair", addr])
        .env("XDG_STATE_HOME", &mac)
        .env("HOME", &mac)
        .env_remove("XDG_CACHE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dialer.stdin.take().unwrap(), "n").unwrap();
    let out = dialer.wait_with_output().unwrap();
    let screen = String::from_utf8_lossy(&out.stderr);
    assert!(screen.contains("Code:"), "{screen}");
    assert!(
        screen.contains(&window_id),
        "the window's ID is not on the dialer's screen: {screen}"
    );
    assert!(
        screen.contains("This machine") && screen.contains("Other machine"),
        "{screen}"
    );
    let mut waiting = waiting;
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
}

#[test]
fn the_human_code_screen_shows_enough_of_each_id_that_a_lookalike_cannot_be_ground() {
    let (wrk, mac) = (state_dir("worker-long"), state_dir("mac-long"));
    let waiting = Proc::start(
        &wrk,
        &[
            "pair",
            "--accept",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "30",
            "--json",
        ],
    );
    let opened = waiting.event("waiting");
    let addr = opened["listen"].as_str().unwrap();
    // Three groups of seven: 20 characters of ID and one check character
    // after each thirteen.
    let window_id = opened["device_id"].as_str().unwrap()[..23].to_string();
    let mut dialer = Command::new(XCOM)
        .args(["pair", addr])
        .env("XDG_STATE_HOME", &mac)
        .env("HOME", &mac)
        .env_remove("XDG_CACHE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(dialer.stdin.take().unwrap(), "n").unwrap();
    let out = dialer.wait_with_output().unwrap();
    let screen = String::from_utf8_lossy(&out.stderr);
    assert!(
        screen.contains(&window_id),
        "fewer than 20 characters of the window's ID are on the dialer's screen: {screen}"
    );
    let mut waiting = waiting;
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
}

fn mdns_env(port: &str) -> [(&str, &str); 1] {
    [("XCOM_MDNS_TEST_PORT", port)]
}

#[test]
fn two_windows_that_claim_one_name_force_a_choice_and_nothing_is_paired() {
    let (wrk, mac) = (state_dir("worker-twin"), state_dir("mac-twin"));
    let mdns = "35431";
    let waiting = Proc::start_env(
        &wrk,
        &[
            "pair",
            "--accept",
            "--as",
            "worker",
            "--listen",
            "127.0.0.1:0",
            "--window",
            "60",
            "--json",
        ],
        &mdns_env(mdns),
    );
    let opened = waiting.event("waiting");
    let (id, name) = (
        opened["device_id"].as_str().unwrap(),
        opened["name"].as_str().unwrap(),
    );
    // The spoofer copies the instance name, the ID and the name from the
    // real window's record, and points the port at itself.
    let (spoof_port, spoof_calls) = support::dead_port();
    let instance = format!("{name}-{}-pair", id[..7].to_ascii_lowercase());
    let _spoof = support::forge(
        mdns.parse().unwrap(),
        &instance,
        spoof_port,
        &[
            ("v", "5"),
            ("id", id),
            ("name", name),
            ("mode", "pair"),
            ("arch", std::env::consts::ARCH),
            ("role", "worker"),
        ],
    );
    std::thread::sleep(Duration::from_millis(500));
    let out = Command::new(XCOM)
        .args(["pair", "--json"])
        .env("XDG_STATE_HOME", &mac)
        .env("HOME", &mac)
        .env_remove("XDG_CACHE_HOME")
        .env("XCOM_MDNS_TEST_PORT", mdns)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let real_port = opened["listen"]
        .as_str()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap();
    assert!(
        stdout.contains("waiting to pair")
            && stdout.contains(real_port)
            && stdout.contains(&spoof_port.to_string()),
        "both windows are listed so the person chooses: {stdout}"
    );
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        spoof_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the spoofer was sent something: a pairing was tried with no choice made"
    );
    assert_eq!(trust_list(&mac)["devices"], serde_json::json!([]));
    let mut waiting = waiting;
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
}

#[test]
fn a_window_that_offers_the_dialer_the_worker_role_is_refused_without_role() {
    let (wrk, mac) = (state_dir("worker-home-offer"), state_dir("mac-home-offer"));
    let waiting = Proc::start(
        &wrk,
        &[
            "pair",
            "--accept",
            "--as",
            "home",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "30",
            "--json",
        ],
    );
    let addr = waiting.event("waiting")["listen"]
        .as_str()
        .unwrap()
        .to_string();
    let dialer = Proc::start(&mac, &["pair", &addr, "--json"]);
    let failed = dialer.event("failed");
    let error = failed["error"].as_str().unwrap();
    assert!(
        error.contains("--as worker"),
        "says how to be the worker on purpose: {error}"
    );
    assert_eq!(trust_list(&mac)["devices"], serde_json::json!([]));
    assert_eq!(trust_list(&wrk)["devices"], serde_json::json!([]));
    let mut waiting = waiting;
    let _ = waiting.child.kill();
    let _ = waiting.child.wait();
}

#[test]
fn a_dialer_that_asks_for_the_worker_role_gets_it() {
    let (wrk, mac) = (state_dir("worker-home-ok"), state_dir("mac-worker-ok"));
    let mut waiting = Proc::start(
        &wrk,
        &[
            "pair",
            "--accept",
            "--as",
            "home",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "30",
            "--json",
        ],
    );
    let addr = waiting.event("waiting")["listen"]
        .as_str()
        .unwrap()
        .to_string();
    let mut dialer = Proc::start(&mac, &["pair", &addr, "--as", "worker", "--json"]);
    waiting.event("code");
    dialer.event("code");
    waiting.answer("y");
    dialer.answer("y");
    assert_eq!(dialer.event("paired")["roles"], serde_json::json!(["home"]));
    assert_eq!(
        waiting.event("paired")["roles"],
        serde_json::json!(["worker"])
    );
    assert_eq!(waiting.finish(), 0);
    assert_eq!(dialer.finish(), 0);
}

#[test]
fn the_old_role_flag_still_sets_this_machines_role_and_warns() {
    let wrk = state_dir("worker-old-role");
    let mut child = Command::new(XCOM)
        .args([
            "pair",
            "--accept",
            "--role",
            "home",
            "--listen",
            "127.0.0.1:0",
            "--no-mdns",
            "--window",
            "30",
            "--json",
        ])
        .env("XDG_STATE_HOME", &wrk)
        .env("HOME", &wrk)
        .env_remove("XDG_CACHE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let opened: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(opened["role"], "home");
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("deprecated") && said.contains("--as home"),
        "{said}"
    );
}
