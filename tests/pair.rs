#![cfg(target_os = "linux")]
//! Pairing by short code, end to end over real TLS on loopback: a window on
//! one side, a dialer on the other, and a person simulated by a closure.
//! Includes the attacker in the middle, the limits of a window, and the
//! walls between the pairing socket and the session socket.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod support;

use xcom::device::DeviceKey;
use xcom::pair::dial::pair_with;
use xcom::pair::proto::{PairError, Seen};
use xcom::pair::session::{open_client, open_server};
use xcom::pair::window::{Closed, Settings, Window};
use xcom::pair::{Local, Paired, Request, Ui, MAX_WINDOW};
use xcom::serve::{Server, ServerSettings};
use xcom::tls::{read_message, write_message, Identity, TlsEndpoint};
use xcom::trust::{Peer, Role, TrustStore};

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
    support::Tmp::new("xcom-pair", name)
}

/// The two people. Each one reads its own screen, and the answer is whether
/// the two screens agree. A person is slow when `think` says so.
struct Comparing {
    screens: Mutex<Vec<String>>,
    both: Condvar,
}

impl Comparing {
    fn new() -> Arc<Self> {
        Arc::new(Comparing {
            screens: Mutex::new(Vec::new()),
            both: Condvar::new(),
        })
    }

    fn compare(&self, code: &str, within: Duration) -> bool {
        let mut screens = self.screens.lock().unwrap();
        screens.push(code.to_string());
        self.both.notify_all();
        let (screens, _) = self
            .both
            .wait_timeout_while(screens, within, |s| s.len() < 2)
            .unwrap();
        screens.len() >= 2 && screens.iter().all(|c| c == &screens[0])
    }

    fn seen(&self) -> Vec<String> {
        self.screens.lock().unwrap().clone()
    }
}

type Answer = Box<dyn Fn(&Request, Duration) -> bool + Send + Sync>;

struct Person {
    asked: AtomicUsize,
    notes: Mutex<Vec<String>>,
    answer: Answer,
}

impl Person {
    fn new(answer: impl Fn(&Request, Duration) -> bool + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Person {
            asked: AtomicUsize::new(0),
            notes: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    fn comparing(screens: &Arc<Comparing>) -> Arc<Self> {
        let screens = Arc::clone(screens);
        Person::new(move |request, within| {
            screens.compare(&request.seen.code.digits(), within.min(FAST))
        })
    }

    fn says(yes: bool) -> Arc<Self> {
        Person::new(move |_, _| yes)
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl Ui for Person {
    fn ask(&self, request: &Request, within: Duration) -> bool {
        self.asked.fetch_add(1, Ordering::SeqCst);
        (self.answer)(request, within)
    }

    fn note(&self, line: &str) {
        self.notes.lock().unwrap().push(line.to_string());
    }
}

struct Waiting {
    addr: SocketAddr,
    result: JoinHandle<anyhow::Result<Paired>>,
}

fn open_window(
    machine: &Machine,
    name: &str,
    role: Role,
    settings: Settings,
    ui: Arc<dyn Ui>,
) -> Waiting {
    let window = Window::open(machine.local(name, role), settings).unwrap();
    let addr = window.local_addr().unwrap();
    Waiting {
        addr,
        result: std::thread::spawn(move || window.run(ui)),
    }
}

fn settings(window: Duration) -> Settings {
    Settings::new("127.0.0.1:0".into(), window)
}

fn endpoint(addr: SocketAddr) -> TlsEndpoint {
    TlsEndpoint {
        host: addr.ip().to_string(),
        port: addr.port(),
        pin: None,
    }
}

fn error_of(result: anyhow::Result<Paired>) -> anyhow::Error {
    result.expect_err("the pairing should have failed")
}

fn pair_error(e: &anyhow::Error) -> &PairError {
    e.downcast_ref::<PairError>()
        .unwrap_or_else(|| panic!("not a PairError: {e:#}"))
}

#[test]
fn two_people_who_see_one_code_pair_the_machines_with_opposite_roles() {
    let root = scratch("happy");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let screens = Comparing::new();
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(20)),
        Person::comparing(&screens),
    );
    let paired = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::comparing(&screens).as_ref(),
    )
    .unwrap();
    let on_wrk = waiting.result.join().unwrap().unwrap();

    let codes = screens.seen();
    assert_eq!(codes.len(), 2);
    assert_eq!(codes[0], codes[1], "both screens show one code");
    assert_eq!(codes[0].len(), 6);
    // The dialer took the opposite of the window's role.
    assert_eq!(paired.my_role, Role::Home);
    assert_eq!(on_wrk.my_role, Role::Worker);
    // Each store holds the other machine, with the role it plays for this one.
    let mac_store = mac.trusted();
    let wrk_in_mac = mac_store
        .find(&wrk.key.id())
        .expect("mac trusts the worker");
    assert_eq!(wrk_in_mac.name, "worker");
    assert!(wrk_in_mac.can(Role::Worker) && !wrk_in_mac.can(Role::Home));
    let wrk_store = wrk.trusted();
    let mac_in_wrk = wrk_store
        .find(&mac.key.id())
        .expect("the worker trusts mac");
    assert_eq!(mac_in_wrk.name, "mac");
    assert!(mac_in_wrk.can(Role::Home) && !mac_in_wrk.can(Role::Worker));
}

#[test]
fn a_person_who_sees_different_codes_pairs_nothing_on_either_side() {
    let root = scratch("decline");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(20)),
        Person::says(true),
    );
    let got = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::says(false).as_ref(),
    );
    let err = error_of(got);
    assert_eq!(pair_error(&err), &PairError::DeclinedHere, "{err:#}");
    assert!(mac.trusted().peers().is_empty());
    assert!(
        wrk.trusted().peers().is_empty(),
        "the window's person said yes, but the other said no"
    );
}

/// A relay that forwards every message untouched. The commitments name the
/// keys, so the first reveal fails the check on both sides: no code is shown.
#[test]
fn a_relay_that_forwards_the_messages_fails_the_commitment_check() {
    let root = scratch("relay-forward");
    let (wrk, mac, mallory) = (
        Machine::new(&root, "worker"),
        Machine::new(&root, "mac"),
        Machine::new(&root, "mallory"),
    );
    let (wrk_person, mac_person) = (Person::says(true), Person::says(true));
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(20)),
        wrk_person.clone(),
    );
    let relay_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_addr = relay_listener.local_addr().unwrap();
    let target = waiting.addr;
    let relay = std::thread::spawn(move || {
        let (tcp, _) = relay_listener.accept().unwrap();
        let mut toward_mac = open_server(&mallory.identity, tcp, FAST).unwrap();
        let mut toward_wrk = open_client(&mallory.identity, &endpoint(target), FAST).unwrap();
        for _ in 0..2 {
            let from_mac: xcom::pair::proto::Msg = read_message(&mut toward_mac).unwrap();
            let from_wrk: xcom::pair::proto::Msg = read_message(&mut toward_wrk).unwrap();
            let _ = write_message(&mut toward_mac, &from_wrk);
            let _ = write_message(&mut toward_wrk, &from_mac);
        }
    });
    let got = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(relay_addr),
        FAST,
        mac_person.as_ref(),
    );
    relay.join().unwrap();
    let err = error_of(got);
    assert_eq!(pair_error(&err), &PairError::CommitmentMismatch, "{err:#}");
    assert_eq!(
        (mac_person.asked(), wrk_person.asked()),
        (0, 0),
        "no code was ever shown"
    );
    assert!(mac.trusted().peers().is_empty() && wrk.trusted().peers().is_empty());
}

/// The best a relay can do: run the honest protocol with its own key on each
/// side, so each leg is a valid pairing. Each person's screen then shows a
/// code for a different pair of keys, and the people see two different codes.
#[test]
fn a_relay_that_swaps_in_its_own_keys_makes_the_two_codes_differ() {
    let root = scratch("relay-honest");
    let (wrk, mac, mallory) = (
        Machine::new(&root, "worker"),
        Machine::new(&root, "mac"),
        Machine::new(&root, "mallory"),
    );
    let screens = Comparing::new();
    let (wrk_person, mac_person) = (Person::comparing(&screens), Person::comparing(&screens));
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(20)),
        wrk_person.clone(),
    );
    let relay_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay_addr = relay_listener.local_addr().unwrap();
    let target = waiting.addr;
    let relay = std::thread::spawn(move || {
        let (tcp, _) = relay_listener.accept().unwrap();
        let mut toward_mac = open_server(&mallory.identity, tcp, FAST).unwrap();
        let mut toward_wrk = open_client(&mallory.identity, &endpoint(target), FAST).unwrap();
        let seen_by_mac: Seen = toward_mac.exchange(Role::Worker, "worker").unwrap();
        let seen_by_wrk: Seen = toward_wrk.exchange(Role::Home, "mac").unwrap();
        // It claims the other person confirmed.
        let _ = toward_mac.decide(true);
        let _ = toward_wrk.decide(true);
        (seen_by_mac.code, seen_by_wrk.code)
    });
    let got = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(relay_addr),
        FAST,
        mac_person.as_ref(),
    );
    let (leg_to_mac, leg_to_wrk) = relay.join().unwrap();
    assert_ne!(leg_to_mac, leg_to_wrk, "the two legs have two codes");
    let screens = screens.seen();
    assert_eq!(screens.len(), 2, "both people were shown a code");
    assert_ne!(screens[0], screens[1], "and the codes differ: {screens:?}");
    let err = error_of(got);
    assert_eq!(pair_error(&err), &PairError::DeclinedHere, "{err:#}");
    assert!(mac.trusted().peers().is_empty());
    assert!(wrk.trusted().peers().is_empty());
    drop(waiting);
}

/// The name is read from the peer's hello, but the window does not refuse it
/// there: a refusal before the reveal would tell a stranger, for free and
/// without limit, which names the trust store holds. It checks after the
/// reveal, so the attempt costs a guess, and shows no code.
#[test]
fn a_name_that_belongs_to_another_device_costs_a_guess_and_shows_no_code() {
    let root = scratch("name-taken");
    let (wrk, other) = (Machine::new(&root, "worker"), Machine::new(&root, "other"));
    TrustStore::update(&wrk.store(), |store| {
        store
            .add(Peer {
                id: other.key.id(),
                name: "mac".into(),
                roles: [Role::Home].into(),
                made: None,
            })
            .unwrap()
    })
    .unwrap();
    let person = Person::says(true);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        person.clone(),
    );
    for _ in 0..3 {
        let stranger = Machine::new(&root, "stranger");
        let got = pair_with(
            &stranger.local("mac", Role::Home),
            &endpoint(waiting.addr),
            FAST,
            Person::says(true).as_ref(),
        );
        assert!(got.is_err(), "a name that is taken paired");
        std::thread::sleep(Duration::from_millis(300));
    }
    let err = error_of(waiting.result.join().unwrap());
    assert_eq!(err.downcast_ref::<Closed>(), Some(&Closed::UsedUp(3)));
    assert_eq!(
        person.asked(),
        0,
        "a code was shown for a name that is taken"
    );
    assert_eq!(wrk.trusted().peers().len(), 1);
}

/// An accept error that does not clear by itself (EMFILE) leaves the
/// connection queued. The loop must say so once and wait, not spin on it.
#[test]
fn a_persistent_accept_error_is_noted_once_and_does_not_spin() {
    let root = scratch("accept-error");
    let wrk = Machine::new(&root, "worker");
    let person = Person::says(true);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(2)),
        person.clone(),
    );
    let client = rustix::net::socket(
        rustix::net::AddressFamily::INET,
        rustix::net::SocketType::STREAM,
        None,
    )
    .unwrap();
    let mut held = support::exhaust_file_descriptors();
    // The window polls, so an accept that finds one free descriptor succeeds
    // and fails later in the gate; take the last one too.
    held.extend(std::fs::File::open("/dev/null").ok());
    rustix::net::connect(&client, &waiting.addr).unwrap();
    let before = support::cpu_time();
    std::thread::sleep(Duration::from_millis(600));
    let spent = support::cpu_time() - before;
    let notes = person.notes.lock().unwrap().clone();
    drop(held);
    let said = notes.iter().filter(|n| n.contains("accept failed")).count();
    assert!(
        spent < Duration::from_millis(200),
        "the window spent {spent:?} of CPU in 600 ms on an error it cannot clear"
    );
    assert_eq!(
        said,
        1,
        "the error is noted once, not on every try: {} notes",
        notes.len()
    );
    let closed = error_of(waiting.result.join().unwrap());
    assert!(matches!(
        closed.downcast_ref::<Closed>(),
        Some(Closed::Expired(_))
    ));
}

#[test]
fn a_pairing_on_the_last_guess_is_reported_as_paired() {
    let root = scratch("last-guess");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        Person::says(true),
    );
    for _ in 0..2 {
        let got = pair_with(
            &mac.local("mac", Role::Home),
            &endpoint(waiting.addr),
            FAST,
            Person::says(false).as_ref(),
        );
        assert_eq!(pair_error(&error_of(got)), &PairError::DeclinedHere);
        std::thread::sleep(Duration::from_millis(300));
    }
    let third = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::says(true).as_ref(),
    );
    let on_wrk = waiting.result.join().unwrap();
    assert!(third.is_ok(), "the dialer did not pair");
    assert!(wrk.trusted().find(&mac.key.id()).is_some());
    assert!(
        on_wrk.is_ok(),
        "the window wrote the pairing and then reported an error"
    );
}

#[test]
fn after_three_codes_that_nobody_confirmed_the_window_closes_and_refuses_the_fourth() {
    let root = scratch("guesses");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let person = Person::says(false);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        person.clone(),
    );
    for round in 1..=3 {
        let got = pair_with(
            &mac.local("mac", Role::Home),
            &endpoint(waiting.addr),
            FAST,
            Person::says(true).as_ref(),
        );
        let err = error_of(got);
        assert_eq!(
            pair_error(&err),
            &PairError::DeclinedThere,
            "round {round}: {err:#}"
        );
    }
    let closed = waiting.result.join().unwrap();
    let err = error_of(closed);
    assert_eq!(
        err.downcast_ref::<Closed>(),
        Some(&Closed::UsedUp(3)),
        "{err:#}"
    );
    assert_eq!(person.asked(), 3, "exactly three codes were shown");
    assert!(
        std::net::TcpStream::connect_timeout(&waiting.addr, Duration::from_secs(1)).is_err(),
        "the listener is gone"
    );
}

/// A TCP connection to `to` that leaves from the loopback address `from`:
/// the 127.0.0.0/8 block is all this machine's, so a test can have several
/// sources.
fn connect_from(from: std::net::Ipv4Addr, to: SocketAddr) -> TcpStream {
    use rustix::net::{bind, connect, socket, AddressFamily, SocketType};
    let fd = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
    bind(&fd, &std::net::SocketAddrV4::new(from, 0)).unwrap();
    connect(&fd, &to).unwrap();
    TcpStream::from(fd)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex_nonce(text: &str) -> [u8; xcom::pair::proto::NONCE_LEN] {
    let mut out = [0u8; xcom::pair::proto::NONCE_LEN];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

/// What an attacker in the middle does to learn a window's code: commit, take
/// the window's reveal, work out the code, and hang up before its own reveal.
/// `None` when the window closed the connection before it revealed.
fn learn_code_then_hang_up(attacker: &Machine, window: SocketAddr) -> Option<String> {
    use xcom::pair::proto::{code_of, commitment, Msg, Side, NONCE_LEN, PAIR_VERSION};
    let mut channel = open_client(&attacker.identity, &endpoint(window), FAST).ok()?;
    let nonce = [7u8; NONCE_LEN];
    let commit = commitment(Side::Initiator, &channel.binding.initiator, &nonce);
    let hello = Msg::Hello {
        version: PAIR_VERSION,
        role: "home".into(),
        name: "mac".into(),
        commit: hex(&commit),
    };
    write_message(&mut channel, &hello).ok()?;
    let Ok(Msg::Hello { .. }) = read_message::<Msg>(&mut channel) else {
        return None;
    };
    let Ok(Msg::Reveal { nonce: theirs }) = read_message::<Msg>(&mut channel) else {
        return None;
    };
    let code = code_of(&channel.binding, &nonce, &unhex_nonce(&theirs));
    Some(code.digits())
}

#[test]
fn a_peer_that_hangs_up_before_its_own_reveal_still_uses_up_the_guesses() {
    let root = scratch("grind");
    let (wrk, attacker) = (
        Machine::new(&root, "worker"),
        Machine::new(&root, "attacker"),
    );
    let person = Person::says(false);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        person.clone(),
    );
    let started = Instant::now();
    let mut learned = 0usize;
    while started.elapsed() < Duration::from_secs(10) && !waiting.result.is_finished() {
        if learn_code_then_hang_up(&attacker, waiting.addr).is_some() {
            learned += 1;
        }
    }
    assert!(
        waiting.result.is_finished(),
        "the window is still open after the attacker learned {learned} codes for free"
    );
    let err = error_of(waiting.result.join().unwrap());
    assert_eq!(
        err.downcast_ref::<Closed>(),
        Some(&Closed::UsedUp(3)),
        "{err:#}"
    );
    assert_eq!(learned, 3, "one code for each guess the window allows");
    assert_eq!(person.asked(), 0, "no person was asked");
}

/// A stranger that connects and says nothing must not keep the person at the
/// other machine out of the window.
#[test]
fn silent_connections_do_not_keep_the_other_person_out_of_the_window() {
    let root = scratch("silent");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let screens = Comparing::new();
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        Person::comparing(&screens),
    );
    let _idle: Vec<_> = (0..6)
        .map(|_| TcpStream::connect(waiting.addr).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let paired = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::comparing(&screens).as_ref(),
    );
    assert!(paired.is_ok(), "{:#}", paired.unwrap_err());
    waiting.result.join().unwrap().unwrap();
}

/// A person takes their time over a code. The window's attempt is then past
/// its handshake and must not be taken for a stalled one, which a full gate
/// closes for a newcomer.
#[test]
fn a_person_comparing_codes_for_longer_than_the_stall_time_is_not_cut_by_a_flood() {
    use std::net::Ipv4Addr;
    let root = scratch("slow-person");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let screens = Comparing::new();
    let slow = Person::new({
        let screens = Arc::clone(&screens);
        move |request, within| {
            std::thread::sleep(Duration::from_secs(4));
            screens.compare(&request.seen.code.digits(), within.min(FAST))
        }
    });
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        slow.clone(),
    );
    let dialer = std::thread::spawn({
        let (local, addr, screens) = (mac.local("mac", Role::Home), waiting.addr, screens);
        move || {
            pair_with(
                &local,
                &endpoint(addr),
                FAST,
                Person::comparing(&screens).as_ref(),
            )
        }
    });
    let started = Instant::now();
    while slow.asked() == 0 {
        assert!(started.elapsed() < FAST, "the window never showed a code");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Eight sources each send a byte and stall: the gate is full.
    let stalled: Vec<_> = (10..18u8)
        .map(|last| {
            let mut tcp = connect_from(Ipv4Addr::new(127, 0, 0, last), waiting.addr);
            std::io::Write::write_all(&mut tcp, &[0x16]).unwrap();
            tcp
        })
        .collect();
    std::thread::sleep(Duration::from_millis(3500));
    // A newcomer at a full gate closes the oldest handshake past its time.
    let _newcomer = connect_from(Ipv4Addr::new(127, 0, 0, 30), waiting.addr);
    let paired = dialer.join().unwrap();
    assert!(paired.is_ok(), "{:#}", paired.unwrap_err());
    drop(stalled);
    waiting.result.join().unwrap().unwrap();
}

/// Peers that all learn the code and hang up before their reveal, at the same
/// moment, are counted atomically: together they learn no more codes than
/// the window allows guesses.
#[test]
fn peers_that_grind_at_once_learn_no_more_codes_than_the_guesses_allow() {
    let root = scratch("grind-parallel");
    let wrk = Machine::new(&root, "worker");
    let attackers: Vec<_> = (0..8)
        .map(|n| Machine::new(&root, &format!("attacker{n}")))
        .collect();
    let person = Person::says(false);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        person.clone(),
    );
    let learned = AtomicUsize::new(0);
    let started = Instant::now();
    std::thread::scope(|scope| {
        for attacker in &attackers {
            scope.spawn(|| {
                while started.elapsed() < Duration::from_secs(5) && !waiting.result.is_finished() {
                    if learn_code_then_hang_up(attacker, waiting.addr).is_some() {
                        learned.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    let learned = learned.load(Ordering::SeqCst);
    assert!(learned <= 3, "{learned} codes were learned");
    let err = error_of(waiting.result.join().unwrap());
    assert_eq!(
        err.downcast_ref::<Closed>(),
        Some(&Closed::UsedUp(3)),
        "{err:#}"
    );
    assert_eq!(person.asked(), 0);
}

#[test]
fn connections_that_never_reach_a_code_do_not_use_up_the_guesses() {
    let root = scratch("noise");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let screens = Comparing::new();
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        Settings {
            exchange: Duration::from_millis(300),
            ..settings(Duration::from_secs(20))
        },
        Person::comparing(&screens),
    );
    for _ in 0..6 {
        // Garbage, then silence: the handshake fails or times out.
        let mut junk = TcpStream::connect(waiting.addr).unwrap();
        std::io::Write::write_all(&mut junk, b"GET / HTTP/1.1\r\n\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    let paired = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::comparing(&screens).as_ref(),
    );
    paired.unwrap();
    waiting.result.join().unwrap().unwrap();
}

#[test]
fn a_second_connection_while_one_is_being_compared_is_closed_unread() {
    let root = scratch("busy");
    let (wrk, mac, other) = (
        Machine::new(&root, "worker"),
        Machine::new(&root, "mac"),
        Machine::new(&root, "other"),
    );
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let hold_rx = Mutex::new(hold_rx);
    let holding = Person::new(move |_, _| {
        let _ = hold_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
        false
    });
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(30)),
        holding.clone(),
    );
    let first_addr = waiting.addr;
    let first = std::thread::spawn({
        let local = mac.local("mac", Role::Home);
        move || {
            pair_with(
                &local,
                &endpoint(first_addr),
                FAST,
                Person::says(true).as_ref(),
            )
        }
    });
    let started = Instant::now();
    while holding.asked() == 0 {
        assert!(
            started.elapsed() < FAST,
            "the first attempt never got a code"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let second = pair_with(
        &other.local("other", Role::Home),
        &endpoint(waiting.addr),
        Duration::from_secs(3),
        Person::says(true).as_ref(),
    );
    let err = error_of(second);
    assert!(
        matches!(pair_error(&err), PairError::Io(_) | PairError::TimedOut),
        "{err:#}"
    );
    assert_eq!(
        holding.asked(),
        1,
        "the second connection got no word with the person"
    );
    hold_tx.send(()).unwrap();
    let _ = first.join().unwrap();
    drop(waiting);
}

#[test]
fn the_window_closes_on_time_and_refuses_the_attempt_after_it() {
    let root = scratch("expiry");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let window = Duration::from_millis(700);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(window),
        Person::says(true),
    );
    let opened = Instant::now();
    let closed = waiting.result.join().unwrap();
    let took = opened.elapsed();
    let err = error_of(closed);
    assert_eq!(
        err.downcast_ref::<Closed>(),
        Some(&Closed::Expired(window)),
        "{err:#}"
    );
    assert!(
        took >= window && took < window + Duration::from_secs(1),
        "closed after {took:?}"
    );
    let late = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        Duration::from_secs(3),
        Person::says(true).as_ref(),
    );
    let err = error_of(late);
    assert!(matches!(pair_error(&err), PairError::Io(_)), "{err:#}");
    assert!(
        err.to_string().contains("xcom pair --accept"),
        "the error says what to do: {err:#}"
    );
    assert!(mac.trusted().peers().is_empty() && wrk.trusted().peers().is_empty());
}

#[test]
fn an_attempt_still_waiting_for_a_person_when_the_window_closes_is_cut() {
    let root = scratch("slow-person");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let longest_given = Arc::new(Mutex::new(Duration::ZERO));
    let slow = {
        let longest_given = Arc::clone(&longest_given);
        Person::new(move |_, within| {
            *longest_given.lock().unwrap() = within;
            std::thread::sleep(within);
            true
        })
    };
    let window = Duration::from_secs(2);
    let waiting = open_window(&wrk, "worker", Role::Worker, settings(window), slow);
    let got = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(waiting.addr),
        Duration::from_secs(8),
        Person::says(true).as_ref(),
    );
    let closed = waiting.result.join().unwrap();
    let err = error_of(closed);
    assert_eq!(
        err.downcast_ref::<Closed>(),
        Some(&Closed::Expired(window)),
        "{err:#}"
    );
    let given = *longest_given.lock().unwrap();
    assert!(
        given > Duration::ZERO && given <= window,
        "the person was given {given:?}, more than what the window had left"
    );
    let err = error_of(got);
    assert!(
        matches!(pair_error(&err), PairError::TimedOut | PairError::Io(_)),
        "{err:#}"
    );
    assert!(mac.trusted().peers().is_empty() && wrk.trusted().peers().is_empty());
}

#[test]
fn a_window_never_stays_open_longer_than_two_minutes() {
    let s = Settings::new("127.0.0.1:0".into(), Duration::from_secs(3600));
    assert_eq!(s.window, MAX_WINDOW);
    assert!(MAX_WINDOW <= Duration::from_secs(120));
}

#[test]
fn both_machines_claiming_one_role_is_refused_with_the_flag_to_use() {
    let root = scratch("same-role");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(5)),
        Person::says(true),
    );
    let got = pair_with(
        &mac.local("mac", Role::Worker),
        &endpoint(waiting.addr),
        FAST,
        Person::says(true).as_ref(),
    );
    let err = error_of(got);
    assert_eq!(pair_error(&err), &PairError::SameRole(Role::Worker));
    assert!(err.to_string().contains("--as home"));
}

#[test]
fn a_pairing_client_cannot_talk_to_a_serve_socket_and_leaves_no_trust() {
    let root = scratch("wall");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let server = Server::bind(
        wrk.identity.clone(),
        ServerSettings {
            listen: "127.0.0.1:0".into(),
            store: wrk.store(),
            agent_exe: PathBuf::from("/bin/false"),
            sessions: root.join("sessions"),
            max_sessions: 2,
            setup_timeout: Duration::from_secs(2),
            refusal_window: Duration::from_secs(60),
        },
    )
    .unwrap()
    .with_log(|_| {});
    let addr = server.local_addr().unwrap();
    let handle = server.handle().unwrap();
    let thread = std::thread::spawn(move || server.serve());
    let got = pair_with(
        &mac.local("mac", Role::Home),
        &endpoint(addr),
        Duration::from_secs(5),
        Person::says(true).as_ref(),
    );
    let err = error_of(got);
    assert!(pair_error(&err) != &PairError::DeclinedHere, "{err:#}");
    assert!(
        wrk.trusted().peers().is_empty(),
        "a serve socket pairs nobody"
    );
    assert!(mac.trusted().peers().is_empty());
    handle.stop();
    thread.join().unwrap();
}

#[test]
fn a_session_client_cannot_use_a_pairing_window() {
    let root = scratch("wall-reverse");
    let (wrk, mac) = (Machine::new(&root, "worker"), Machine::new(&root, "mac"));
    let person = Person::says(true);
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(3)),
        person.clone(),
    );
    let open = xcom::tls::Open {
        transport: xcom::tls::TRANSPORT_VERSION,
        view: None,
        programs: vec![],
        nice: 0,
        toolchain: None,
    };
    let dialed = xcom::tls::dial(&mac.identity, &mac.store(), &endpoint(waiting.addr), &open);
    assert!(dialed.is_err());
    assert_eq!(person.asked(), 0);
    let _ = waiting.result.join();
}

#[test]
fn pairing_with_itself_is_refused() {
    let root = scratch("itself");
    let wrk = Machine::new(&root, "worker");
    let waiting = open_window(
        &wrk,
        "worker",
        Role::Worker,
        settings(Duration::from_secs(3)),
        Person::says(true),
    );
    let got = pair_with(
        &wrk.local("worker", Role::Home),
        &endpoint(waiting.addr),
        FAST,
        Person::says(true).as_ref(),
    );
    let err = error_of(got);
    assert_eq!(pair_error(&err), &PairError::Itself);
    let _ = waiting.result.join();
}
