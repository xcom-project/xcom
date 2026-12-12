//! Pairing by a short code. Two people at two machines add each other to
//! their trust stores by comparing six digits, instead of copying 63-character
//! device IDs. The design and its threat model are in `docs/spec/security.md`.
//!
//! - `proto`: the messages, the commitments and the code. No sockets.
//! - `session`: the TLS channel the messages run in.
//! - `window`: the machine that waits: a listener that is open for a short
//!   time and counts the attempts it allows.
//! - `dial`: the machine that connects, once.
//! - `store`: what a successful pairing writes to the trust store.
//!
//! Joining with a token is the same machinery with a secret in place of a
//! person: `token` (the secret and its proof), `offer` (the home's listener,
//! a window that closes when the token is spent), `join` (the machine that
//! dials with the secret).

pub mod dial;
pub mod join;
pub mod offer;
pub mod proto;
pub mod session;
pub mod store;
pub mod token;
pub mod window;

use std::path::PathBuf;
use std::time::Duration;

use crate::admission::Limits;
use crate::device::DeviceId;
use crate::tls::Identity;
use crate::trust::{Added, Peer, Role};

use self::proto::Seen;

/// The longest a pairing window stays open, and the longest a person has to
/// compare the codes. A short window is the rate limit's other half: it
/// bounds how long an attacker has to be on the network.
pub const MAX_WINDOW: Duration = Duration::from_secs(120);

/// How long the TLS handshake and the exchange of commitments and nonces may
/// take. Both are machines talking; a person is not involved yet.
pub const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

/// Who may be in a handshake at a window or an offer before a first message
/// has been read: a few at once, and fewer from one address. The step after
/// that (the commitment exchange, the proof) is serialised separately.
pub const HANDSHAKE_LIMITS: Limits = Limits {
    total: 8,
    per_source: 4,
    first_byte: Duration::from_secs(2),
    stalled_after: Duration::from_secs(3),
};

/// Attempts a window lets reach its reveal before it closes. Once the window
/// has revealed, the peer can work out the code, so each such attempt is one
/// guess for an attacker at 10^-6, whether or not a person is shown the code;
/// a window allows three.
pub const MAX_GUESSES: usize = 3;

/// This machine, as a pairing needs it.
pub struct Local {
    pub identity: Identity,
    /// The role this machine plays. Only this machine's own command sets it:
    /// `xcom pair --accept` is a worker and `xcom pair` is a home unless
    /// `--as` says otherwise.
    pub role: Role,
    /// How this machine names itself to the other.
    pub name: String,
    pub store: PathBuf,
    /// What to call the other machine here, in place of the name it gave.
    pub chosen_name: Option<String>,
}

/// A code is ready for a person to compare.
pub struct Request {
    /// Where the other machine is.
    pub from: String,
    /// This machine, so the person can read both IDs beside the code.
    pub own: DeviceId,
    pub own_name: String,
    pub peer: DeviceId,
    pub seen: Seen,
    /// What the store will hold if the person confirms.
    pub will_pair: Peer,
}

/// How a pairing talks to a person. The command-line implementation prompts
/// on a terminal or speaks JSON; a test answers for the person.
pub trait Ui: Send + Sync {
    /// Shows the code and returns whether the person confirmed that the other
    /// screen shows the same one. `within` is how long the person has; a
    /// person who is too late has not confirmed.
    fn ask(&self, request: &Request, within: Duration) -> bool;

    /// A line for the person that is not a question.
    fn note(&self, line: &str);
}

/// A finished pairing.
#[derive(Debug)]
pub struct Paired {
    pub peer: Peer,
    pub added: Added,
    pub my_role: Role,
}
