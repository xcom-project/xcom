#![cfg(target_os = "linux")]
//! Joining with a token, end to end over real TLS on loopback: an offer on
//! the home, a joining worker, and the attackers a token has to survive: a
//! relay in the middle, a replayed proof, a spent or expired token, and a
//! guesser.

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod support;

use xcom::device::DeviceKey;
use xcom::pair::join::{join_over, join_with, Msg, JOIN_VERSION};
use xcom::pair::offer::{Closed, Offer, Settings};
use xcom::pair::session::{dial_channel, open_client, serve_channel, AnyKey, JOINING};
use xcom::pair::token::Secret;
use xcom::pair::window::{Settings as WindowSettings, Window};
use xcom::pair::{Local, Paired, Request, Ui};
use xcom::seen;
use xcom::tls::{read_message, write_message, Identity, TlsEndpoint};
use xcom::trust::{How, Role, TrustStore};

const FAST: Duration = Duration::from_secs(10);

struct Machine {
    dir: PathBuf,
    key: DeviceKey,
    identity: Identity,
}

impl Machine {
    fn new(root: &Path, name: &str) -> Machine {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let key = DeviceKey::generate().unwrap();
        let identity = Identity::new(&key).unwrap();
        Machine { dir, key, identity }
    }

    fn store(&self) -> PathBuf {
        self.dir.join("trust")
    }

    fn local(&self, name: &str, role: Role) -> Local {
        Local {
            identity: self.identity.clone(),
            role,
            name: name.into(),
            store: self.store(),
            chosen_name: None,
        }
    }

    fn trusted(&self) -> TrustStore {
        TrustStore::load(&self.store()).unwrap()
    }
}

fn scratch(name: &str) -> support::Tmp {
    support::Tmp::new("xcom-join", name)
}

struct Offered {
    addr: SocketAddr,
    result: JoinHandle<anyhow::Result<Paired>>,
}

fn offer(home: &Machine, secret: &Secret, life: Duration) -> Offered {
    let settings = Settings::new("127.0.0.1:0".into(), life);
    let offer = Offer::open(
        home.local("mac", Role::Home),
        settings,
        secret.clone(),
        How::Token,
    )
    .unwrap();
    let addr = offer.local_addr().unwrap();
    Offered {
        addr,
        result: std::thread::spawn(move || offer.run(&|_| {})),
    }
}

fn pinned(addr: SocketAddr, home: &Machine) -> TlsEndpoint {
    TlsEndpoint {
        pin: Some(home.key.id()),
        ..unpinned(addr)
    }
}

fn unpinned(addr: SocketAddr) -> TlsEndpoint {
    TlsEndpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
        pin: None,
    }
}

/// Joins until the home answers. A home handles one attempt at a time and
/// closes a connection that arrives while the last is finishing, so a join
/// straight after a join may need another try. An answer, a refusal included,
/// ends the tries.
fn join_until_answered(
    worker: &Machine,
    endpoint: &TlsEndpoint,
    secret: &Secret,
) -> anyhow::Result<Paired> {
    let until = Instant::now() + FAST;
    loop {
        let got = join_with(&worker.local("worker", Role::Worker), endpoint, secret);
        let answered = match &got {
            Ok(_) => true,
            Err(e) => {
                let text = format!("{e:#}");
                text.contains("the home refused") || text.contains("not the home")
            }
        };
        if answered || Instant::now() > until {
            return got;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn closed(result: JoinHandle<anyhow::Result<Paired>>) -> Closed {
    let until = Instant::now() + FAST;
    while !result.is_finished() {
        assert!(Instant::now() < until, "the offer did not close");
        std::thread::sleep(Duration::from_millis(20));
    }
    let err = result
        .join()
        .unwrap()
        .expect_err("the offer should have closed");
    match err.downcast::<Closed>() {
        Ok(closed) => closed,
        Err(other) => panic!("not a Closed: {other:#}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn error_text(result: anyhow::Result<Paired>) -> String {
    format!("{:#}", result.expect_err("the join should have failed"))
}

#[test]
fn a_machine_that_proves_the_secret_joins_and_each_side_stores_the_other() {
    let root = scratch("join");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let paired = join_with(
        &worker.local("worker", Role::Worker),
        &pinned(offered.addr, &home),
        &secret,
    )
    .unwrap();
    assert_eq!(paired.peer.id, home.key.id());
    assert_eq!(paired.peer.roles, [Role::Home].into());
    let at_home = offered.result.join().unwrap().unwrap();
    assert_eq!(at_home.peer.id, worker.key.id());
    assert_eq!(at_home.peer.roles, [Role::Worker].into());

    let (home_has, worker_has) = (home.trusted(), worker.trusted());
    let made = home_has.find(&worker.key.id()).unwrap().made.unwrap();
    assert_eq!(made.how, How::Token);
    assert!(made.at > 1_700_000_000);
    assert_eq!(
        worker_has.find(&home.key.id()).unwrap().made.unwrap().how,
        How::Token
    );
    assert_eq!(worker_has.find(&home.key.id()).unwrap().name, "mac");
    assert_eq!(home_has.find(&worker.key.id()).unwrap().name, "worker");

    let spot = seen::load(&home.dir.join("seen"))
        .spot(&worker.key.id())
        .unwrap();
    assert_eq!(
        spot.address.to_string(),
        "127.0.0.1",
        "home wrote `seen` for the worker"
    );
    assert!(
        !worker.dir.join("seen").exists(),
        "a worker notes no spot for its home"
    );
}

/// A relay that ends TLS on each side with its own key, and passes the join
/// message through. Each leg is a valid TLS session, but its keys and its
/// exporter are not those of the session the worker proved the secret on.
#[test]
fn a_relay_that_substitutes_its_own_key_fails_the_binding_and_burns_no_token() {
    let root = scratch("relay");
    let (home, worker, mallory) = (
        Machine::new(&root, "mac"),
        Machine::new(&root, "worker"),
        Machine::new(&root, "mallory"),
    );
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let relay_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_addr = relay_listener.local_addr().unwrap();
    let target = offered.addr;
    let relay = std::thread::spawn(move || {
        let (tcp, _) = relay_listener.accept().unwrap();
        let mut toward_worker = serve_channel(JOINING, &mallory.identity, tcp, FAST).unwrap();
        let mut toward_home = dial_channel(
            JOINING,
            &mallory.identity,
            &unpinned(target),
            Arc::new(AnyKey),
            Arc::new(|_| {}),
            "",
            FAST,
        )
        .unwrap();
        let from_worker: Msg = read_message(&mut toward_worker).unwrap();
        write_message(&mut toward_home, &from_worker).unwrap();
        let from_home: Msg = read_message(&mut toward_home).unwrap();
        let _ = write_message(&mut toward_worker, &from_home);
        from_home
    });
    // A worker that does not pin its home (the case the pin exists to
    // prevent) is the best a relay can hope for.
    let mut toward_relay = dial_channel(
        JOINING,
        &worker.identity,
        &unpinned(relay_addr),
        Arc::new(AnyKey),
        Arc::new(|_| {}),
        "",
        FAST,
    )
    .unwrap();
    let got = join_over(
        &worker.local("worker", Role::Worker),
        &mut toward_relay,
        &secret,
    );
    let from_home = relay.join().unwrap();
    assert!(
        matches!(&from_home, Msg::Refused { reason } if reason.contains("not accepted")),
        "{from_home:?}"
    );
    assert!(error_text(got).contains("not accepted"));
    assert!(home.trusted().peers().is_empty() && worker.trusted().peers().is_empty());

    let joined = join_until_answered(&worker, &pinned(offered.addr, &home), &secret).unwrap();
    assert_eq!(
        joined.peer.id,
        home.key.id(),
        "the relay's try did not spend the token"
    );
    offered.result.join().unwrap().unwrap();
}

#[test]
fn a_proof_made_for_one_session_is_refused_on_another() {
    let root = scratch("replay");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let dial = || {
        dial_channel(
            JOINING,
            &worker.identity,
            &unpinned(offered.addr),
            Arc::new(AnyKey),
            Arc::new(|_| {}),
            "",
            FAST,
        )
    };
    let first = dial().unwrap();
    let recorded = secret.prove(&first.binding);
    assert!(
        secret.accepts(&first.binding, &recorded),
        "right on the session it was made for"
    );
    drop(first);

    let until = Instant::now() + FAST;
    let reply = loop {
        // The home closes a connection that arrives while it ends the first.
        let attempt = dial().and_then(|mut second| {
            let replay = Msg::Join {
                version: JOIN_VERSION,
                role: "worker".into(),
                name: "worker".into(),
                proof: hex(&recorded),
            };
            write_message(&mut second, &replay)
                .map_err(Into::into)
                .and_then(|()| {
                    read_message::<Msg>(&mut second)
                        .map_err(|e| xcom::pair::proto::PairError::Io(format!("{e:#}")))
                })
        });
        match attempt {
            Ok(reply) => break reply,
            Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(40)),
            Err(e) => panic!("no reply: {e}"),
        }
    };
    assert!(
        matches!(&reply, Msg::Refused { reason } if reason.contains("not accepted")),
        "{reply:?}"
    );
    assert!(home.trusted().peers().is_empty());
}

/// A stranger with no secret keeps several idle connections open to the
/// offer, and opens them again as the offer closes them. The machine that
/// holds the secret must still get in.
#[test]
fn a_silent_stranger_does_not_keep_the_holder_of_the_secret_out() {
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    let root = scratch("silent");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(8));
    let addr = offered.addr;
    let stop = Arc::new(AtomicBool::new(false));
    let stranger = std::thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let mut idle: Vec<TcpStream> = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                idle.retain(|s| {
                    s.set_nonblocking(true).unwrap();
                    let mut byte = [0u8; 1];
                    matches!(s.peek(&mut byte), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
                });
                while idle.len() < 6 {
                    match TcpStream::connect(addr) {
                        Ok(s) => idle.push(s),
                        Err(_) => break,
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });
    std::thread::sleep(Duration::from_millis(200));
    let joined = join_until_answered(&worker, &pinned(addr, &home), &secret);
    stop.store(true, Ordering::SeqCst);
    stranger.join().unwrap();
    let paired =
        joined.unwrap_or_else(|e| panic!("the holder of the secret did not get in: {e:#}"));
    assert_eq!(paired.peer.id, home.key.id());
    offered.result.join().unwrap().unwrap();
}

/// Machines that all hold the secret and join at the same moment: the token
/// is spent once, under one lock, and every other is refused.
#[test]
fn of_four_machines_that_join_at_once_with_the_secret_exactly_one_is_paired() {
    let root = scratch("race");
    let home = Machine::new(&root, "mac");
    let workers: Vec<_> = (0..4)
        .map(|n| Machine::new(&root, &format!("worker{n}")))
        .collect();
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let endpoint = pinned(offered.addr, &home);
    let results: Vec<_> = std::thread::scope(|scope| {
        let joins: Vec<_> = workers
            .iter()
            .enumerate()
            .map(|(n, worker)| {
                let (endpoint, secret) = (&endpoint, &secret);
                scope.spawn(move || {
                    join_with(
                        &worker.local(&format!("worker{n}"), Role::Worker),
                        endpoint,
                        secret,
                    )
                })
            })
            .collect();
        joins.into_iter().map(|j| j.join().unwrap()).collect()
    });
    let paired = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(paired, 1, "{} joined", paired);
    let at_home = offered.result.join().unwrap().unwrap();
    assert_eq!(home.trusted().peers().len(), 1);
    assert!(home.trusted().find(&at_home.peer.id).is_some());
}

/// A TCP connection to `to` that leaves from the loopback address `from`:
/// the 127.0.0.0/8 block is all this machine's, so a test can have several
/// sources.
fn connect_from(from: std::net::Ipv4Addr, to: SocketAddr) -> std::net::TcpStream {
    use rustix::net::{bind, connect, socket, AddressFamily, SocketType};
    let fd = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
    bind(&fd, &std::net::SocketAddrV4::new(from, 0)).unwrap();
    connect(&fd, &to).unwrap();
    std::net::TcpStream::from(fd)
}

/// A join that has passed its proof is mid-exchange: the home waits on its
/// trust store. A flood then fills the gate and closes the oldest stalled
/// handshake, which would be this join's if the gate still held it. The join
/// must still stand, be reported, and be the only one.
#[test]
fn a_join_past_its_proof_is_not_lost_when_a_flood_fills_the_gate_mid_exchange() {
    use std::net::Ipv4Addr;
    let root = scratch("mid-exchange");
    let (home, worker, late) = (
        Machine::new(&root, "mac"),
        Machine::new(&root, "worker"),
        Machine::new(&root, "late"),
    );
    let secret = Secret::fresh().unwrap();
    let life = Duration::from_secs(4);
    let offered = offer(&home, &secret, life);
    let (addr, started) = (offered.addr, Instant::now());
    // Holds the trust store until just after the token's life, so that the
    // proven join cannot finish before then.
    let store = home.store();
    let holder = std::thread::spawn(move || {
        TrustStore::update(&store, |_| {
            std::thread::sleep(Duration::from_millis(4150));
        })
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(300));
    let proven = std::thread::spawn({
        let (local, endpoint, secret) = (
            worker.local("worker", Role::Worker),
            pinned(addr, &home),
            secret.clone(),
        );
        move || join_with(&local, &endpoint, &secret)
    });
    std::thread::sleep(Duration::from_millis(700));
    let second = join_with(
        &late.local("late", Role::Worker),
        &pinned(addr, &home),
        &secret,
    );
    assert!(
        second.is_err(),
        "a second machine joined with a spent token"
    );
    // Past the three seconds a handshake is protected, the flood fills the
    // gate and a newcomer closes the oldest stalled handshake.
    std::thread::sleep(Duration::from_millis(3500).saturating_sub(started.elapsed()));
    let flood: Vec<_> = (10..19u8)
        .map(|last| {
            let mut tcp = connect_from(Ipv4Addr::new(127, 0, 0, last), addr);
            std::io::Write::write_all(&mut tcp, &[0x16]).unwrap();
            // Each is a started handshake before the next arrives; one still
            // waiting for its first byte would be closed in its stead.
            std::thread::sleep(Duration::from_millis(30));
            tcp
        })
        .collect();
    drop(flood);
    let at_home = offered
        .result
        .join()
        .unwrap()
        .unwrap_or_else(|e| panic!("the join was lost: {e:#}"));
    assert_eq!(at_home.peer.id, worker.key.id());
    holder.join().unwrap();
    let _ = proven.join().unwrap();
    assert_eq!(
        home.trusted().peers().len(),
        1,
        "exactly one machine joined"
    );
    assert!(home.trusted().find(&late.key.id()).is_none());
}

#[test]
fn a_spent_token_is_refused_because_the_listener_is_gone() {
    let root = scratch("spent");
    let (home, first, second) = (
        Machine::new(&root, "mac"),
        Machine::new(&root, "one"),
        Machine::new(&root, "two"),
    );
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    join_with(
        &first.local("one", Role::Worker),
        &pinned(offered.addr, &home),
        &secret,
    )
    .unwrap();
    offered.result.join().unwrap().unwrap();
    let again = join_with(
        &second.local("two", Role::Worker),
        &pinned(offered.addr, &home),
        &secret,
    );
    assert!(again.is_err(), "a second machine cannot use the same line");
    assert!(second.trusted().peers().is_empty());
    assert!(home.trusted().find(&second.key.id()).is_none());
}

#[test]
fn an_expired_token_is_refused_and_the_listener_is_closed() {
    let root = scratch("expired");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_millis(300));
    std::thread::sleep(Duration::from_millis(700));
    assert!(matches!(closed(offered.result), Closed::Expired(_)));
    let late = join_with(
        &worker.local("worker", Role::Worker),
        &pinned(offered.addr, &home),
        &secret,
    );
    assert!(late.is_err());
    assert!(home.trusted().peers().is_empty() && worker.trusted().peers().is_empty());
}

#[test]
fn the_third_wrong_secret_closes_the_listener_to_the_right_one() {
    let root = scratch("guess");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    for _ in 0..3 {
        let wrong = Secret::fresh().unwrap();
        let got = join_until_answered(&worker, &pinned(offered.addr, &home), &wrong);
        assert!(error_text(got).contains("not accepted"));
    }
    assert_eq!(closed(offered.result), Closed::Failed(3));
    let right = join_with(
        &worker.local("worker", Role::Worker),
        &pinned(offered.addr, &home),
        &secret,
    );
    assert!(right.is_err(), "the listener is closed");
    assert!(home.trusted().peers().is_empty() && worker.trusted().peers().is_empty());
}

#[test]
fn a_connection_that_proves_nothing_is_not_counted_as_a_wrong_secret() {
    let root = scratch("silent");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    for _ in 0..5 {
        drop(std::net::TcpStream::connect(offered.addr).unwrap());
        std::thread::sleep(Duration::from_millis(60));
    }
    let joined = join_until_answered(&worker, &pinned(offered.addr, &home), &secret);
    assert!(joined.is_ok(), "{joined:?}");
    offered.result.join().unwrap().unwrap();
}

#[test]
fn a_wrong_home_id_in_the_join_line_makes_the_worker_refuse_before_it_sends_the_secret() {
    let root = scratch("pin");
    let (home, worker, other) = (
        Machine::new(&root, "mac"),
        Machine::new(&root, "worker"),
        Machine::new(&root, "other"),
    );
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let wrong_pin = TlsEndpoint {
        pin: Some(other.key.id()),
        ..unpinned(offered.addr)
    };
    let text = error_text(join_until_answered(&worker, &wrong_pin, &secret));
    assert!(text.contains("not the home"), "{text}");
    assert!(
        text.contains(&other.key.id().to_string()),
        "names the ID the line gave: {text}"
    );
    assert!(worker.trusted().peers().is_empty() && home.trusted().peers().is_empty());
    let joined = join_until_answered(&worker, &pinned(offered.addr, &home), &secret);
    assert!(
        joined.is_ok(),
        "no proof was sent to the wrong machine: {joined:?}"
    );
    offered.result.join().unwrap().unwrap();
}

#[test]
fn a_join_without_a_pin_is_refused_before_it_dials() {
    let root = scratch("nopin");
    let worker = Machine::new(&root, "worker");
    let secret = Secret::fresh().unwrap();
    let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let text = error_text(join_with(
        &worker.local("worker", Role::Worker),
        &unpinned(addr),
        &secret,
    ));
    assert!(text.contains("device ID"), "{text}");
}

#[test]
fn a_token_for_a_worker_is_not_spent_by_a_machine_that_joins_as_a_home() {
    let root = scratch("role");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let secret = Secret::fresh().unwrap();
    let offered = offer(&home, &secret, Duration::from_secs(30));
    let as_home = worker.local("worker", Role::Home);
    let text = error_text(join_with(&as_home, &pinned(offered.addr, &home), &secret));
    assert!(text.contains("--as worker"), "{text}");
    let joined = join_until_answered(&worker, &pinned(offered.addr, &home), &secret);
    assert!(joined.is_ok(), "{joined:?}");
    offered.result.join().unwrap().unwrap();
}

struct Nobody;

impl Ui for Nobody {
    fn ask(&self, _: &Request, _: Duration) -> bool {
        false
    }

    fn note(&self, _: &str) {}
}

#[test]
fn a_pairing_client_cannot_talk_to_an_offer_and_a_join_client_cannot_use_a_window() {
    let root = scratch("alpn");
    let (home, worker) = (Machine::new(&root, "mac"), Machine::new(&root, "worker"));
    let offered = offer(&home, &Secret::fresh().unwrap(), Duration::from_secs(5));
    let pairing_to_offer = open_client(&worker.identity, &unpinned(offered.addr), FAST);
    assert!(
        pairing_to_offer.is_err(),
        "ALPN xcom-pair/1 against xcom-join/1"
    );

    let window = Window::open(
        home.local("mac", Role::Worker),
        WindowSettings::new("127.0.0.1:0".into(), Duration::from_secs(5)),
    )
    .unwrap();
    let addr = window.local_addr().unwrap();
    std::thread::spawn(move || window.run(Arc::new(Nobody)));
    let joining_to_window = dial_channel(
        JOINING,
        &worker.identity,
        &unpinned(addr),
        Arc::new(AnyKey),
        Arc::new(|_| {}),
        "",
        FAST,
    );
    assert!(
        joining_to_window.is_err(),
        "ALPN xcom-join/1 against xcom-pair/1"
    );
    assert!(home.trusted().peers().is_empty() && worker.trusted().peers().is_empty());
}
