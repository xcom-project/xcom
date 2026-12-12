#![cfg(target_os = "linux")]
//! A worker source that is still pending when the run starts: a spread's grant
//! that is placing. The command starts at once with home alone, and the source
//! is read again until it says what it offers (docs/spec/README.md, "Worker
//! source"). The spread trial of 2026-11-30 lost 1.0 to 2.1 s of every sweep run
//! because the scheduler started xcom only once the grant was up.

mod common;

use std::io::{BufRead, BufReader, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Scratch, XCOM};
use rustix::process::{test_kill_process, Pid};
use serde_json::Value;
use xcom::device::DeviceKey;
use xcom::serve::{
    Server, ServerHandle, ServerSettings, DEFAULT_REFUSAL_WINDOW, DEFAULT_SETUP_TIMEOUT,
};
use xcom::tls::Identity;

const PENDING: &str = r#"{"workers":[],"pending":true}"#;
const UNIT: &str = "printf 'unit %s\\n' \"$1\"\n";

/// `common::xcom` with HOME beside `root`, where `xcom serve` keeps its sessions.
fn xcom(root: &Path) -> Command {
    let mut command = common::xcom(root);
    command.env("HOME", Scratch::home_beside(root));
    command
}

fn device_id(root: &Path) -> String {
    let out = xcom(root).args(["id", "--json"]).output().unwrap();
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    said["device_id"].as_str().unwrap().to_string()
}

fn trust(root: &Path, (id, role): (&str, &str)) {
    let status = xcom(root)
        .args(["trust", "add", id, "--name", "w", "--role", role])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

/// A paired worker on loopback, and the home that trusts it.
struct Pair {
    home: Scratch,
    worker: Scratch,
    serve: Child,
    port: u16,
}

impl Pair {
    fn new(name: &str) -> Pair {
        let (home, worker) = (
            Scratch::new(&format!("{name}-home")),
            Scratch::new(&format!("{name}-worker")),
        );
        let (home_id, worker_id) = (device_id(home.path()), device_id(worker.path()));
        trust(home.path(), (&worker_id, "worker"));
        trust(worker.path(), (&home_id, "home"));
        let mut serve = xcom(worker.path())
            .args(["serve", "--listen", "127.0.0.1:0", "--json", "--no-mdns"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(serve.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let said: Value = serde_json::from_str(&line).unwrap();
        let port = said["listening"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let pair = Pair {
            home,
            worker,
            serve,
            port,
        };
        let listing = pair.listing(pair.port, &worker_id);
        std::fs::write(pair.home.path().join("workers.json"), listing).unwrap();
        pair
    }

    fn listing(&self, port: u16, id: &str) -> String {
        format!(
            r#"{{"workers":[{{"name":"w","addresses":["127.0.0.1"],"tls_port":{port},"device_id":"{id}","arch":"{}"}}],"pending":false}}"#,
            std::env::consts::ARCH
        )
    }

    /// A source that says pending until `ready` exists, then prints `workers.json`.
    fn source(&self) -> String {
        let dir = self.home.path().display();
        format!("if [ -e '{dir}/ready' ]; then cat '{dir}/workers.json'; else echo '{PENDING}'; fi")
    }

    /// `xcom run --source SOURCE --place remote` over a command that places a
    /// unit at once and another 6 s later; `ready` appears after `join_after`.
    /// The 5 s between the listing and the second unit is the worker's time to
    /// be admitted: 2 s was too short with the whole suite running (2026-11-30).
    fn run(&self, join_after: Duration) -> (Output, Vec<Value>) {
        let unit = self.home.script("unit", UNIT);
        let log = self.home.path().join("xcom.jsonl");
        let child = self.command((&unit, &log)).spawn().unwrap();
        std::thread::sleep(join_after);
        std::fs::write(self.home.path().join("ready"), "").unwrap();
        let out = child.wait_with_output().unwrap();
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        let log = lines
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (out, log)
    }

    fn command(&self, (unit, log): (&PathBuf, &PathBuf)) -> Command {
        let script = r#""$0" exec -- "$1" 1; sleep 6; "$0" exec -- "$1" 2"#;
        let mut cmd = xcom(self.home.path());
        cmd.current_dir(self.home.path())
            .env("XCOM_PLACE", unit)
            .args([
                "run",
                "--source",
                &self.source(),
                "--place",
                "remote",
                "--log",
            ])
            .arg(log)
            .args(["--", "sh", "-c", script, XCOM])
            .arg(unit)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = self.serve.kill();
        let _ = self.serve.wait();
    }
}

fn placements(log: &[Value]) -> Vec<(String, String)> {
    let mut seen: Vec<(String, String)> = log
        .iter()
        .map(|l| {
            (
                l["placement"].as_str().unwrap_or("").to_string(),
                l["worker"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    seen.sort();
    seen
}

#[test]
fn a_pending_source_starts_the_command_at_home_and_its_worker_joins_once_listed() {
    let pair = Pair::new("pending-join");
    let (out, log) = pair.run(Duration::from_secs(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(out.stdout, b"unit 1\nunit 2\n", "stderr: {stderr}");
    assert_eq!(
        placements(&log),
        [
            ("home".into(), String::new()),
            ("remote".into(), "w".into())
        ],
        "unit 1 ran at home before the worker was listed, unit 2 on it: {log:?} {stderr}"
    );
}

/// The rule that stops a run whose offered workers all failed is a rule for
/// the start. A worker a pending source lists once the command runs and that
/// cannot be used is left out, and the command finishes at home.
#[test]
fn a_worker_listed_late_that_cannot_be_used_leaves_the_run_at_home() {
    let pair = Pair::new("pending-dead");
    let listing = pair.listing(closed_port(), &device_id(pair.worker.path()));
    std::fs::write(pair.home.path().join("workers.json"), listing).unwrap();
    let (out, log) = pair.run(Duration::from_secs(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(out.stdout, b"unit 1\nunit 2\n", "stderr: {stderr}");
    assert!(!stderr.contains("nothing was started"), "{stderr}");
    assert_eq!(
        placements(&log),
        [
            ("home".into(), String::new()),
            ("home".into(), String::new())
        ],
        "{log:?}"
    );
}

/// A loopback port nothing listens on.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[test]
fn a_source_answer_without_pending_is_refused_with_the_field_named() {
    let home = Scratch::new("pending-missing");
    let out = xcom(home.path())
        .current_dir(home.path())
        .args(["run", "--source", r#"echo '{"workers": []}'"#, "--", "true"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("pending"), "stderr: {stderr}");
}

#[test]
fn a_non_object_source_answer_is_refused() {
    let home = Scratch::new("pending-array");
    let out = xcom(home.path())
        .current_dir(home.path())
        .args(["run", "--source", "echo '[[],false]'", "--", "true"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stderr: {stderr}");
    assert!(stderr.contains("pending"), "stderr: {stderr}");
}

#[test]
fn a_late_ssh_worker_is_left_out_as_non_tls_with_machine_event() {
    let home = Scratch::new("pending-ssh-late");
    let dir = home.path();
    let listing = format!(
        r#"{{"workers":[{{"name":"ssh-late","addresses":["127.0.0.1"],"login":"u","worker_account":"agents","host_key":"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest","arch":"{}"}}],"pending":false}}"#,
        std::env::consts::ARCH
    );
    std::fs::write(dir.join("workers.json"), listing).unwrap();
    let source = format!(
        "if [ -e '{d}/ready' ]; then cat '{d}/workers.json'; else echo '{PENDING}'; fi",
        d = dir.display()
    );
    let unit = home.script("unit", UNIT);
    let log = dir.join("xcom.jsonl");
    let events = dir.join("events.ndjson");
    let script = r#""$0" exec -- "$1" 1; sleep 1; "$0" exec -- "$1" 2"#;
    let child = xcom(dir)
        .current_dir(dir)
        .env("XCOM_PLACE", &unit)
        .args(["run", "--source", &source, "--place", "remote", "--log"])
        .arg(&log)
        .arg("--events")
        .arg(&events)
        .args(["--", "sh", "-c", script, XCOM])
        .arg(&unit)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(dir.join("ready"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(out.stdout, b"unit 1\nunit 2\n", "stderr: {stderr}");
    assert!(
        stderr.contains(
            "xcom: worker ssh-late: a worker that joins after the start must be a TLS worker; left out"
        ),
        "stderr: {stderr}"
    );
    let event_lines = std::fs::read_to_string(&events).unwrap_or_default();
    let machine_event = event_lines
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| e["event"] == "machine" && e["machine"] == "ssh-late");
    let event = machine_event.unwrap_or_else(|| panic!("no machine event in {event_lines}"));
    assert_eq!(event["state"], "left_out");
    assert_eq!(event["reason"], "not_admitted");
    assert_eq!(
        event["why"],
        "a worker that joins after the start must be a TLS worker"
    );
}

fn read_pid_file(path: &Path) -> i32 {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .trim()
        .parse()
        .unwrap()
}

fn process_is_gone(pid: i32) -> bool {
    let Some(raw) = Pid::from_raw(pid) else {
        return true;
    };
    if test_kill_process(raw) == Err(rustix::io::Errno::SRCH) {
        return true;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.trim_start().bytes().next())
                == Some(b'Z')
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

struct KillGroupOnDrop(u32);

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        let _ = xcom::signals::send_group(self.0, libc::SIGKILL);
        let _ = xcom::signals::send(self.0, libc::SIGKILL);
    }
}

#[test]
fn a_source_answer_with_a_duplicate_key_is_refused() {
    let home = Scratch::new("pending-dup-key");
    let out = xcom(home.path())
        .current_dir(home.path())
        .args([
            "run",
            "--source",
            r#"echo '{"workers":[],"pending":true,"pending":false}'"#,
            "--",
            "true",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("duplicate") && stderr.contains("pending"),
        "stderr: {stderr}"
    );
}

#[test]
fn a_blocking_second_source_read_is_killed_and_reaped_on_shutdown() {
    let home = Scratch::new("pending-block");
    let dir = home.path();
    let d = dir.display();
    let source = format!(
        "if [ ! -e '{d}/seen1' ]; then : > '{d}/seen1'; echo '{PENDING}'; \
         else sleep 60 & echo $! > '{d}/child.pid.tmp' && mv '{d}/child.pid.tmp' '{d}/child.pid'; \
         echo $$ > '{d}/shell.pid.tmp' && mv '{d}/shell.pid.tmp' '{d}/shell.pid'; wait; fi"
    );
    let wait_cmd = format!(
        "i=0; while [ ! -e '{d}/shell.pid' ] || [ ! -e '{d}/child.pid' ]; do \
         sleep 0.05; i=$((i+1)); [ $i -lt 200 ] || exit 1; done"
    );
    let started = Instant::now();
    let out = xcom(dir)
        .current_dir(dir)
        .args(["run", "--source", &source, "--", "sh", "-c", &wait_cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        elapsed < Duration::from_secs(10),
        "run waited {elapsed:?} for blocking source; stderr: {stderr}"
    );
    let shell_pid = Pid::from_raw(read_pid_file(&dir.join("shell.pid"))).unwrap();
    assert_eq!(
        test_kill_process(shell_pid),
        Err(rustix::io::Errno::SRCH),
        "source shell survived shutdown"
    );
    let child_pid = read_pid_file(&dir.join("child.pid"));
    let until = Instant::now() + Duration::from_secs(2);
    while !process_is_gone(child_pid) {
        assert!(Instant::now() < until, "source child survived shutdown");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_setsid_source_helper_holding_stdout_does_not_hang_run_exit() {
    let home = Scratch::new("pending-setsid-helper");
    let dir = home.path();
    let d = dir.display();
    let source = format!(
        "if [ ! -e '{d}/seen1' ]; then : > '{d}/seen1'; echo '{PENDING}'; \
         else setsid sh -c 'echo $$ > \"{d}/helper.pid.tmp\" && mv \"{d}/helper.pid.tmp\" \"{d}/helper.pid\"; sleep 60' 2>/dev/null & wait; fi"
    );
    let wait_cmd = format!(
        "i=0; while [ ! -e '{d}/helper.pid' ]; do \
         sleep 0.05; i=$((i+1)); [ $i -lt 200 ] || exit 1; done"
    );
    let started = Instant::now();
    let out = xcom(dir)
        .current_dir(dir)
        .args(["run", "--source", &source, "--", "sh", "-c", &wait_cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let helper_pid = read_pid_file(&dir.join("helper.pid"));
    let _cleanup = KillGroupOnDrop(helper_pid as u32);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        elapsed < Duration::from_secs(10),
        "run waited {elapsed:?} for setsid helper holding stdout; stderr: {stderr}"
    );
}

#[test]
fn a_pending_source_starts_fingerprints_before_listing_a_worker_and_cancels_on_exit() {
    use std::os::unix::fs::PermissionsExt;

    let home = Scratch::new("pending-fp-hang");
    let dir = home.path();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let d = dir.display();
    let fake_cc = bin.join("cc");
    std::fs::write(
        &fake_cc,
        format!(
            "#!/bin/sh\nsleep 60 &\necho $! > '{d}/cc-child.pid.tmp' && mv '{d}/cc-child.pid.tmp' '{d}/cc-child.pid'\necho $$ > '{d}/cc.pid.tmp' && mv '{d}/cc.pid.tmp' '{d}/cc.pid'\nwait\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_cc, std::fs::Permissions::from_mode(0o700)).unwrap();

    let source = format!("echo '{PENDING}'");
    let wait_cmd = format!(
        "i=0; while [ ! -e '{d}/cc.pid' ] || [ ! -e '{d}/cc-child.pid' ]; do \
         sleep 0.05; i=$((i+1)); [ $i -lt 200 ] || exit 1; done"
    );
    let path_env = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let started = Instant::now();
    let out = xcom(dir)
        .current_dir(dir)
        .env("PATH", path_env)
        .args(["run", "--source", &source, "--", "sh", "-c", &wait_cmd])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let cc_pid = read_pid_file(&dir.join("cc.pid"));
    let _cleanup_cc = KillGroupOnDrop(cc_pid as u32);
    let cc_child_pid = read_pid_file(&dir.join("cc-child.pid"));
    let _cleanup_child = KillGroupOnDrop(cc_child_pid as u32);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        elapsed < Duration::from_secs(10),
        "run waited {elapsed:?} for hanging fingerprint probe; stderr: {stderr}"
    );
    assert_eq!(
        test_kill_process(Pid::from_raw(cc_pid).unwrap()),
        Err(rustix::io::Errno::SRCH),
        "hanging cc probe {cc_pid} survived shutdown"
    );
    let until = Instant::now() + Duration::from_secs(2);
    while !process_is_gone(cc_child_pid) {
        assert!(
            Instant::now() < until,
            "hanging cc probe child {cc_child_pid} survived shutdown"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Accepts TCP connections and holds them open without replying, simulating a
/// stalled TLS endpoint.
struct StalledListener {
    port: u16,
    stop: Arc<AtomicBool>,
    _held: Arc<std::sync::Mutex<Vec<TcpStream>>>,
}

impl StalledListener {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&held);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => sink.lock().unwrap().push(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        StalledListener {
            port,
            stop,
            _held: held,
        }
    }
}

impl Drop for StalledListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_stalled_late_worker_does_not_hide_a_healthy_worker_listed_later() {
    let pair = Pair::new("pending-stalled");
    let stalled = StalledListener::start();
    let worker_id = device_id(pair.worker.path());
    let arch = std::env::consts::ARCH;
    let step1 = format!(
        r#"{{"workers":[{{"name":"stalled","addresses":["127.0.0.1"],"tls_port":{},"device_id":"{worker_id}","arch":"{arch}"}}],"pending":true}}"#,
        stalled.port
    );
    let step2 = format!(
        r#"{{"workers":[{{"name":"stalled","addresses":["127.0.0.1"],"tls_port":{},"device_id":"{worker_id}","arch":"{arch}"}},{{"name":"w","addresses":["127.0.0.1"],"tls_port":{},"device_id":"{worker_id}","arch":"{arch}"}}],"pending":false}}"#,
        stalled.port, pair.port
    );
    let dir = pair.home.path();
    std::fs::write(dir.join("step1.json"), step1).unwrap();
    std::fs::write(dir.join("step2.json"), step2).unwrap();
    let d = dir.display();
    let source = format!(
        "if [ -e '{d}/step2' ]; then cat '{d}/step2.json'; \
         elif [ -e '{d}/step1' ]; then cat '{d}/step1.json'; \
         else echo '{PENDING}'; fi"
    );
    let unit = pair.home.script("unit", UNIT);
    let log = dir.join("xcom.jsonl");
    let script = r#""$0" exec -- "$1" 1; sleep 6; "$0" exec -- "$1" 2"#;
    let child = xcom(dir)
        .current_dir(dir)
        .env("XCOM_PLACE", &unit)
        .args(["run", "--source", &source, "--place", "remote", "--log"])
        .arg(&log)
        .args(["--", "sh", "-c", script, XCOM])
        .arg(&unit)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(dir.join("step1"), "").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(dir.join("step2"), "").unwrap();
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(out.stdout, b"unit 1\nunit 2\n", "stderr: {stderr}");
    let lines = std::fs::read_to_string(&log).unwrap_or_default();
    let log: Vec<Value> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        placements(&log),
        [
            ("home".into(), String::new()),
            ("remote".into(), "w".into())
        ],
        "healthy worker must join while stalled endpoint is still probing: {log:?} {stderr}"
    );
}

#[test]
fn a_stalled_worker_in_the_first_pending_answer_does_not_block_the_command_or_healthy_workers() {
    let pair = Pair::new("pending-first-stalled");
    let stalled = StalledListener::start();
    let worker_id = device_id(pair.worker.path());
    let arch = std::env::consts::ARCH;
    let first = format!(
        r#"{{"workers":[{{"name":"stalled","addresses":["127.0.0.1"],"tls_port":{},"device_id":"{worker_id}","arch":"{arch}"}},{{"name":"w","addresses":["127.0.0.1"],"tls_port":{},"device_id":"{worker_id}","arch":"{arch}"}}],"pending":true}}"#,
        stalled.port, pair.port
    );
    let final_list = first.replace(r#""pending":true"#, r#""pending":false"#);
    let dir = pair.home.path();
    std::fs::write(dir.join("first.json"), first).unwrap();
    std::fs::write(dir.join("final.json"), final_list).unwrap();
    let d = dir.display();
    let source = format!(
        "if [ ! -e '{d}/seen1' ]; then : > '{d}/seen1'; cat '{d}/first.json'; else cat '{d}/final.json'; fi"
    );
    let unit = pair.home.script("unit", UNIT);
    let log = dir.join("xcom.jsonl");
    let script = r#""$0" exec -- "$1" 1; sleep 6; "$0" exec -- "$1" 2"#;
    let started = Instant::now();
    let mut child = xcom(dir)
        .current_dir(dir)
        .env("XCOM_PLACE", &unit)
        .args(["run", "--source", &source, "--place", "remote", "--log"])
        .arg(&log)
        .args(["--", "sh", "-c", script, XCOM])
        .arg(&unit)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first_line = String::new();
    stdout.read_line(&mut first_line).unwrap();
    let first_unit_elapsed = started.elapsed();
    assert_eq!(first_line, "unit 1\n");
    assert!(
        first_unit_elapsed < Duration::from_secs(4),
        "first pending answer stalled command start for {first_unit_elapsed:?}"
    );

    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(rest, "unit 2\n", "stderr: {stderr}");

    let lines = std::fs::read_to_string(&log).unwrap_or_default();
    let log: Vec<Value> = lines
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        placements(&log),
        [
            ("home".into(), String::new()),
            ("remote".into(), "w".into())
        ],
        "healthy worker in first pending answer must join via late path: {log:?} {stderr}"
    );
}

struct SilentWorker {
    port: u16,
    server: ServerHandle,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SilentWorker {
    fn drop(&mut self) {
        self.server.stop();
        self.thread.take().unwrap().join().unwrap();
    }
}

#[test]
fn eight_tls_workers_without_hello_do_not_hold_the_ninth_out() {
    let pair = Pair::new("pending-no-hello");
    let dir = pair.home.path();
    let worker_dir = pair.worker.path();
    let worker_id = device_id(worker_dir);
    let state = worker_dir.join("state");
    let identity = Identity::new(&DeviceKey::load(&state.join("device.key")).unwrap()).unwrap();
    let setups = Arc::new(AtomicUsize::new(0));
    let agent = pair.home.script("silent", "exec sleep 60\n");
    let mut silent = Vec::new();
    for index in 0..8 {
        let count = Arc::clone(&setups);
        let server = Server::bind(
            identity.clone(),
            ServerSettings {
                listen: "127.0.0.1:0".into(),
                store: state.join("trust"),
                agent_exe: agent.clone(),
                sessions: worker_dir.join(format!("sessions-{index}")),
                max_sessions: 1,
                setup_timeout: DEFAULT_SETUP_TIMEOUT,
                refusal_window: DEFAULT_REFUSAL_WINDOW,
            },
        )
        .unwrap()
        .with_log(move |line| {
            if line.starts_with("session for ") {
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        silent.push(SilentWorker {
            port: server.local_addr().unwrap().port(),
            server: server.handle().unwrap(),
            thread: Some(std::thread::spawn(move || server.serve())),
        });
    }
    let worker = |name, port| {
        serde_json::json!({
            "name": name, "addresses": ["127.0.0.1"], "tls_port": port,
            "device_id": worker_id, "arch": std::env::consts::ARCH,
        })
    };
    let mut workers: Vec<_> = silent
        .iter()
        .enumerate()
        .map(|(n, w)| worker(format!("silent-{n}"), w.port))
        .collect();
    workers.push(worker("w".into(), pair.port));
    let source = format!(
        "echo '{}'",
        serde_json::json!({"workers": workers, "pending": true})
    );
    let events = dir.join("events.jsonl");
    let out = xcom(dir)
        .current_dir(dir)
        .env("XCOM_MAX_CONNECT_US", "100000")
        .args(["run", "--source", &source, "--events"])
        .arg(&events)
        .args([
            "--",
            "sh",
            "-c",
            r#"
            for i in $(seq 250); do
                grep -q '"machine":"w","state":"connected"' "$1" && exit 0
                sleep 0.1
            done
            exit 1
        "#,
            "sh",
        ])
        .arg(&events)
        .output()
        .unwrap();
    assert_eq!(setups.load(Ordering::Relaxed), 8);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_failed_cached_tls_address_is_readmitted_via_another_listed_address() {
    let mut pair = Pair::new("cached-route-failed");
    let dir = pair.home.path();
    let listing = pair
        .listing(pair.port, &device_id(pair.worker.path()))
        .replace(r#"["127.0.0.1"]"#, r#"["127.0.0.1","127.0.0.2"]"#);
    let source = format!("echo '{listing}'");
    let run = || {
        xcom(dir)
            .current_dir(dir)
            .env("XCOM_MAX_CONNECT_US", "100000")
            .args(["run", "--source", &source, "--", "true"])
            .output()
            .unwrap()
    };
    let cached_address = || {
        let cache: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("state/workers.json")).unwrap())
                .unwrap();
        cache["workers"]["w"]["tls_route"]["address"].clone()
    };
    let first = run();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(cached_address(), "127.0.0.1");
    pair.serve.kill().unwrap();
    pair.serve.wait().unwrap();
    pair.serve = xcom(pair.worker.path())
        .args([
            "serve",
            "--listen",
            &format!("127.0.0.2:{}", pair.port),
            "--json",
            "--no-mdns",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut listening = String::new();
    BufReader::new(pair.serve.stdout.as_mut().unwrap())
        .read_line(&mut listening)
        .unwrap();
    assert!(listening.contains("127.0.0.2"), "{listening}");

    let next = run();
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert_eq!(cached_address(), "127.0.0.2");
}
