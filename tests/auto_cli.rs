#![cfg(target_os = "linux")]
//! `--workers auto` through the real binary: paired workers that mDNS finds
//! are used, pinned to their keys; an advertiser that is not paired never
//! gets a connection.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use xcom::device::DeviceKey;
use xcom::mdns::{Advert, Advertiser, Mode, Network};

mod support;

const XCOM: &str = env!("CARGO_BIN_EXE_xcom");

fn state_dir(name: &str) -> support::Tmp {
    support::Tmp::new("xcom-auto", name)
}

fn xcom(state: &Path, mdns_port: u16, args: &[&str]) -> Command {
    let mut command = Command::new(XCOM);
    command
        .args(args)
        .env("XDG_STATE_HOME", state)
        .env("HOME", state)
        .env_remove("XDG_CACHE_HOME")
        .env("XCOM_MDNS_TEST_PORT", mdns_port.to_string())
        .env_remove("XCOM_WORKER_SOURCE")
        .env_remove("XDG_CONFIG_HOME");
    command
}

fn id_of(state: &Path) -> String {
    let out = xcom(state, 1, &["id"]).output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn trust(state: &Path, id: &str, name: &str, role: &str) {
    let status = xcom(
        state,
        1,
        &["trust", "add", id, "--name", name, "--role", role],
    )
    .stdout(Stdio::null())
    .status()
    .unwrap();
    assert!(status.success());
}

/// A real `xcom serve` on loopback; the test announces it by mDNS, which a
/// loopback listener does not do for itself.
struct Serving {
    child: Child,
    port: u16,
}

impl Serving {
    fn start(state: &Path) -> Serving {
        Serving::start_on(state, "127.0.0.1")
    }

    fn start_on(state: &Path, address: &str) -> Serving {
        let listen = format!("{address}:0");
        let mut child = xcom(state, 1, &["serve", "--listen", &listen, "--json"])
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

/// A TCP listener that counts who connects.
fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    std::thread::spawn(move || {
        for _ in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
        }
    });
    (port, count)
}

fn advert(id: xcom::device::DeviceId, name: &str, port: u16) -> Advert {
    Advert {
        mode: Mode::Serve,
        id,
        name: name.into(),
        port,
        role: None,
        address: Some("127.0.0.1".parse().unwrap()),
    }
}

fn net(port: u16) -> Network {
    Network {
        port,
        loopback: true,
    }
}

#[test]
fn a_paired_worker_found_by_mdns_is_admitted_and_an_unpaired_advertiser_is_never_called() {
    let (home, worker) = (state_dir("home"), state_dir("worker"));
    let (home_id, worker_id) = (id_of(&home), id_of(&worker));
    trust(&home, &worker_id, "worker", "worker");
    trust(&worker, &home_id, "mac", "home");
    let serving = Serving::start(&worker);
    let (stranger_port, stranger_calls) = counting_listener();
    let mdns_port = 35411;
    let _wrk = Advertiser::start(
        &net(mdns_port),
        &advert(worker_id.parse().unwrap(), "worker", serving.port),
    )
    .unwrap();
    let _stranger = Advertiser::start(
        &net(mdns_port),
        &advert(DeviceKey::generate().unwrap().id(), "evil", stranger_port),
    )
    .unwrap();

    let out = xcom(&home, mdns_port, &["workers", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listing: Value = serde_json::from_slice(&out.stdout).unwrap();
    let workers = listing["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 1, "{listing}");
    assert_eq!(workers[0]["name"], "worker");
    assert_eq!(workers[0]["state"], "admitted", "{listing}");
    assert_eq!(workers[0]["address"], "127.0.0.1");

    // `--workers auto` runs the command, with the worker pooled.
    let run = xcom(
        &home,
        mdns_port,
        &["run", "--workers", "auto", "--", "true"],
    )
    .output()
    .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        stranger_calls.load(Ordering::SeqCst),
        0,
        "an advertiser that is not paired was connected to"
    );
}

#[test]
fn only_an_unpaired_advertiser_answers_so_auto_fails_and_never_calls_it() {
    let home = state_dir("home-lonely");
    let paired = DeviceKey::generate().unwrap().id().to_string();
    trust(&home, &paired, "worker", "worker");
    let (stranger_port, stranger_calls) = counting_listener();
    let mdns_port = 35412;
    let _stranger = Advertiser::start(
        &net(mdns_port),
        &advert(DeviceKey::generate().unwrap().id(), "evil", stranger_port),
    )
    .unwrap();
    let run = xcom(
        &home,
        mdns_port,
        &["run", "--workers", "auto", "--", "true"],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(69), "{stderr}");
    assert!(
        stderr.contains("worker cannot be used: not found on the network"),
        "{stderr}"
    );
    assert!(stderr.contains("--fallback-home"), "{stderr}");
    assert!(
        !stderr.contains("evil"),
        "an unpaired name was mentioned: {stderr}"
    );
    let fallback = xcom(
        &home,
        mdns_port,
        &["run", "--workers", "auto", "--fallback-home", "--", "true"],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&fallback.stderr);
    assert!(fallback.status.success(), "{stderr}");
    assert!(
        stderr.contains("worker: not found on the network"),
        "{stderr}"
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(stranger_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_bare_run_whose_paired_worker_is_not_found_warns_and_goes_on() {
    let home = state_dir("home-bare");
    let paired = DeviceKey::generate().unwrap().id().to_string();
    trust(&home, &paired, "worker", "worker");
    let run = xcom(&home, 35416, &["run", "--", "true"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{stderr}");
    assert!(
        stderr.contains("worker: not found on the network"),
        "{stderr}"
    );
    assert!(stderr.contains("1 worker problem"), "{stderr}");
}

#[test]
fn a_run_with_no_flags_and_nothing_paired_does_not_search() {
    let home = state_dir("home-none");
    let started = std::time::Instant::now();
    let run = xcom(&home, 35413, &["run", "--", "true"]).output().unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn auto_with_nothing_paired_says_how_to_pair() {
    let home = state_dir("home-auto-none");
    let run = xcom(&home, 35414, &["run", "--workers", "auto", "--", "true"])
        .output()
        .unwrap();
    assert!(run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("xcom pair"), "{stderr}");
}

#[test]
fn auto_cannot_be_mixed_with_named_workers() {
    let home = state_dir("home-mixed");
    let run = xcom(
        &home,
        35415,
        &["run", "--workers", "auto,loopback", "--", "true"],
    )
    .output()
    .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("alone"));
}

/// A paired worker (a real `xcom serve`), its home, and the mDNS port.
struct Paired {
    home: support::Tmp,
    /// The worker's state directory lives as long as the worker does.
    _worker_state: support::Tmp,
    worker_id: String,
    serving: Serving,
}

fn paired(name: &str) -> Paired {
    paired_on(name, "127.0.0.1")
}

fn paired_on(name: &str, address: &str) -> Paired {
    let (home, worker) = (
        state_dir(&format!("{name}-home")),
        state_dir(&format!("{name}-worker")),
    );
    let (home_id, worker_id) = (id_of(&home), id_of(&worker));
    trust(&home, &worker_id, "worker", "worker");
    trust(&worker, &home_id, "mac", "home");
    let serving = Serving::start_on(&worker, address);
    Paired {
        home,
        _worker_state: worker,
        worker_id,
        serving,
    }
}

fn announce_real(p: &Paired, mdns_port: u16) -> Advertiser {
    announce_real_at(p, mdns_port, "127.0.0.1")
}

fn announce_real_at(p: &Paired, mdns_port: u16, address: &str) -> Advertiser {
    let mut real = advert(p.worker_id.parse().unwrap(), "worker", p.serving.port);
    real.address = Some(address.parse().unwrap());
    Advertiser::start(&net(mdns_port), &real).unwrap()
}

fn forged_props<'a>(id: &'a str, name: &'a str, arch: &'a str) -> Vec<(&'static str, &'a str)> {
    vec![
        ("v", "5"),
        ("id", id),
        ("name", name),
        ("mode", "serve"),
        ("arch", arch),
    ]
}

fn listing(p: &Paired, mdns_port: u16) -> Value {
    let out = xcom(&p.home, mdns_port, &["workers", "--json"])
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

/// A listing and how long it took.
fn timed_listing(p: &Paired, mdns_port: u16) -> (Value, Duration) {
    let started = std::time::Instant::now();
    let listing = listing(p, mdns_port);
    (listing, started.elapsed())
}

#[test]
fn a_forged_record_with_a_real_id_and_a_dead_port_does_not_stop_the_real_worker() {
    let p = paired("forged-port");
    let mdns_port = 35421;
    let (dead, _) = support::dead_port();
    // "aaa" sorts before "worker", so a finder that takes the first record takes this one.
    let _forged = support::forge(
        mdns_port,
        "aaa-forged-serve",
        dead,
        &forged_props(&p.worker_id, "aaa", std::env::consts::ARCH),
    );
    let _real = announce_real(&p, mdns_port);
    let listing = listing(&p, mdns_port);
    let workers = listing["workers"].as_array().unwrap();
    assert_eq!(
        workers.len(),
        1,
        "one worker, however many records: {listing}"
    );
    assert_eq!(workers[0]["state"], "admitted", "{listing}");
}

#[test]
fn a_forged_record_with_another_architecture_does_not_fail_the_real_worker() {
    let p = paired("forged-arch");
    let mdns_port = 35422;
    let _forged = support::forge(
        mdns_port,
        "aaa-forged-serve",
        p.serving.port,
        &forged_props(&p.worker_id, "aaa", "riscv64"),
    );
    let _real = announce_real(&p, mdns_port);
    let listing = listing(&p, mdns_port);
    assert_eq!(listing["workers"][0]["state"], "admitted", "{listing}");
}

#[test]
fn a_failure_caused_by_a_forged_record_is_not_remembered_for_the_real_worker() {
    let p = paired("forged-cache");
    let mdns_port = 35423;
    let (dead, _) = support::dead_port();
    {
        let _forged = support::forge(
            mdns_port,
            "worker-forged-serve",
            dead,
            &forged_props(&p.worker_id, "worker", std::env::consts::ARCH),
        );
        let first = listing(&p, mdns_port);
        assert_ne!(
            first["workers"][0]["state"], "admitted",
            "only a forged record: {first}"
        );
    }
    std::thread::sleep(Duration::from_millis(500));
    let _real = announce_real(&p, mdns_port);
    let second = listing(&p, mdns_port);
    assert_eq!(
        second["workers"][0]["state"], "admitted",
        "the earlier failure was remembered for the name: {second}"
    );
}

#[test]
fn a_record_with_a_terminal_escape_in_it_never_reaches_the_terminal() {
    let p = paired("escape");
    let mdns_port = 35424;
    let evil_arch = "x86_64\u{1b}[2J\u{1b}]0;pwned\u{7}";
    let evil_name = "worker\nxcom: injected line";
    let _a = support::forge(
        mdns_port,
        "esc-a-serve",
        p.serving.port,
        &forged_props(&p.worker_id, "worker", evil_arch),
    );
    let _b = support::forge(
        mdns_port,
        "esc-b-serve",
        p.serving.port,
        &forged_props(&p.worker_id, evil_name, std::env::consts::ARCH),
    );
    for args in [
        &["workers"][..],
        &["run", "--workers", "auto", "--", "true"][..],
    ] {
        let out = xcom(&p.home, mdns_port, args).output().unwrap();
        for (stream, bytes) in [("stdout", &out.stdout), ("stderr", &out.stderr)] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !bytes.contains(&0x1b),
                "{args:?} {stream} has ESC: {text:?}"
            );
            assert!(!text.contains("pwned"), "{args:?} {stream}: {text:?}");
            assert!(!text.contains("injected"), "{args:?} {stream}: {text:?}");
        }
    }
}

#[test]
fn a_forged_record_that_answers_first_does_not_end_the_search_before_the_real_one() {
    let p = paired("forged-first");
    let mdns_port = 35425;
    let (dead, _) = support::dead_port();
    let _forged = support::forge(
        mdns_port,
        "aaa-forged-serve",
        dead,
        &forged_props(&p.worker_id, "aaa", std::env::consts::ARCH),
    );
    let child = xcom(&p.home, mdns_port, &["workers", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The real worker announces a moment after the forger, while the search
    // is still listening.
    std::thread::sleep(Duration::from_millis(200));
    let _real = announce_real(&p, mdns_port);
    let out = child.wait_with_output().unwrap();
    let listing: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(listing["workers"][0]["state"], "admitted", "{listing}");
}

/// Forged records that sort below the real one's address, more of them than
/// a finder will try if it tries addresses in order and stops at a count.
fn flood_below(p: &Paired, mdns_port: u16, count: u8) -> Vec<support::Forged> {
    let (silent, _) = support::silent_port();
    (2..2 + count)
        .map(|n| {
            support::forge_at(
                mdns_port,
                &format!("f{n}-forged-serve"),
                &format!("127.0.0.{n}"),
                silent,
                &forged_props(&p.worker_id, &format!("f{n}"), std::env::consts::ARCH),
            )
        })
        .collect()
}

#[test]
fn more_forged_records_than_the_tries_whose_addresses_sort_below_the_real_one_do_not_stop_it() {
    let p = paired_on("flood", "127.0.0.200");
    let mdns_port = 35426;
    // The same search with nothing in its way, measured on this box now. A
    // fixed limit met an idle box and missed a loaded one; this one moves
    // with the load. The baseline writes a note of the real address, which
    // would hide the flood, so the note goes before the flooded search.
    let _real = announce_real_at(&p, mdns_port, "127.0.0.200");
    let (quiet, baseline) = timed_listing(&p, mdns_port);
    assert_eq!(quiet["workers"][0]["state"], "admitted", "{quiet}");
    std::fs::remove_file(p.home.join("xcom/seen")).unwrap();
    let _flood = flood_below(&p, mdns_port, 12);
    let (listing, took) = timed_listing(&p, mdns_port);
    assert_eq!(listing["workers"][0]["state"], "admitted", "{listing}");
    assert_eq!(listing["workers"][0]["address"], "127.0.0.200", "{listing}");
    // The tries run at once, so the flood adds little to the baseline. One
    // after another the 12 silent ones would add 12 x 3 s. 9 s is the
    // allowance the old fixed 12 s left over a 3 s search on an idle box.
    assert!(
        took < baseline + Duration::from_secs(9),
        "flooded {took:?}, quiet {baseline:?}"
    );
}

#[test]
fn the_address_that_last_passed_is_remembered_and_tried_first_among_a_flood() {
    let p = paired_on("remembered", "127.0.0.200");
    let mdns_port = 35427;
    let real = announce_real_at(&p, mdns_port, "127.0.0.200");
    let first = listing(&p, mdns_port);
    assert_eq!(first["workers"][0]["state"], "admitted", "{first}");
    let note = p.home.join("xcom/seen");
    let text = std::fs::read_to_string(&note).unwrap_or_default();
    assert!(text.contains("127.0.0.200"), "{note:?}: {text}");
    // A search that has the note, with no flood, on this box now. It is the
    // baseline the flooded one is held to, so load moves both.
    let (quiet, baseline) = timed_listing(&p, mdns_port);
    assert_eq!(quiet["workers"][0]["state"], "admitted", "{quiet}");
    // Forty silent forged records, each of which would hold a try for 3 s.
    // Without the note first the real address is 41st: three rounds of 16
    // tries, 6 s or more over the baseline. 4 s over it is under that and
    // over what the flood costs when the note is tried first.
    let _flood = flood_below(&p, mdns_port, 40);
    let (second, took) = timed_listing(&p, mdns_port);
    assert_eq!(second["workers"][0]["state"], "admitted", "{second}");
    assert!(
        took < baseline + Duration::from_secs(4),
        "the remembered address was not tried first: flooded {took:?}, quiet {baseline:?}"
    );
    drop(real);
}

#[test]
fn a_flood_with_no_real_worker_ends_at_the_time_budget_and_says_so() {
    let p = paired_on("budget", "127.0.0.200");
    let mdns_port = 35428;
    // A first search that finds its worker waits out the whole listen time.
    // The flooded one adds the 8 s budget to that. Measuring the first on
    // this box now keeps the listen time and the load out of the limit. The
    // worker then stops announcing and its note goes, so the flood is all
    // there is.
    let real = announce_real_at(&p, mdns_port, "127.0.0.200");
    let (quiet, baseline) = timed_listing(&p, mdns_port);
    assert_eq!(quiet["workers"][0]["state"], "admitted", "{quiet}");
    drop(real);
    std::fs::remove_file(p.home.join("xcom/seen")).unwrap();
    let _flood = flood_below(&p, mdns_port, 60);
    let (listing, took) = timed_listing(&p, mdns_port);
    assert_ne!(listing["workers"][0]["state"], "admitted", "{listing}");
    let reason = listing["workers"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("gave up after 8 s"), "{reason}");
    // The budget, plus one 3 s try that is still running when it ends, plus
    // the 6 s the old fixed 20 s left over an idle box.
    assert!(
        took < baseline + Duration::from_secs(8 + 3 + 6),
        "flooded {took:?}, quiet {baseline:?}"
    );
}

#[test]
fn a_forged_record_naming_the_old_spot_does_not_end_the_search_for_a_moved_worker() {
    let mut p = paired_on("moved", "127.0.0.200");
    let mdns_port = 35429;
    let real = announce_real_at(&p, mdns_port, "127.0.0.200");
    let first = listing(&p, mdns_port);
    assert_eq!(first["workers"][0]["state"], "admitted", "{first}");
    let old_port = p.serving.port;
    drop(real);
    // The worker moves: a new address and port, and the old serve is gone.
    drop(std::mem::replace(
        &mut p.serving,
        Serving::start_on(&p._worker_state, "127.0.0.201"),
    ));
    std::thread::sleep(Duration::from_millis(500));
    let child = xcom(&p.home, mdns_port, &["workers", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    // An attacker announces the old spot, which nobody answers at now. The
    // search is already listening, so it hears this first.
    let _old = support::forge_at(
        mdns_port,
        "old-forged-serve",
        "127.0.0.200",
        old_port,
        &forged_props(&p.worker_id, "worker", std::env::consts::ARCH),
    );
    // The worker's own announcement at its new address comes a moment later.
    std::thread::sleep(Duration::from_millis(1000));
    let _new = announce_real_at(&p, mdns_port, "127.0.0.201");
    let out = child.wait_with_output().unwrap();
    let listing: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(listing["workers"][0]["state"], "admitted", "{listing}");
    assert_eq!(listing["workers"][0]["address"], "127.0.0.201", "{listing}");
}

#[test]
fn one_address_announcing_two_hundred_records_does_not_stop_the_real_worker() {
    let p = paired_on("crowd", "127.0.0.200");
    let mdns_port = 35430;
    let (silent, _) = support::silent_port();
    let _crowd = support::forge_many(
        mdns_port,
        200,
        "127.0.0.2",
        silent,
        &forged_props(&p.worker_id, "crowd", std::env::consts::ARCH),
    );
    let _real = announce_real_at(&p, mdns_port, "127.0.0.200");
    let listing = listing(&p, mdns_port);
    assert_eq!(listing["workers"][0]["state"], "admitted", "{listing}");
    assert_eq!(listing["workers"][0]["address"], "127.0.0.200", "{listing}");
}

/// What `xcom workers --json` says about the one paired worker, on an mDNS
/// port nobody announces on: a network that carries no multicast, as a VPN.
fn listing_without_mdns(home: &Path, mdns_port: u16) -> Value {
    let out = xcom(home, mdns_port, &["workers", "--json"])
        .output()
        .unwrap();
    let listing: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    listing["workers"][0].clone()
}

/// A `seen` file in the form xcom wrote when it held only IPv4 addresses.
fn write_old_seen(home: &Path, worker_id: &str, address: &str, port: u16) {
    let dir = home.join("xcom");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("seen"),
        format!(r#"{{"workers":{{"{worker_id}":{{"address":"{address}","port":{port}}}}}}}"#),
    )
    .unwrap();
}

fn trust_set(home: &Path, args: &[&str]) -> std::process::Output {
    let mut all = vec!["trust", "set", "worker"];
    all.extend_from_slice(args);
    xcom(home, 1, &all).output().unwrap()
}

#[test]
fn with_no_mdns_a_paired_worker_is_found_at_its_remembered_spot() {
    let p = paired("no-mdns-seen");
    write_old_seen(&p.home, &p.worker_id, "127.0.0.1", p.serving.port);
    let worker = listing_without_mdns(&p.home, 35431);
    assert_eq!(worker["state"], "admitted", "{worker}");
    assert_eq!(worker["address"], "127.0.0.1", "{worker}");

    let run = xcom(&p.home, 35431, &["run", "--workers", "auto", "--", "true"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{stderr}");
    assert!(!stderr.contains("not found on the network"), "{stderr}");
}

#[test]
fn with_no_mdns_a_paired_worker_is_found_at_a_declared_host_name() {
    let p = paired("no-mdns-declared");
    let at = format!("localhost:{}", p.serving.port);
    let set = trust_set(&p.home, &["--address", &at]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let list = xcom(&p.home, 1, &["trust", "list", "--json"])
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["devices"][0]["addresses"][0], at.as_str(), "{list}");

    let worker = listing_without_mdns(&p.home, 35432);
    assert_eq!(worker["state"], "admitted", "{worker}");
    assert_eq!(worker["address"], "localhost", "{worker}");
    let seen = std::fs::read_to_string(p.home.join("xcom/seen")).unwrap();
    assert!(
        seen.contains("\"localhost\""),
        "the name is remembered, not one address of it: {seen}"
    );
}

#[test]
fn a_declared_address_that_answers_with_another_key_is_refused_and_the_worker_is_found_at_the_next()
{
    let p = paired_on("wrong-key", "127.0.0.1");
    // Another device at another address, which would accept this home: only
    // the pin can tell it from the worker.
    let impostor_state = state_dir("wrong-key-impostor");
    let home_id = id_of(&p.home);
    trust(&impostor_state, &home_id, "mac", "home");
    let impostor = Serving::start_on(&impostor_state, "127.0.0.2");
    let wrong = format!("127.0.0.2:{}", impostor.port);
    let right = format!("127.0.0.1:{}", p.serving.port);

    assert!(trust_set(&p.home, &["--address", &wrong]).status.success());
    let alone = listing_without_mdns(&p.home, 35433);
    assert_ne!(alone["state"], "admitted", "{alone}");
    let reason = alone["reason"].as_str().unwrap();
    assert!(reason.contains("not the pinned"), "{reason}");

    assert!(
        trust_set(&p.home, &["--address", &wrong, "--address", &right])
            .status
            .success()
    );
    let both = listing_without_mdns(&p.home, 35433);
    assert_eq!(both["state"], "admitted", "{both}");
    assert_eq!(both["address"], "127.0.0.1", "{both}");
    let seen = std::fs::read_to_string(p.home.join("xcom/seen")).unwrap();
    assert!(
        !seen.contains("127.0.0.2"),
        "the impostor was remembered: {seen}"
    );
}

#[test]
fn trust_set_refuses_what_is_not_a_host_and_a_port_and_changes_nothing() {
    let p = paired("set-junk");
    assert!(trust_set(&p.home, &["--address", "192.0.2.10"])
        .status
        .success());
    for junk in ["-oProxyCommand=x", "lab 2:7620", "lab-2:http", "[::1"] {
        let junk = format!("--address={junk}");
        let out = trust_set(&p.home, &["--address", "192.0.2.11", &junk]);
        assert!(!out.status.success(), "{junk} was taken");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("HOST:PORT"), "{stderr}");
    }
    let list = xcom(&p.home, 1, &["trust", "list", "--json"])
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(
        list["devices"][0]["addresses"],
        serde_json::json!(["192.0.2.10:7620"])
    );
    assert!(trust_set(&p.home, &["--no-address"]).status.success());
    let list = xcom(&p.home, 1, &["trust", "list", "--json"])
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(list["devices"][0]["addresses"], serde_json::json!([]));
}

#[test]
fn with_no_mdns_an_ipv6_loopback_spot_works() {
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        eprintln!("skipped: this machine has no ::1");
        return;
    }
    let p = paired_on("ipv6", "[::1]");
    write_old_seen(&p.home, &p.worker_id, "::1", p.serving.port);
    let worker = listing_without_mdns(&p.home, 35434);
    assert_eq!(worker["state"], "admitted", "{worker}");
    assert_eq!(worker["address"], "::1", "{worker}");
}
