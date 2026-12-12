//! The machine that waits: `xcom pair --accept`. A window is a listener that
//! a person opens, that closes after a short time, and that allows a few
//! attempts. It starts no agent and reads no file; all it can do is pair.
//!
//! The limits, and what each stops:
//!
//! | Limit | Stops |
//! |---|---|
//! | Closes at `window` (at most 2 minutes), in-flight attempts included | An attacker waiting for a window to guess in |
//! | A few handshakes at once, fewer from one address; at the limit the oldest connection that has sent nothing is closed for the newcomer | A silent connection keeping the person's machine out |
//! | One attempt at a time past the commitment exchange; another is turned away before it reveals | A second connection racing the first for the person's attention |
//! | `max_guesses` attempts that reach this end's reveal (3), then the window closes | Many guesses at 10^-6 each |
//! | 2 s for a first byte, then 10 s for the handshake, commitments and nonces | A connection that holds a place and says nothing |
//!
//! An attempt counts as a guess when the window sends its reveal, whether or
//! not a code is ever shown. From that moment the peer can work out the code
//! and hang up before its own reveal if it is not the one it needs, so
//! counting only the codes a person saw would let a peer in the middle try
//! again for nothing. An attempt that ends before the reveal (a bad
//! handshake, a silent connection) is not a guess: nothing was learned. So a
//! stranger can at worst use up the guesses and close the window, which fails
//! closed.

use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::proto::PairError;
use super::session::open_server;
use super::store::{self, Met};
use super::{
    Local, Paired, Request, Ui, EXCHANGE_TIMEOUT, HANDSHAKE_LIMITS, MAX_GUESSES, MAX_WINDOW,
};
use crate::admission::{accept_blocking, AcceptErrors, Admission, Ticket};
use crate::trust::{How, Made, TrustStore};

/// How long a window waits, after it closes, for an attempt that was cut by
/// the same deadline to report.
const CLOSING_GRACE: Duration = Duration::from_millis(500);

pub struct Settings {
    pub listen: String,
    /// How long the window stays open; at most `MAX_WINDOW`.
    pub window: Duration,
    pub max_guesses: usize,
    pub exchange: Duration,
}

impl Settings {
    pub fn new(listen: String, window: Duration) -> Self {
        Settings {
            listen,
            window: window.min(MAX_WINDOW),
            max_guesses: MAX_GUESSES,
            exchange: EXCHANGE_TIMEOUT,
        }
    }
}

/// Why a window ended without a pairing.
#[derive(Debug, PartialEq, Eq)]
pub enum Closed {
    Expired(Duration),
    UsedUp(usize),
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Closed::Expired(window) => write!(
                f,
                "no pairing completed in {} s and the window is closed. Run `xcom pair --accept` \
                 again when the other machine is ready",
                window.as_secs()
            ),
            Closed::UsedUp(guesses) => write!(
                f,
                "{guesses} attempts reached the code exchange and none was confirmed, so the \
                 window is closed. If the codes differed each time, or an attempt ended without \
                 a code, something on the network may be between the two machines or trying to \
                 pair: do not pair over this network. Otherwise run `xcom pair --accept` again"
            ),
        }
    }
}

impl std::error::Error for Closed {}

pub struct Window {
    listener: TcpListener,
    settings: Settings,
    local: Arc<Local>,
}

/// An attempt's end, sent to the loop that listens.
enum End {
    Paired(Paired),
    Failed { why: String },
}

struct Shared {
    local: Arc<Local>,
    admission: Admission,
    /// Held by the one attempt that is past the commitment exchange.
    busy: AtomicBool,
    guesses: Guesses,
    end: Instant,
    exchange: Duration,
}

/// The attempts that reached the reveal. `take` checks and counts in one
/// atomic step, so concurrent attempts cannot both take the last one.
struct Guesses {
    used: AtomicUsize,
    max: usize,
}

impl Guesses {
    fn new(max: usize) -> Self {
        Guesses {
            used: AtomicUsize::new(0),
            max,
        }
    }

    fn used(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }

    fn take(&self) -> Result<(), PairError> {
        let mut seen = self.used();
        loop {
            if seen >= self.max {
                return Err(PairError::NotNow(format!(
                    "this window has used its {seen} guesses"
                )));
            }
            match self.used.compare_exchange_weak(
                seen,
                seen + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Ok(()),
                Err(now) => seen = now,
            }
        }
    }
}

/// The one place past the commitment exchange. It frees when the attempt
/// ends, a panic included.
struct Place<'a>(&'a AtomicBool);

impl<'a> Place<'a> {
    fn take(busy: &'a AtomicBool) -> Option<Self> {
        (!busy.swap(true, Ordering::SeqCst)).then_some(Place(busy))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Shared {
    /// The step before this end reveals: it leaves the handshake gate, takes
    /// the one place and counts a guess. All three happen before the nonce
    /// goes out, so a peer that is turned away learns nothing, the count
    /// cannot be skipped by hanging up, and a connection the gate closed
    /// first burns no guess.
    fn begin_comparison(&self, ticket: Ticket) -> Result<Place<'_>, PairError> {
        ticket
            .finish()
            .map_err(|e| PairError::NotNow(e.to_string()))?;
        let place = Place::take(&self.busy)
            .ok_or_else(|| PairError::NotNow("another attempt is being compared".into()))?;
        self.guesses.take()?;
        Ok(place)
    }
}

impl Window {
    /// Binds the listener. The window opens now; `run` waits on it.
    pub fn open(local: Local, settings: Settings) -> Result<Self> {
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
                "cannot listen on {addr}; is `xcom serve` or another pairing window running \
                 there? Stop it, or give another port with --listen ADDR:PORT"
            )
        })?;
        listener.set_nonblocking(true)?;
        Ok(Window {
            listener,
            settings,
            local: Arc::new(local),
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Waits for a pairing, up to the window. The first success ends it.
    pub fn run(self, ui: Arc<dyn Ui>) -> Result<Paired> {
        let end = Instant::now() + self.settings.window;
        let shared = Arc::new(Shared {
            local: Arc::clone(&self.local),
            admission: Admission::new(HANDSHAKE_LIMITS),
            busy: AtomicBool::new(false),
            guesses: Guesses::new(self.settings.max_guesses),
            end,
            exchange: self.settings.exchange,
        });
        let (done, results) = mpsc::channel::<End>();
        let mut errors = AcceptErrors::default();
        loop {
            if Instant::now() >= end {
                return self.close(&shared, &results);
            }
            // Read before the channel: an attempt sends its end while it still
            // holds the place, so if the place is free here, its end is
            // already in the channel and the drain below sees it.
            let used = shared.guesses.used();
            let used_up = used >= self.settings.max_guesses && !shared.busy.load(Ordering::SeqCst);
            match results.try_recv() {
                Ok(End::Paired(paired)) => return Ok(paired),
                Ok(End::Failed { why }) => {
                    ui.note(&format!("an attempt ended: {why}"));
                    continue;
                }
                Err(_) => {}
            }
            if used_up {
                return Err(Closed::UsedUp(used).into());
            }
            match accept_blocking(&self.listener) {
                Ok((tcp, from)) => {
                    errors.clear();
                    self.start(&shared, &ui, &done, tcp, from)
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    errors.clear();
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => errors.failed(&e, &|line| ui.note(line)),
            }
        }
    }

    /// The window is over. An attempt that is still running was cut by the
    /// same deadline and ends within a moment; its result is told truthfully,
    /// so the command never says "expired" over a pairing that was written.
    fn close(&self, shared: &Shared, results: &mpsc::Receiver<End>) -> Result<Paired> {
        // A pairing that finished just before the deadline is already in the
        // channel, so it is read even when no attempt is running. Other
        // attempts end too, and may report first.
        let wait = match shared.busy.load(Ordering::SeqCst) {
            true => CLOSING_GRACE,
            false => Duration::ZERO,
        };
        let until = Instant::now() + wait;
        while let Ok(end) = results.recv_timeout(until.saturating_duration_since(Instant::now())) {
            if let End::Paired(paired) = end {
                return Ok(paired);
            }
        }
        Err(Closed::Expired(self.settings.window).into())
    }

    fn start(
        &self,
        shared: &Arc<Shared>,
        ui: &Arc<dyn Ui>,
        done: &mpsc::Sender<End>,
        tcp: TcpStream,
        from: SocketAddr,
    ) {
        let Some(ticket) = shared.admission.admit(&tcp) else {
            // Closed unread: every place is held by a connection that has
            // already sent something.
            return;
        };
        let (shared, ui, done) = (Arc::clone(shared), Arc::clone(ui), done.clone());
        std::thread::spawn(move || attempt(&shared, ui.as_ref(), (tcp, ticket), (from, &done)));
    }
}

/// Runs one connection and sends its end. The end goes into the channel
/// while the place is still held, so the loop never sees it free and the
/// channel empty for a pairing that was written. A connection that sends no
/// first byte has nothing to tell the person.
///
/// The ticket is given up when the attempt takes the place: from then on a
/// person may take as long as the window allows, and a handshake that
/// stalls is a handshake, which a full gate may close for a newcomer.
fn attempt(
    shared: &Shared,
    ui: &dyn Ui,
    (tcp, ticket): (TcpStream, Ticket),
    (from, done): (SocketAddr, &mpsc::Sender<End>),
) {
    if !ticket.wait_for_first_byte(&tcp, shared.exchange) {
        return;
    }
    let mut ticket = Some(ticket);
    let mut place = None;
    let result = (|| -> Result<Paired> {
        let local = &shared.local;
        let mut channel = open_server(&local.identity, tcp, shared.exchange)?;
        channel.allow(shared.exchange);
        let seen = channel.exchange_gated(local.role, &local.name, &mut || {
            let held = ticket.take().expect("the ticket is held until the reveal");
            place = Some(shared.begin_comparison(held)?);
            Ok(())
        })?;
        let met = Met {
            id: channel.peer,
            offered_name: seen.name.clone(),
            chosen_name: local.chosen_name.clone(),
            my_role: seen.my_role,
            made: Made::now(How::Code),
        };
        let will_pair = store::plan(&TrustStore::load(&local.store)?, &met)?;
        let request = Request {
            from: from.to_string(),
            own: local.identity.id(),
            own_name: local.name.clone(),
            peer: channel.peer,
            seen: seen.clone(),
            will_pair,
        };
        let left = |end: Instant| end.saturating_duration_since(Instant::now());
        if left(shared.end).is_zero() {
            return Err(PairError::TimedOut.into());
        }
        let confirmed = ui.ask(&request, left(shared.end));
        channel.allow(left(shared.end));
        channel.decide(confirmed)?;
        let (peer, added) = store::record(&local.store, &met)
            .context("both people confirmed, but the trust store could not be written")?;
        Ok(Paired {
            peer,
            added,
            my_role: seen.my_role,
        })
    })();
    let end = match result {
        Ok(paired) => End::Paired(paired),
        Err(e) => End::Failed {
            why: format!("{e:#}"),
        },
    };
    let _ = done.send(end);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::testing::{evicted_ticket, held_ticket};
    use crate::device::DeviceKey;
    use crate::private_dir::PrivateDir;
    use crate::tls::Identity;
    use crate::trust::Role;

    fn shared(dir: &PrivateDir) -> Shared {
        let key = DeviceKey::generate().unwrap();
        let local = Local {
            identity: Identity::new(&key).unwrap(),
            role: Role::Worker,
            name: "worker".into(),
            store: dir.path().join("trust"),
            chosen_name: None,
        };
        Shared {
            local: Arc::new(local),
            admission: Admission::new(HANDSHAKE_LIMITS),
            busy: AtomicBool::new(false),
            guesses: Guesses::new(MAX_GUESSES),
            end: Instant::now() + Duration::from_secs(60),
            exchange: EXCHANGE_TIMEOUT,
        }
    }

    #[test]
    fn a_connection_the_gate_closed_burns_no_guess_and_takes_no_place() {
        let dir = PrivateDir::create("window").unwrap();
        let shared = shared(&dir);
        assert!(shared.begin_comparison(evicted_ticket()).is_err());
        assert_eq!(
            shared.guesses.used(),
            0,
            "a closed connection burned a guess"
        );
        assert!(!shared.busy.load(Ordering::SeqCst));
        let place = shared.begin_comparison(held_ticket());
        assert!(place.is_ok());
        assert_eq!(shared.guesses.used(), 1);
    }
}
