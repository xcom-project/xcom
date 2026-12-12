#![cfg(target_os = "linux")]
//! `XCOM_STATE_DIR` through the real binary: two identities on one box, kept
//! apart by it, pair and run over a loopback TLS worker while the command
//! still sees the caller's own `XDG_STATE_HOME`.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use serde_json::Value;

mod support;

const XCOM: &str = env!("CARGO_BIN_EXE_xcom");

fn xcom(state: &Path, xdg: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(XCOM);
    command
        .args(args)
        .env("XCOM_STATE_DIR", state)
        .env("XDG_STATE_HOME", xdg)
        .env("HOME", xdg.with_file_name("login"))
        .env_remove("XDG_CACHE_HOME")
        .env_remove("XCOM_WORKER_SOURCE")
        .env_remove("XDG_CONFIG_HOME");
    command
}

fn id_of(state: &Path, xdg: &Path) -> String {
    let out = xcom(state, xdg, &["id"]).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn trust(state: &Path, xdg: &Path, id: &str, name: &str, role: &str) {
    let status = xcom(
        state,
        xdg,
        &["trust", "add", id, "--name", name, "--role", role],
    )
    .stdout(Stdio::null())
    .status()
    .unwrap();
    assert!(status.success());
}

struct Serving {
    child: Child,
    port: u16,
}

impl Serving {
    fn start(state: &Path, xdg: &Path) -> Serving {
        let mut child = xcom(state, xdg, &["serve", "--listen", "127.0.0.1:0", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let listening: Value = serde_json::from_str(&line).unwrap();
        let port = listening["listening"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        Serving { child, port }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `xcom run` of a command that writes the `XDG_STATE_HOME` it sees to
/// `seen`, against the worker.
fn run_probe(state: &Path, xdg: &Path, port: u16, seen: &Path) -> std::process::Output {
    let workers = format!("tls:127.0.0.1:{port}");
    let script = format!("printf %s \"$XDG_STATE_HOME\" > {}", seen.display());
    xcom(
        state,
        xdg,
        &["run", "--workers", &workers, "--", "sh", "-c", &script],
    )
    .output()
    .unwrap()
}

/// `xcom doctor` against the worker: exit 0 only if its TLS session opens.
fn doctor(state: &Path, xdg: &Path, port: u16) -> std::process::Output {
    let worker = format!("tls:127.0.0.1:{port}");
    xcom(state, xdg, &["doctor", &worker, "--json"])
        .output()
        .unwrap()
}

#[test]
fn two_identities_on_one_box_pair_and_run_while_the_command_keeps_the_callers_xdg_state_home() {
    let root = support::Tmp::new("xcom-state-dir", "box");
    let (home, worker, xdg) = (root.join("home"), root.join("worker"), root.join("xdg"));
    std::fs::create_dir_all(&xdg).unwrap();
    let (home_id, worker_id) = (id_of(&home, &xdg), id_of(&worker, &xdg));
    assert_ne!(home_id, worker_id);
    trust(&home, &xdg, &worker_id, "worker", "worker");
    trust(&worker, &xdg, &home_id, "mac", "home");

    let serving = Serving::start(&worker, &xdg);
    let seen = root.join("seen");
    let paired = doctor(&home, &xdg, serving.port);
    assert!(
        paired.status.success(),
        "{}",
        String::from_utf8_lossy(&paired.stdout)
    );
    let out = run_probe(&home, &xdg, serving.port, &seen);

    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        xdg.to_str().unwrap()
    );
    assert!(home.join("device.key").is_file());
    assert!(worker.join("device.key").is_file());
    assert_eq!(
        std::fs::read_dir(&xdg).unwrap().count(),
        0,
        "nothing of xcom's went to XDG_STATE_HOME"
    );
}

#[test]
fn a_third_identity_that_the_worker_never_paired_is_refused() {
    let root = support::Tmp::new("xcom-state-dir", "stranger");
    let (home, worker, other, xdg) = (
        root.join("home"),
        root.join("worker"),
        root.join("other"),
        root.join("xdg"),
    );
    std::fs::create_dir_all(&xdg).unwrap();
    let (home_id, worker_id) = (id_of(&home, &xdg), id_of(&worker, &xdg));
    trust(&home, &xdg, &worker_id, "worker", "worker");
    trust(&worker, &xdg, &home_id, "mac", "home");
    let other_id = id_of(&other, &xdg);
    trust(&other, &xdg, &worker_id, "worker", "worker");
    assert_ne!(other_id, home_id);

    let serving = Serving::start(&worker, &xdg);
    let out = doctor(&other, &xdg, serving.port);

    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("refused this machine"));
}
