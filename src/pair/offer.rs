//! The home's side of a join: `xcom pair --token`. An offer is a listener
//! that lives as long as one token. It is a pairing window whose person is a
//! secret: it admits an unknown key on one connection only, the one that
//! proves the secret, and it closes when the token is spent, expires, or has
//! been shown three wrong proofs.
//!
//! | Limit | Stops |
//! |---|---|
//! | Closes at the token's life (at most an hour), in-flight attempts included | A token that outlives its use |
//! | The first success spends the token, under one lock | A second machine joining with the same line |
//! | 3 wrong proofs, then it closes | Guessing a 128-bit secret, and a relayed or replayed proof tried again |
//! | A few handshakes at once, fewer from one address; at the limit the oldest connection that has sent nothing is closed for the newcomer | A silent connection keeping the machine that holds the secret out |
//! | The proof is checked and the token spent in one critical section | Two machines at once both seeing an unspent token |
//! | 2 s for a first byte, then 10 s for the handshake and the join message | A connection that holds a place and says nothing |
//!
//! An attempt that ends before it sends a proof (a bad handshake, a timeout)
//! is not counted: it proved nothing, and counting it would let anyone close
//! the offer by connecting and saying nothing.

use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::join::{Msg, JOIN_VERSION};
use super::proto::{unhex, Binding};
use super::session::{serve_channel, JOINING};
use super::store::{self, Met};
use super::token::{Secret, MAX_FAILURES, MAX_LIFE, PROOF_LEN};
use super::{Local, Paired, EXCHANGE_TIMEOUT, HANDSHAKE_LIMITS};
use crate::admission::{accept_blocking, AcceptErrors, Admission, Ticket};
use crate::device::DeviceId;
use crate::seen::{self, Spot};
use crate::tls::{read_message, write_message, DEFAULT_PORT};
use crate::trust::{check_name, How, Made, Role, TrustStore};

/// How long an offer waits, after it closes, for an attempt that the same
/// deadline cut to report.
const CLOSING_GRACE: Duration = Duration::from_millis(500);

pub struct Settings {
    pub listen: String,
    /// How long the token lives; at most `MAX_LIFE`.
    pub life: Duration,
    pub max_failures: usize,
    pub exchange: Duration,
}

impl Settings {
    pub fn new(listen: String, life: Duration) -> Self {
        Settings {
            listen,
            life: life.min(MAX_LIFE),
            max_failures: MAX_FAILURES,
            exchange: EXCHANGE_TIMEOUT,
        }
    }
}

/// Why an offer ended without a join.
#[derive(Debug, PartialEq, Eq)]
pub enum Closed {
    Expired(Duration),
    Failed(usize),
    Cancelled,
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Closed::Expired(life) => write!(
                f,
                "no machine joined in {} s and the token is dead. Make another with \
                 `xcom pair --token`",
                life.as_secs()
            ),
            Closed::Failed(n) => write!(
                f,
                "{n} proofs of the secret were wrong, so the token is dead and the listener is \
                 closed. Either the line was mistyped, or something on the network is trying to \
                 join. Make another token with `xcom pair --token` once you know which"
            ),
            Closed::Cancelled => f.write_str("the join was called off; the token is dead"),
        }
    }
}

impl std::error::Error for Closed {}

/// What the joining machine sent.
pub struct Request {
    pub version: u32,
    pub role: String,
    pub name: String,
    pub proof: String,
}

#[derive(Default)]
struct State {
    spent: bool,
    failures: usize,
}

struct Shared {
    local: Local,
    secret: Secret,
    how: How,
    state: Mutex<State>,
    admission: Admission,
    deadline: Instant,
    max_failures: usize,
    exchange: Duration,
    cancel: Arc<AtomicBool>,
}

/// The token was spent by this attempt and the join then failed, so no other
/// machine can use it and the offer ends. An attempt that merely lost the
/// race to the one that spent the token does not carry it.
#[derive(Debug)]
struct SpentThenFailed(&'static str);

impl std::fmt::Display for SpentThenFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// An attempt's end, sent to the loop that listens.
enum End {
    Joined(Paired),
    Failed { why: String, spent: bool },
}

pub struct Offer {
    listener: TcpListener,
    settings: Settings,
    shared: Arc<Shared>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn joiner_role(&self) -> Role {
        store::role_of_peer(self.local.role)
    }

    /// `admit` for a connection that holds a place in the handshake gate. The
    /// connection leaves the gate before the token can be spent, so the gate
    /// cannot close it between the spend and the reply. A connection that was
    /// closed already spends nothing and counts no proof.
    fn admit_connection(
        &self,
        ticket: Ticket,
        binding: &Binding,
        peer: DeviceId,
        request: &Request,
    ) -> std::result::Result<Met, String> {
        ticket.finish().map_err(|e| e.to_string())?;
        self.admit(binding, peer, request)
    }

    /// Decides one request, and spends the token if it is accepted. The
    /// whole decision is one critical section: two joins at once cannot both
    /// see an unspent token. The error is what the joining machine is told.
    pub fn admit(
        &self,
        binding: &Binding,
        peer: DeviceId,
        request: &Request,
    ) -> std::result::Result<Met, String> {
        let mut state = self.lock();
        if state.spent {
            return Err(
                "this token was already used; make another with `xcom pair --token`".into(),
            );
        }
        if Instant::now() >= self.deadline {
            return Err("this token has expired; make another with `xcom pair --token`".into());
        }
        if state.failures >= self.max_failures {
            return Err("this token was closed after too many wrong secrets".into());
        }
        if request.version != JOIN_VERSION {
            return Err(format!(
                "the home speaks join version {JOIN_VERSION}, not {}; install the same xcom on \
                 both machines",
                request.version
            ));
        }
        let proved = unhex::<PROOF_LEN>(&request.proof)
            .is_some_and(|proof| self.secret.accepts(binding, &proof));
        if !proved {
            state.failures += 1;
            return Err("the secret was not accepted".into());
        }
        let wanted = self.joiner_role();
        if request.role != wanted.label() {
            return Err(format!(
                "this token is for a machine that joins as a {wanted}, and this one says it is \
                 a {}; give `xcom join` --as {wanted}, or make a token with --join-as",
                request.role
            ));
        }
        check_name(&request.name).map_err(|e| format!("{e}; give the joining machine a name"))?;
        let met = Met {
            id: peer,
            offered_name: request.name.clone(),
            chosen_name: self.local.chosen_name.clone(),
            my_role: self.local.role,
            made: Made::now(self.how),
        };
        let held = TrustStore::load(&self.local.store).map_err(|e| format!("{e:#}"))?;
        store::plan(&held, &met).map_err(|e| format!("{e:#}"))?;
        state.spent = true;
        Ok(met)
    }
}

impl Offer {
    /// Binds the listener. The token's life starts now; `run` waits on it.
    pub fn open(local: Local, settings: Settings, secret: Secret, how: How) -> Result<Self> {
        let addr = settings
            .listen
            .to_socket_addrs()
            .with_context(|| {
                format!(
                    "'{}' is not an address and port, such as 192.0.2.5:7620",
                    settings.listen
                )
            })?
            .next()
            .context("the listen address resolved to nothing")?;
        let listener = TcpListener::bind(addr).with_context(|| {
            format!(
                "cannot listen on {addr}; is `xcom serve` or a pairing window running there? \
                 Stop it, or give another port with --listen ADDR:PORT"
            )
        })?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            local,
            secret,
            how,
            state: Mutex::default(),
            admission: Admission::new(HANDSHAKE_LIMITS),
            deadline: Instant::now() + settings.life,
            max_failures: settings.max_failures,
            exchange: settings.exchange,
            cancel: Arc::default(),
        });
        Ok(Offer {
            listener,
            settings,
            shared,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Setting it to true ends `run` with `Closed::Cancelled`.
    pub fn canceller(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.cancel)
    }

    /// Waits for a join, up to the token's life. The first success ends it,
    /// and with it the listener.
    pub fn run(self, note: &dyn Fn(&str)) -> Result<Paired> {
        let shared = &self.shared;
        let (done, results) = mpsc::channel::<End>();
        let mut errors = AcceptErrors::default();
        loop {
            if shared.cancel.load(Ordering::SeqCst) {
                return Err(Closed::Cancelled.into());
            }
            if Instant::now() >= shared.deadline {
                return self.close(&results);
            }
            let (failures, spent) = {
                let state = shared.lock();
                (state.failures, state.spent)
            };
            // A spent token has a join to report; no other proof is accepted
            // once the failures are used up, so none is worth waiting for.
            if failures >= shared.max_failures && !spent {
                return Err(Closed::Failed(failures).into());
            }
            match results.try_recv() {
                Ok(End::Joined(paired)) => return Ok(paired),
                Ok(End::Failed { why, spent: true }) => bail!("{why}"),
                Ok(End::Failed { why, spent: false }) => {
                    note(&format!("an attempt ended: {why}"));
                    continue;
                }
                Err(_) => {}
            }
            match accept_blocking(&self.listener) {
                Ok((tcp, from)) => {
                    errors.clear();
                    self.start(&done, tcp, from)
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    errors.clear();
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => errors.failed(&e, note),
            }
        }
    }

    /// The token is dead. If it was spent, the attempt that spent it ends
    /// within a moment and its result is told, so the command never says
    /// "expired" over a join that was written. Whether it was spent is the
    /// token's own state, which the handshake gate cannot clear: the gate may
    /// close a stalled connection, and a stalled one may be this attempt.
    fn close(&self, results: &mpsc::Receiver<End>) -> Result<Paired> {
        if self.shared.lock().spent {
            // Other attempts end too, and may report first.
            let until = Instant::now() + CLOSING_GRACE;
            while let Ok(end) =
                results.recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                match end {
                    End::Joined(paired) => return Ok(paired),
                    End::Failed { why, spent: true } => bail!("{why}"),
                    End::Failed { .. } => {}
                }
            }
        }
        Err(Closed::Expired(self.settings.life).into())
    }

    fn start(&self, done: &mpsc::Sender<End>, tcp: TcpStream, from: SocketAddr) {
        let Some(ticket) = self.shared.admission.admit(&tcp) else {
            // Closed unread: every place is held by a connection that has
            // already sent something.
            return;
        };
        let (shared, done) = (Arc::clone(&self.shared), done.clone());
        std::thread::spawn(move || attempt(&shared, (tcp, ticket), (from, &done)));
    }
}

/// Runs one connection and sends its end. A connection that sends no first
/// byte has nothing to report.
fn attempt(
    shared: &Shared,
    (tcp, ticket): (TcpStream, Ticket),
    (from, done): (SocketAddr, &mpsc::Sender<End>),
) {
    if !ticket.wait_for_first_byte(&tcp, shared.exchange) {
        return;
    }
    let end = match talk(shared, (tcp, ticket), from) {
        Ok(paired) => End::Joined(paired),
        Err(e) => End::Failed {
            spent: e.downcast_ref::<SpentThenFailed>().is_some(),
            why: format!("{e:#}"),
        },
    };
    let _ = done.send(end);
}

/// The ticket is given up once the proof is accepted: from then on the token
/// is spent and this attempt is the only one that matters, so a full gate
/// must not close it as a stalled handshake.
fn talk(shared: &Shared, (tcp, ticket): (TcpStream, Ticket), from: SocketAddr) -> Result<Paired> {
    let mut channel = serve_channel(JOINING, &shared.local.identity, tcp, shared.exchange)?;
    channel.allow(shared.exchange);
    let hello: Msg = read_message(&mut channel).context("no join message came")?;
    let Msg::Join {
        version,
        role,
        name,
        proof,
    } = hello
    else {
        bail!("{from} sent something other than a join");
    };
    let request = Request {
        version,
        role,
        name,
        proof,
    };
    let met = match shared.admit_connection(ticket, &channel.binding, channel.peer, &request) {
        Ok(met) => met,
        Err(reason) => {
            let _ = write_message(
                &mut channel,
                &Msg::Refused {
                    reason: reason.clone(),
                },
            );
            bail!("refused {from}: {reason}");
        }
    };
    let (peer, added) = match store::record(&shared.local.store, &met) {
        Ok(done) => done,
        Err(e) => {
            let reason = "the home could not write its trust store; the token is spent, so \
                          make another";
            let _ = write_message(
                &mut channel,
                &Msg::Refused {
                    reason: reason.into(),
                },
            );
            return Err(e.context(SpentThenFailed(reason)));
        }
    };
    if shared.local.role == Role::Home {
        remember_spot(&shared.local.store, &peer.id, from);
    }
    // The join stands even if this reply is lost: the home has stored the
    // worker, and the worker, which gets no `Joined`, stores nothing.
    let _ = write_message(
        &mut channel,
        &Msg::Joined {
            name: shared.local.name.clone(),
        },
    );
    Ok(Paired {
        peer,
        added,
        my_role: shared.local.role,
    })
}

/// A worker that just joined is reached at the address it joined from. Only
/// an order for the first search: the port is the default one a worker
/// serves on, since the joining connection's port says nothing about it.
fn remember_spot(store: &Path, id: &DeviceId, from: SocketAddr) {
    if let Some(dir) = store.parent() {
        let spot = Spot::of_ip(from.ip(), DEFAULT_PORT);
        let _ = seen::remember(&dir.join("seen"), id, spot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{DeviceKey, SPKI_LEN};
    use crate::pair::proto::hex;
    use crate::pair::proto::EXPORTER_LEN;
    use crate::private_dir::PrivateDir;
    use crate::tls::Identity;

    struct Fixture {
        _dir: PrivateDir,
        offer: Offer,
        secret: Secret,
    }

    fn fixture(life: Duration) -> Fixture {
        let dir = PrivateDir::create("offer").unwrap();
        let key = DeviceKey::generate().unwrap();
        let local = Local {
            identity: Identity::new(&key).unwrap(),
            role: Role::Home,
            name: "mac".into(),
            store: dir.path().join("trust"),
            chosen_name: None,
        };
        let secret = Secret::fresh().unwrap();
        let again = secret.clone();
        let offer = Offer::open(
            local,
            Settings::new("127.0.0.1:0".into(), life),
            again,
            How::Token,
        )
        .unwrap();
        Fixture {
            _dir: dir,
            offer,
            secret,
        }
    }

    fn binding() -> Binding {
        Binding {
            initiator: [1; SPKI_LEN],
            acceptor: [2; SPKI_LEN],
            exporter: [3; EXPORTER_LEN],
        }
    }

    fn request(secret: &Secret, binding: &Binding, name: &str) -> Request {
        Request {
            version: JOIN_VERSION,
            role: "worker".into(),
            name: name.into(),
            proof: hex(&secret.prove(binding)),
        }
    }

    fn peer() -> DeviceId {
        DeviceKey::generate().unwrap().id()
    }

    #[test]
    fn the_first_proof_spends_the_token_and_the_second_is_refused() {
        let f = fixture(Duration::from_secs(60));
        let shared = &f.offer.shared;
        let b = binding();
        assert!(shared
            .admit(&b, peer(), &request(&f.secret, &b, "worker"))
            .is_ok());
        let again = shared.admit(&b, peer(), &request(&f.secret, &b, "one"));
        assert!(again.unwrap_err().contains("already used"));
        assert_eq!(
            shared.lock().failures,
            0,
            "a spent token is not a wrong proof"
        );
    }

    #[test]
    fn a_connection_the_gate_closed_does_not_spend_the_token() {
        let f = fixture(Duration::from_secs(60));
        let shared = &f.offer.shared;
        let b = binding();
        let closed = crate::admission::testing::evicted_ticket();
        let refused =
            shared.admit_connection(closed, &b, peer(), &request(&f.secret, &b, "worker"));
        assert!(
            refused.is_err(),
            "the token was spent for a closed connection"
        );
        assert!(!shared.lock().spent);
        assert_eq!(shared.lock().failures, 0);
        let held = crate::admission::testing::held_ticket();
        let ok = shared.admit_connection(held, &b, peer(), &request(&f.secret, &b, "worker"));
        assert!(ok.is_ok(), "{:?}", ok.err());
        assert!(shared.lock().spent);
    }

    #[test]
    fn an_expired_token_is_refused_even_with_the_right_proof() {
        let f = fixture(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        let b = binding();
        let refused = f
            .offer
            .shared
            .admit(&b, peer(), &request(&f.secret, &b, "worker"));
        assert!(refused.unwrap_err().contains("expired"));
        assert!(!f.offer.shared.lock().spent);
    }

    #[test]
    fn a_wrong_proof_is_counted_and_the_third_closes_the_token_to_the_right_one() {
        let f = fixture(Duration::from_secs(60));
        let shared = &f.offer.shared;
        let b = binding();
        let wrong = Secret::fresh().unwrap();
        for n in 1..=MAX_FAILURES {
            let refused = shared.admit(&b, peer(), &request(&wrong, &b, "worker"));
            assert!(refused.unwrap_err().contains("not accepted"));
            assert_eq!(shared.lock().failures, n);
        }
        let right = shared.admit(&b, peer(), &request(&f.secret, &b, "worker"));
        assert!(right.unwrap_err().contains("too many wrong"));
    }

    #[test]
    fn a_token_made_for_a_worker_refuses_a_machine_that_says_it_is_a_home() {
        let f = fixture(Duration::from_secs(60));
        let b = binding();
        let mut asked = request(&f.secret, &b, "worker");
        asked.role = "home".into();
        let refused = f.offer.shared.admit(&b, peer(), &asked).unwrap_err();
        assert!(refused.contains("--as worker"), "{refused}");
        assert!(
            !f.offer.shared.lock().spent,
            "a mistake does not burn the token"
        );
    }
}
