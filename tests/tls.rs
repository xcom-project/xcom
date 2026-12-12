#![cfg(target_os = "linux")]
//! The TLS transport end to end on loopback: two device keys, two trust
//! stores, a real `xcom serve` loop in this process, and the real agent
//! binary behind it.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
mod support;

use support::{cpu_time, exhaust_file_descriptors};
use xcom::device::DeviceKey;
use xcom::probe;
use xcom::protocol::{read_frame, Frame, PROTOCOL_VERSION};
use xcom::pump::{self, Ending};
use xcom::serve::{Server, ServerHandle, ServerSettings, MAX_HANDSHAKES};
use xcom::tls::{dial, Identity, Open, TlsEndpoint, TRANSPORT_VERSION};
use xcom::trust::{Peer, Role, TrustStore};

const AGENT: &str = env!("CARGO_BIN_EXE_xcom");

/// A box with a key and a trust store in its own directory.
struct Machine {
    dir: PathBuf,
    key: DeviceKey,
    identity: Identity,
}

impl Machine {
    fn new(dir: &Path, name: &str) -> Machine {
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let key = DeviceKey::generate().unwrap();
        let identity = Identity::new(&key).unwrap();
        Machine { dir, key, identity }
    }

    fn store(&self) -> PathBuf {
        self.dir.join("trust")
    }

    fn trusts(&self, other: &Machine, name: &str, roles: &[Role]) {
        TrustStore::update(&self.store(), |store| {
            store
                .add(Peer {
                    id: other.key.id(),
                    name: name.into(),
                    roles: roles.iter().copied().collect(),
                    made: None,
                })
                .unwrap()
        })
        .unwrap();
    }
}

struct Running {
    addr: std::net::SocketAddr,
    handle: ServerHandle,
    log: Arc<Mutex<Vec<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn endpoint(&self) -> TlsEndpoint {
        TlsEndpoint {
            host: "127.0.0.1".into(),
            port: self.addr.port(),
            pin: None,
        }
    }

    fn logged(&self, needle: &str) -> bool {
        self.log.lock().unwrap().iter().any(|l| l.contains(needle))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.handle.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_with(worker: &Machine, agent: &Path) -> Running {
    serve_timed(worker, agent, xcom::serve::DEFAULT_SETUP_TIMEOUT)
}

fn serve_timed(worker: &Machine, agent: &Path, setup_timeout: Duration) -> Running {
    serve_windowed(
        worker,
        agent,
        setup_timeout,
        xcom::serve::DEFAULT_REFUSAL_WINDOW,
    )
}

fn serve_windowed(
    worker: &Machine,
    agent: &Path,
    setup_timeout: Duration,
    refusal_window: Duration,
) -> Running {
    let server = Server::bind(
        worker.identity.clone(),
        ServerSettings {
            listen: "127.0.0.1:0".into(),
            store: worker.store(),
            agent_exe: agent.to_path_buf(),
            sessions: worker.dir.join("sessions"),
            max_sessions: 4,
            setup_timeout,
            refusal_window,
        },
    )
    .unwrap();
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&log);
    let server = server.with_log(move |line| sink.lock().unwrap().push(line.to_string()));
    let addr = server.local_addr().unwrap();
    let handle = server.handle().unwrap();
    let thread = std::thread::spawn(move || server.serve());
    Running {
        addr,
        handle,
        log,
        thread: Some(thread),
    }
}

fn serve(worker: &Machine) -> Running {
    serve_with(worker, Path::new(AGENT))
}

/// Home and worker that trust each other: home may use the worker.
fn paired(dir: &Path) -> (Machine, Machine) {
    let (home, worker) = (Machine::new(dir, "home"), Machine::new(dir, "worker"));
    home.trusts(&worker, "worker", &[Role::Worker]);
    worker.trusts(&home, "home", &[Role::Home]);
    (home, worker)
}

fn tmp() -> tempdir::Dir {
    tempdir::Dir::new()
}

/// The smallest temporary directory that cleans up after itself.
mod tempdir {
    use std::path::{Path, PathBuf};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Dir {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos();
            let path =
                std::env::temp_dir().join(format!("xcom-tls-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }
    }

    impl std::ops::Deref for Dir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn hello(home: &Machine, running: &Running) -> anyhow::Result<()> {
    probe::hello(&home.identity, &home.store(), &running.endpoint()).map(drop)
}

#[test]
fn a_pinned_key_connects() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve(&worker);
    let (hello, peer) = probe::hello(&home.identity, &home.store(), &running.endpoint()).unwrap();
    assert_eq!(hello.version, PROTOCOL_VERSION);
    assert!(peer.starts_with("worker "), "{peer}");
    assert!(running.logged("session for home"), "{:?}", running.log);
}

#[test]
fn an_unpaired_home_is_refused_and_told_how_to_pair() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    home.trusts(&worker, "worker", &[Role::Worker]);
    let running = serve(&worker);
    let err = format!("{:#}", hello(&home, &running).unwrap_err());
    assert!(err.contains("refused this machine"), "{err}");
    assert!(
        err.contains(&format!("xcom trust add {}", home.key.id())),
        "{err}"
    );
    assert!(running.logged("is not paired"), "{:?}", running.log);
}

#[test]
fn an_unpaired_worker_is_refused_by_home() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    worker.trusts(&home, "home", &[Role::Home]);
    let running = serve(&worker);
    let err = format!("{:#}", hello(&home, &running).unwrap_err());
    assert!(err.contains("was refused here"), "{err}");
    assert!(
        err.contains(&format!("xcom trust add {}", worker.key.id())),
        "{err}"
    );
}

#[test]
fn a_device_paired_for_the_other_role_is_refused() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    // The worker lists home as a worker only; home may not place work on it.
    home.trusts(&worker, "worker", &[Role::Worker]);
    worker.trusts(&home, "home", &[Role::Worker]);
    let running = serve(&worker);
    let err = format!("{:#}", hello(&home, &running).unwrap_err());
    assert!(err.contains("refused this machine"), "{err}");
    assert!(running.logged("not as a home"), "{:?}", running.log);
}

#[test]
fn a_wrong_key_is_refused_though_the_pinned_id_is_paired() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let impostor = Machine::new(&dir, "impostor");
    // The impostor holds the trust store of the real worker and its port.
    std::fs::copy(worker.store(), impostor.store()).unwrap();
    let running = serve(&impostor);
    let err = format!("{:#}", hello(&home, &running).unwrap_err());
    assert!(err.contains("was refused here"), "{err}");
    assert!(
        err.contains(&worker.key.id().to_string()) || err.contains("not paired"),
        "{err}"
    );
}

#[test]
fn a_pin_refuses_another_paired_worker() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let other = Machine::new(&dir, "other");
    home.trusts(&other, "other", &[Role::Worker]);
    other.trusts(&home, "home", &[Role::Home]);
    let running = serve(&other);
    let mut pinned = running.endpoint();
    pinned.pin = Some(worker.key.id());
    let err = dial(&home.identity, &home.store(), &pinned, &plain_open())
        .err()
        .unwrap();
    let err = format!("{err:#}");
    assert!(err.contains("not the pinned"), "{err}");
    // Without the pin the same worker is accepted.
    assert!(hello(&home, &running).is_ok());
}

#[test]
fn a_tampered_trust_file_trusts_nobody() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve(&worker);
    assert!(hello(&home, &running).is_ok());

    let good = std::fs::read_to_string(worker.store()).unwrap();
    for (what, text) in [
        (
            "an appended junk line",
            format!("{good}ZZZZ not a device\n"),
        ),
        ("a role that does not exist", good.replace("home", "root")),
        ("no header", good.replace("xcom-trust 1\n", "")),
    ] {
        std::fs::write(worker.store(), text).unwrap();
        let err = format!("{:#}", hello(&home, &running).unwrap_err());
        assert!(err.contains("refused this machine"), "{what}: {err}");
        assert!(
            running.logged("trust store is unusable"),
            "{what}: {:?}",
            running.log
        );
    }
    // Group-writable: another user could have changed it.
    std::fs::write(worker.store(), &good).unwrap();
    std::fs::set_permissions(worker.store(), std::fs::Permissions::from_mode(0o664)).unwrap();
    assert!(hello(&home, &running).is_err());
    std::fs::set_permissions(worker.store(), std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        hello(&home, &running).is_ok(),
        "a repaired store trusts again"
    );
}

fn plain_open() -> Open {
    Open {
        transport: TRANSPORT_VERSION,
        view: None,
        programs: vec![],
        nice: 0,
        toolchain: None,
    }
}

/// An "agent" that echoes its stdin, to test the carrier alone.
fn echo_agent(dir: &Path) -> PathBuf {
    let path = dir.join("echo-agent");
    std::fs::write(&path, "#!/bin/sh\nexec cat\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn eight_megabytes_cross_both_ways_and_the_close_is_clean() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_with(&worker, &echo_agent(&dir));
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();

    let sent: Vec<u8> = (0..8u32 << 20)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let want = Sha256::digest(&sent);
    let mut writer = bridge.writer;
    let writing = std::thread::spawn(move || {
        writer.write_all(&sent).unwrap();
        // Dropping the writer ends the stream, as closing a child's stdin does.
    });
    let mut got = Vec::new();
    let mut chunk = vec![0u8; 1 << 16];
    while got.len() < 8 << 20 {
        let n = bridge.reader.read(&mut chunk).unwrap();
        assert!(n > 0, "stream ended after {} bytes", got.len());
        got.extend_from_slice(&chunk[..n]);
    }
    writing.join().unwrap();
    assert_eq!(Sha256::digest(&got), want);
    // The echo agent ends with its stdin; the stream then ends at both sides.
    assert_eq!(bridge.reader.read(&mut chunk).unwrap(), 0);
    bridge.handle.finish();
    assert_eq!(bridge.handle.ending(), Some(Ending::Clean));
}

/// A busy home reads its end of the stream late, so the pump's writes to it
/// come up short. Bytes the pump has already decrypted must still reach it at
/// once, not at the pump's next 250 ms tick: every frame a placed process
/// waits on queues behind them (2026-11-16, home_wait 10 times ssh's).
#[test]
fn a_slow_reader_never_waits_for_the_pump_tick() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_with(&worker, &echo_agent(&dir));
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();

    const SIZE: usize = 8 << 20;
    let mut writer = bridge.writer;
    let writing = std::thread::spawn(move || {
        writer.write_all(&vec![7u8; SIZE]).unwrap();
        // Holds the stream open, so its end cannot wake the pump.
        std::thread::sleep(Duration::from_secs(30));
    });
    let (mut got, mut longest) = (0usize, Duration::ZERO);
    let mut chunk = vec![0u8; 16 << 10];
    while got < SIZE {
        std::thread::sleep(Duration::from_micros(200));
        let asked = Instant::now();
        let n = bridge.reader.read(&mut chunk).unwrap();
        assert!(n > 0, "stream ended after {got} bytes");
        longest = longest.max(asked.elapsed());
        got += n;
    }
    assert!(
        longest < Duration::from_millis(100),
        "a read waited {longest:?} for bytes the pump held"
    );
    bridge.handle.cut();
    drop(writing);
}

/// An "agent" that writes forever and never ends: its side never closes.
fn endless_agent(dir: &Path) -> PathBuf {
    let path = dir.join("endless-agent");
    std::fs::write(&path, "#!/bin/sh\nexec yes\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// How long `finish` took, and how the session ended.
fn timed_finish(handle: &pump::PumpHandle) -> (Duration, Option<Ending>) {
    let started = Instant::now();
    handle.finish();
    (started.elapsed(), handle.ending())
}

/// The app closes its end with replies still on the way: nobody will read
/// them, so the pump drops them and both sides close in order at once,
/// not after `finish`'s 10 s.
#[test]
fn an_app_that_closes_mid_stream_ends_the_session_in_order_at_once() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_with(&worker, &echo_agent(&dir));
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();
    bridge.writer.write_all(&vec![7u8; 256 << 10]).unwrap();
    let mut first = [0u8; 1];
    bridge.reader.read_exact(&mut first).unwrap();

    bridge.reader.shutdown(std::net::Shutdown::Both).unwrap();
    let (took, ending) = timed_finish(&bridge.handle);
    assert_eq!(ending, Some(Ending::Clean), "after {took:?}");
    assert!(took < Duration::from_millis(500), "the close took {took:?}");
    eventually("the worker to log an orderly end", || {
        running.logged("session for home ended")
    });
}

/// The app is gone and the peer keeps sending without ever closing: the
/// pump cuts it once the drain deadline passes.
#[test]
fn a_peer_that_never_closes_is_cut_at_the_drain_deadline() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_with(&worker, &endless_agent(&dir));
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();
    let mut first = [0u8; 1];
    bridge.reader.read_exact(&mut first).unwrap();

    bridge.reader.shutdown(std::net::Shutdown::Both).unwrap();
    let (took, ending) = timed_finish(&bridge.handle);
    assert!(
        matches!(ending, Some(Ending::Broken(_))),
        "{ending:?} after {took:?}"
    );
    let deadline = pump::DRAIN_WAIT;
    assert!(
        took >= deadline && took < deadline + Duration::from_millis(500),
        "cut after {took:?}, deadline {deadline:?}"
    );
}

#[test]
fn removing_a_pairing_ends_its_session() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_with(&worker, &echo_agent(&dir));
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();
    bridge.writer.write_all(b"ping").unwrap();
    let mut four = [0u8; 4];
    bridge.reader.read_exact(&mut four).unwrap();
    assert_eq!(&four, b"ping");

    TrustStore::update(&worker.store(), |s| s.remove("home")).unwrap();
    let started = Instant::now();
    let mut rest = Vec::new();
    bridge
        .reader
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    bridge
        .reader
        .read_to_end(&mut rest)
        .expect("the session ended");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    bridge.handle.finish();
    assert!(matches!(bridge.handle.ending(), Some(Ending::Broken(_))));
    let until = Instant::now() + Duration::from_secs(3);
    while !running.logged("cut") && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(running.logged("cut"), "{:?}", running.log);
}

#[test]
fn the_real_agent_says_hello_over_the_stream() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve(&worker);
    let est = dial(
        &home.identity,
        &home.store(),
        &running.endpoint(),
        &plain_open(),
    )
    .unwrap();
    let mut bridge = pump::bridge(est.conn, est.tcp, Box::new(|| false)).unwrap();
    match read_frame(&mut bridge.reader).unwrap() {
        Some(Frame::Hello(h)) => assert_eq!(h.version, PROTOCOL_VERSION),
        other => panic!("expected hello, got {other:?}"),
    }
}

#[test]
fn a_session_past_the_limit_is_told_why() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let server = Server::bind(
        worker.identity.clone(),
        ServerSettings {
            listen: "127.0.0.1:0".into(),
            store: worker.store(),
            agent_exe: echo_agent(&dir),
            sessions: worker.dir.join("sessions"),
            max_sessions: 1,
            setup_timeout: xcom::serve::DEFAULT_SETUP_TIMEOUT,
            refusal_window: xcom::serve::DEFAULT_REFUSAL_WINDOW,
        },
    )
    .unwrap();
    let endpoint = TlsEndpoint {
        host: "127.0.0.1".into(),
        port: server.local_addr().unwrap().port(),
        pin: None,
    };
    let stop = server.handle().unwrap();
    let thread = std::thread::spawn(move || server.serve());
    let first = dial(&home.identity, &home.store(), &endpoint, &plain_open()).unwrap();
    let err = dial(&home.identity, &home.store(), &endpoint, &plain_open())
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("the limit is 1"), "{err:#}");
    drop(first);
    stop.stop();
    thread.join().unwrap();
}

/// How long to wait for something a thread does in the background.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < until, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Handshakes one source address may have open before the first message
/// (docs/spec/security.md, "Exposure").
const PER_SOURCE: usize = 4;

#[test]
fn a_burst_of_stalled_connections_never_runs_more_than_a_sources_share_of_handshakes() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_timed(&worker, Path::new(AGENT), Duration::from_secs(2));
    // Each connection sends its first byte, so none is idle and none can be
    // evicted; each then stalls, and holds its handshake open until it times
    // out.
    let stalled: Vec<_> = (0..8 * MAX_HANDSHAKES)
        .map(|_| {
            let mut tcp = std::net::TcpStream::connect(running.addr).unwrap();
            let _ = tcp.write_all(&[0x16]);
            tcp
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(running.handle.peak_handshakes(), PER_SOURCE);
    // The places come back when the stalled handshakes time out.
    eventually("the stalled handshakes to time out", || {
        hello(&home, &running).is_ok()
    });
    drop(stalled);
}

/// One stranger with no key opens idle TCP connections, and opens them again
/// as the server closes them. The paired home must still get through.
#[test]
fn idle_connections_from_a_stranger_do_not_lock_out_a_paired_home() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let setup = Duration::from_secs(3);
    let running = serve_timed(&worker, Path::new(AGENT), setup);
    hello(&home, &running).expect("control: the paired home connects before the flood");
    let still_open = |s: &std::net::TcpStream| {
        s.set_nonblocking(true).unwrap();
        let mut byte = [0u8; 1];
        let mut reader: &std::net::TcpStream = s;
        match reader.read(&mut byte) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    };
    let mut idle: Vec<std::net::TcpStream> = Vec::new();
    let (mut tried, mut locked_out, mut first_error) = (0, 0, None);
    // Longer than one setup timeout, so the idle connections expire and the
    // stranger takes the places again.
    let until = Instant::now() + setup + Duration::from_secs(2);
    while Instant::now() < until {
        idle.retain(still_open);
        while idle.len() < MAX_HANDSHAKES {
            idle.push(std::net::TcpStream::connect(running.addr).unwrap());
        }
        std::thread::sleep(Duration::from_millis(20));
        tried += 1;
        if let Err(e) = hello(&home, &running) {
            locked_out += 1;
            first_error.get_or_insert(format!("{e:#}"));
        }
    }
    assert_eq!(
        locked_out, 0,
        "locked out {locked_out} of {tried} tries; the first: {first_error:?}"
    );
}

/// A TCP connection to `to` that leaves from the loopback address `from`:
/// the 127.0.0.0/8 block is all this machine's, so a test can have several
/// sources.
fn connect_from(from: std::net::Ipv4Addr, to: std::net::SocketAddr) -> std::net::TcpStream {
    use rustix::net::{bind, connect, socket, AddressFamily, SocketType};
    let fd = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
    bind(&fd, &std::net::SocketAddrV4::new(from, 0)).unwrap();
    connect(&fd, &to).unwrap();
    std::net::TcpStream::from(fd)
}

/// Four sources send one byte each and stall: not idle, so never evicted for
/// being idle, and each holds its places. A paired home must still get in
/// once they have had a fair time to finish.
#[test]
fn handshakes_that_send_a_byte_and_stall_do_not_lock_out_a_paired_home_for_the_setup_timeout() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_timed(&worker, Path::new(AGENT), Duration::from_secs(10));
    let stalled: Vec<_> = (10..18u8)
        .flat_map(|last| std::iter::repeat_n(std::net::Ipv4Addr::new(127, 0, 0, last), 4))
        .map(|from| {
            let mut tcp = connect_from(from, running.addr);
            tcp.write_all(&[0x16]).unwrap();
            tcp
        })
        .collect();
    assert_eq!(stalled.len(), MAX_HANDSHAKES, "the gate is full");
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    let mut last_error = String::new();
    let connected = loop {
        match hello(&home, &running) {
            Ok(()) => break true,
            Err(e) => last_error = format!("{e:#}"),
        }
        if started.elapsed() > Duration::from_secs(6) {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        connected,
        "still locked out after {:?}: {last_error}",
        started.elapsed()
    );
}

/// A first message takes a moment at most. A connection that has sent nothing
/// by then is closed, well before the setup timeout.
#[test]
fn a_connection_that_sends_nothing_is_closed_long_before_the_setup_timeout() {
    let dir = tmp();
    let (_home, worker) = paired(&dir);
    let running = serve_timed(&worker, Path::new(AGENT), Duration::from_secs(10));
    let mut idle = std::net::TcpStream::connect(running.addr).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    let started = Instant::now();
    let mut byte = [0u8; 1];
    let closed = matches!(idle.read(&mut byte), Ok(0));
    let waited = started.elapsed();
    assert!(
        closed && waited < Duration::from_secs(4),
        "closed: {closed}, after {waited:?}"
    );
}

#[test]
fn a_persistent_accept_error_is_logged_once_and_does_not_spin() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_timed(&worker, Path::new(AGENT), Duration::from_secs(2));
    hello(&home, &running).expect("control: the home connects before the descriptors run out");
    // The control session closes its descriptors as it ends; any that closed
    // after the file table was full would let the next accept succeed.
    eventually("the control session to end", || {
        running.logged("ended") || running.logged("cut")
    });
    let client = rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::STREAM,
        None,
    )
    .unwrap();
    let held = exhaust_file_descriptors();
    rustix::net::connect(&client, &running.addr).unwrap();
    let before = cpu_time();
    std::thread::sleep(Duration::from_millis(600));
    let spent = cpu_time() - before;
    let lines = running
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("accept failed"))
        .count();
    drop(held);
    assert!(
        spent < Duration::from_millis(200),
        "the accept loop spent {spent:?} of CPU in 600 ms on an error it cannot clear"
    );
    assert_eq!(
        lines,
        1,
        "the error is logged once, not on every try: {:?}",
        running.log.lock().unwrap()
    );
    eventually(
        "the server to accept again once descriptors are free",
        || hello(&home, &running).is_ok(),
    );
}

/// The first bytes of a real ClientHello, so the server reads a valid
/// handshake that never finishes.
fn client_hello_bytes(home: &Machine, worker: &Machine) -> Vec<u8> {
    use rustls::pki_types::ServerName;
    let policy = Arc::new(xcom::tls::StorePolicy::new(
        home.store(),
        Role::Worker,
        Some(worker.key.id()),
    ));
    let config = xcom::tls::client_config(&home.identity, policy, Arc::new(|_| {})).unwrap();
    let mut conn =
        rustls::ClientConnection::new(config, ServerName::try_from("xcom").unwrap()).unwrap();
    let mut bytes = Vec::new();
    conn.write_tls(&mut bytes).unwrap();
    bytes
}

#[test]
fn a_peer_that_trickles_a_handshake_is_dropped_at_the_deadline() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let running = serve_timed(&worker, Path::new(AGENT), Duration::from_secs(1));
    let hello_bytes = client_hello_bytes(&home, &worker);
    let mut tcp = std::net::TcpStream::connect(running.addr).unwrap();
    tcp.set_nonblocking(true).unwrap();
    let started = Instant::now();
    let mut sent = 0;
    let dropped_after = loop {
        // One byte every 150 ms keeps each single read under any per-read timeout.
        match tcp.write(&hello_bytes[sent..sent + 1]) {
            Ok(_) => sent += 1,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break started.elapsed(),
        }
        let mut one = [0u8; 1];
        match tcp.read(&mut one) {
            Ok(0) => break started.elapsed(),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break started.elapsed(),
        }
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "still open after {sent} bytes"
        );
        std::thread::sleep(Duration::from_millis(150));
    };
    assert!(
        dropped_after < Duration::from_millis(2500),
        "{dropped_after:?}"
    );
    assert!(sent < hello_bytes.len(), "the hello was not finished");
}

#[test]
fn an_unpaired_flood_starts_no_agent_makes_no_directory_and_reads_the_store_once() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    home.trusts(&worker, "worker", &[Role::Worker]);
    let marker = dir.join("agent-ran");
    let script = dir.join("marking-agent");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch {}\nexec cat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let running = serve_with(&worker, &script);
    for _ in 0..30 {
        assert!(hello(&home, &running).is_err());
    }
    assert!(!marker.exists(), "an agent ran for an unpaired home");
    assert!(
        !worker.dir.join("sessions").exists(),
        "a session directory was made"
    );
    assert_eq!(running.handle.store_reads(), 1);
}

#[test]
fn a_flood_of_refusals_writes_a_bounded_log() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    home.trusts(&worker, "worker", &[Role::Worker]);
    let running = serve(&worker);
    for _ in 0..60 {
        assert!(hello(&home, &running).is_err());
    }
    std::thread::sleep(Duration::from_millis(200));
    let lines = running.log.lock().unwrap().len();
    assert!(lines <= 12, "{lines} log lines for 60 refusals");
    assert!(lines >= 1);
}

/// Floods the worker with attempts from a device it never paired.
fn flood(worker_running: &Running, intruder: &Machine, times: usize) {
    for _ in 0..times {
        let _ = hello(intruder, worker_running);
    }
}

#[test]
fn a_flood_of_unpaired_connections_does_not_hide_a_revoked_devices_attempt() {
    let dir = tmp();
    let (home, worker) = paired(&dir);
    let intruder = Machine::new(&dir, "intruder");
    intruder.trusts(&worker, "worker", &[Role::Worker]);
    let running = serve(&worker);
    assert!(hello(&home, &running).is_ok());
    TrustStore::update(&worker.store(), |s| s.remove("home")).unwrap();
    // Every attempt comes from 127.0.0.1, the address the revoked home uses.
    flood(&running, &intruder, 80);
    let _ = hello(&home, &running);
    let line = running
        .log
        .lock()
        .unwrap()
        .iter()
        .find(|l| l.contains("revoked"))
        .cloned();
    let line = line.unwrap_or_else(|| panic!("no revoked line in {:?}", running.log));
    assert!(
        line.contains("home") && line.contains(&home.key.id().short()),
        "{line}"
    );
}

#[test]
fn a_wrong_role_is_logged_during_a_flood() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    let intruder = Machine::new(&dir, "intruder");
    home.trusts(&worker, "worker", &[Role::Worker]);
    intruder.trusts(&worker, "worker", &[Role::Worker]);
    worker.trusts(&home, "home", &[Role::Worker]);
    let running = serve(&worker);
    flood(&running, &intruder, 80);
    let _ = hello(&home, &running);
    assert!(running.logged("not as a home"), "{:?}", running.log);
}

#[test]
fn the_suppressed_summary_arrives_within_the_window_with_no_further_line() {
    let dir = tmp();
    let (home, worker) = (Machine::new(&dir, "home"), Machine::new(&dir, "worker"));
    home.trusts(&worker, "worker", &[Role::Worker]);
    let running = serve_windowed(
        &worker,
        Path::new(AGENT),
        xcom::serve::DEFAULT_SETUP_TIMEOUT,
        Duration::from_millis(500),
    );
    flood(&running, &home, 40);
    // Nothing more is sent. The count must come from a timer.
    let until = Instant::now() + Duration::from_millis(1500);
    let found = loop {
        let found = running
            .log
            .lock()
            .unwrap()
            .iter()
            .find(|l| l.contains("not logged"))
            .cloned();
        if found.is_some() || Instant::now() > until {
            break found;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let line = found.unwrap_or_else(|| panic!("no summary in {:?}", running.log));
    assert!(line.contains("127.0.0.1"), "{line}");
}
