//! The pairing exchange: commit, reveal, compare, decide.
//!
//! Each side sends a commitment to a random nonce before it sees the other's
//! nonce, and reveals its own only after it holds the other's commitment.
//! The code both people compare is six digits of
//! `SHA-256(label, both keys, both nonces, TLS exporter)`.
//!
//! Without the commitments an attacker in the middle could choose its keys
//! after seeing the honest ones, and search for two keys whose codes agree on
//! both sides: about 2^10 keys for each side, under a second (see the test
//! `without_commitments_a_forger_finds_agreeing_codes_with_2048_keys`).
//! With them the attacker must fix its nonce before it learns the honest
//! nonce, so the code is uniform in its view and one attempt succeeds with
//! probability 10^-6.

use std::fmt;
use std::io::{Read, Write};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::device::SPKI_LEN;
use crate::tls::{read_message, write_message};
use crate::trust::{check_name, Role};

/// The version of this exchange, also in the ALPN name `xcom-pair/1`.
pub const PAIR_VERSION: u32 = 1;

/// The ALPN of a pairing socket. A session socket (`xcom/5`) never accepts an
/// unknown key, and a pairing socket never starts an agent.
pub const ALPN: &[u8] = b"xcom-pair/1";

/// The TLS exporter label (RFC 8446 section 7.5, RFC 5705).
pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-xcom-pairing";

pub const NONCE_LEN: usize = 32;
pub const EXPORTER_LEN: usize = 32;

/// Which end of the connection a machine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Opened the connection: `xcom pair`.
    Initiator,
    /// Waited for it: `xcom pair --accept`.
    Acceptor,
}

impl Side {
    fn tag(self) -> u8 {
        match self {
            Side::Initiator => b'I',
            Side::Acceptor => b'A',
        }
    }

    pub fn other(self) -> Side {
        match self {
            Side::Initiator => Side::Acceptor,
            Side::Acceptor => Side::Initiator,
        }
    }
}

/// What the two ends of the TLS session fix before any pairing message: both
/// keys as the handshake showed them, and the session's exporter output.
#[derive(Clone, PartialEq, Eq)]
pub struct Binding {
    pub initiator: [u8; SPKI_LEN],
    pub acceptor: [u8; SPKI_LEN],
    pub exporter: [u8; EXPORTER_LEN],
}

impl Binding {
    fn key_of(&self, side: Side) -> &[u8; SPKI_LEN] {
        match side {
            Side::Initiator => &self.initiator,
            Side::Acceptor => &self.acceptor,
        }
    }
}

/// Six decimal digits, shown as `482 913`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Code(u32);

impl Code {
    pub fn digits(self) -> String {
        format!("{:06}", self.0)
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// What this machine brings to the exchange.
pub struct Me<'a> {
    pub side: Side,
    /// The role this machine plays. It is never taken from the other
    /// machine: a window that says "I am home" must not be able to make the
    /// machine that connected into its worker.
    pub role: Role,
    /// How this machine names itself; one word `check_name` accepts.
    pub name: &'a str,
    pub binding: &'a Binding,
}

/// What the other machine said, and the code both ends hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub name: String,
    /// The role the other machine plays.
    pub peer_role: Role,
    /// The role this machine plays.
    pub my_role: Role,
    pub code: Code,
}

/// Why an exchange ended without a pairing. Each message says what to do.
#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    /// The other end sent something this exchange does not allow.
    Violation(String),
    /// The nonce the other end revealed is not the one it committed to.
    CommitmentMismatch,
    Version(u32),
    /// Both ends play one role.
    SameRole(Role),
    /// The other end's name is not a device name.
    BadName(String),
    /// A person at this end said the codes differ.
    DeclinedHere,
    /// The person at the other end said the codes differ, or no.
    DeclinedThere,
    /// The address leads back to this machine.
    Itself,
    /// This end turned the attempt away before it revealed anything.
    NotNow(String),
    TimedOut,
    Io(String),
}

impl fmt::Display for PairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PairError::Violation(what) => write!(
                f,
                "the other machine broke the pairing protocol ({what}); nothing was paired. \
                 If it is an xcom of the same version, run `xcom pair` again; if not, \
                 something else is answering on that address"
            ),
            PairError::CommitmentMismatch => f.write_str(
                "the other machine's reveal does not match its commitment, so it changed its \
                 mind after seeing ours; nothing was paired. Someone on the network may be \
                 interfering. Do not retry on this network until you know who",
            ),
            PairError::Version(v) => write!(
                f,
                "the other machine speaks pairing version {v}, this xcom speaks {PAIR_VERSION}; \
                 install the same xcom on both machines"
            ),
            PairError::SameRole(role) => write!(
                f,
                "both machines are pairing as {role}; one must be the worker and one the home. \
                 `xcom pair --accept` is a worker unless --as says otherwise, and `xcom pair` \
                 is a home unless --as says otherwise. Give one of them --as {}",
                match role {
                    Role::Home => "worker",
                    Role::Worker => "home",
                }
            ),
            PairError::BadName(name) => write!(
                f,
                "the other machine calls itself '{name}', which is not a device name; \
                 name it yourself with --name NAME"
            ),
            PairError::DeclinedHere => f.write_str(
                "you said the codes differ, so nothing was paired. If the codes really differed, \
                 someone on the network may be between the two machines",
            ),
            PairError::DeclinedThere => f.write_str(
                "the person at the other machine did not confirm, so nothing was paired; \
                 nothing was added here",
            ),
            PairError::Itself => {
                f.write_str("that address is this machine; give the address of the other one")
            }
            PairError::NotNow(why) => write!(
                f,
                "this machine cannot take this attempt now ({why}); nothing was paired. \
                 Run both commands again"
            ),
            PairError::TimedOut => f.write_str(
                "the other machine did not answer in time; nothing was paired. \
                 Run both commands again",
            ),
            PairError::Io(why) => write!(
                f,
                "the connection broke ({why}); nothing was paired. Run both commands again"
            ),
        }
    }
}

impl std::error::Error for PairError {}

impl From<anyhow::Error> for PairError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::TimedOut => PairError::TimedOut,
            _ => match e.downcast::<PairError>() {
                Ok(pair) => pair,
                Err(other) => PairError::Io(format!("{other:#}")),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum Msg {
    Hello {
        version: u32,
        /// The role the sender plays.
        role: String,
        name: String,
        /// Hex of the commitment to the nonce.
        commit: String,
    },
    Reveal {
        nonce: String,
    },
    Decision {
        accept: bool,
    },
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn fresh_nonce() -> anyhow::Result<[u8; NONCE_LEN]> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("the system cannot make random bytes"))?;
    Ok(nonce)
}

/// The commitment of `side`, which holds `key`, to `nonce`. It names the side
/// and the key so that a commitment cannot be reflected back to its maker or
/// moved to another key.
pub fn commitment(side: Side, key: &[u8; SPKI_LEN], nonce: &[u8; NONCE_LEN]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"xcom pairing v1 commit");
    hash.update([side.tag()]);
    hash.update(key);
    hash.update(nonce);
    hash.finalize().into()
}

/// The code for these keys, this exporter and these nonces. Every field has a
/// fixed length, so two inputs never concatenate to the same bytes.
pub fn code_of(
    binding: &Binding,
    initiator_nonce: &[u8; NONCE_LEN],
    acceptor_nonce: &[u8; NONCE_LEN],
) -> Code {
    let mut hash = Sha256::new();
    hash.update(b"xcom pairing v1 code");
    hash.update(binding.initiator);
    hash.update(binding.acceptor);
    hash.update(initiator_nonce);
    hash.update(acceptor_nonce);
    hash.update(binding.exporter);
    let digest = hash.finalize();
    let wide = u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]));
    Code((wide % 1_000_000) as u32)
}

fn parse_role(text: &str) -> Result<Role, PairError> {
    text.parse::<Role>()
        .map_err(|_| PairError::Violation(format!("'{text}' is not a role")))
}

/// Phase 1: swap commitments, then nonces, and work out the code. Nothing is
/// trusted yet; the caller shows the code to a person.
pub fn exchange_codes<S: Read + Write>(
    stream: &mut S,
    me: &Me,
    nonce: [u8; NONCE_LEN],
) -> Result<Seen, PairError> {
    exchange_codes_gated(stream, me, nonce, &mut || Ok(()))
}

/// As `exchange_codes`, but `before_reveal` runs once this end holds the
/// other's commitment and has not yet sent its nonce. Once the nonce is out,
/// the other end can work out the code, so this is the point at which an
/// attempt costs a guess; an error from `before_reveal` ends the exchange
/// with nothing revealed.
pub fn exchange_codes_gated<S: Read + Write>(
    stream: &mut S,
    me: &Me,
    nonce: [u8; NONCE_LEN],
    before_reveal: &mut dyn FnMut() -> Result<(), PairError>,
) -> Result<Seen, PairError> {
    let mine = commitment(me.side, me.binding.key_of(me.side), &nonce);
    send(
        stream,
        &Msg::Hello {
            version: PAIR_VERSION,
            role: me.role.label().to_string(),
            name: me.name.to_string(),
            commit: hex(&mine),
        },
    )?;
    let hello = receive(stream)?;
    let Msg::Hello {
        version,
        role,
        name,
        commit,
    } = hello
    else {
        return Err(PairError::Violation("expected hello first".into()));
    };
    if version != PAIR_VERSION {
        return Err(PairError::Version(version));
    }
    let theirs = unhex::<32>(&commit)
        .ok_or_else(|| PairError::Violation("the commitment is not 32 bytes of hex".into()))?;
    if theirs == mine {
        return Err(PairError::Violation("it repeated our commitment".into()));
    }
    let (peer_role, my_role) = resolve_roles(me.role, &role)?;
    check_name(&name).map_err(|_| PairError::BadName(name.clone()))?;

    // Only now, holding the other's commitment, does this end reveal.
    before_reveal()?;
    send(stream, &Msg::Reveal { nonce: hex(&nonce) })?;
    let Msg::Reveal { nonce: revealed } = receive(stream)? else {
        return Err(PairError::Violation("expected a reveal".into()));
    };
    let revealed = unhex::<NONCE_LEN>(&revealed)
        .ok_or_else(|| PairError::Violation("the nonce is not 32 bytes of hex".into()))?;
    let other = me.side.other();
    if commitment(other, me.binding.key_of(other), &revealed) != theirs {
        return Err(PairError::CommitmentMismatch);
    }
    let code = match me.side {
        Side::Initiator => code_of(me.binding, &nonce, &revealed),
        Side::Acceptor => code_of(me.binding, &revealed, &nonce),
    };
    Ok(Seen {
        name,
        peer_role,
        my_role,
        code,
    })
}

/// The roles of both ends: the two must differ. Each end states its own and
/// keeps it; neither is ever handed one by the other.
fn resolve_roles(mine: Role, said: &str) -> Result<(Role, Role), PairError> {
    let theirs = parse_role(said)?;
    match theirs == mine {
        true => Err(PairError::SameRole(mine)),
        false => Ok((theirs, mine)),
    }
}

/// Phase 2: say what the person decided, and learn what the other person
/// decided. A `no` ends it at once. A `yes` waits for the other's answer.
pub fn exchange_decisions<S: Read + Write>(stream: &mut S, accept: bool) -> Result<(), PairError> {
    send(stream, &Msg::Decision { accept })?;
    if !accept {
        return Err(PairError::DeclinedHere);
    }
    match receive(stream)? {
        Msg::Decision { accept: true } => Ok(()),
        Msg::Decision { accept: false } => Err(PairError::DeclinedThere),
        _ => Err(PairError::Violation("expected a decision".into())),
    }
}

fn send<S: Write>(stream: &mut S, msg: &Msg) -> Result<(), PairError> {
    write_message(stream, msg).map_err(PairError::from)
}

fn receive<S: Read>(stream: &mut S) -> Result<Msg, PairError> {
    read_message(stream).map_err(|e| match e.downcast_ref::<std::io::Error>() {
        Some(io) if io.kind() == std::io::ErrorKind::TimedOut => PairError::TimedOut,
        Some(io) if io.kind() == std::io::ErrorKind::UnexpectedEof => {
            PairError::Io("the other machine closed the connection".into())
        }
        Some(io) => PairError::Io(io.to_string()),
        None => PairError::Violation(format!("{e:#}")),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use super::*;
    use crate::device::DeviceKey;

    fn binding() -> Binding {
        let (a, b) = (
            DeviceKey::generate().unwrap(),
            DeviceKey::generate().unwrap(),
        );
        Binding {
            initiator: a.spki_array(),
            acceptor: b.spki_array(),
            exporter: [7; EXPORTER_LEN],
        }
    }

    fn run_both(
        init: &Binding,
        acc: &Binding,
        init_role: Role,
    ) -> (Result<Seen, PairError>, Result<Seen, PairError>) {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        let (init, acc) = (init.clone(), acc.clone());
        let t = std::thread::spawn(move || {
            let me = Me {
                side: Side::Acceptor,
                role: Role::Worker,
                name: "worker",
                binding: &acc,
            };
            exchange_codes(&mut b, &me, fresh_nonce().unwrap())
        });
        let me = Me {
            side: Side::Initiator,
            role: init_role,
            name: "mac",
            binding: &init,
        };
        let first = exchange_codes(&mut a, &me, fresh_nonce().unwrap());
        (first, t.join().unwrap())
    }

    #[test]
    fn both_ends_get_the_same_code_and_the_complementary_roles() {
        let b = binding();
        let (i, a) = run_both(&b, &b, Role::Home);
        let (i, a) = (i.unwrap(), a.unwrap());
        assert_eq!(i.code, a.code);
        assert_eq!((i.my_role, i.peer_role), (Role::Home, Role::Worker));
        assert_eq!((a.my_role, a.peer_role), (Role::Worker, Role::Home));
        assert_eq!((i.name.as_str(), a.name.as_str()), ("worker", "mac"));
    }

    #[test]
    fn two_runs_give_two_codes() {
        let b = binding();
        let codes: std::collections::HashSet<_> = (0..8)
            .map(|_| run_both(&b, &b, Role::Home).0.unwrap().code.digits())
            .collect();
        assert!(codes.len() > 1);
    }

    #[test]
    fn a_different_key_or_exporter_on_one_side_changes_the_code() {
        let b = binding();
        let mut other = b.clone();
        other.exporter = [8; EXPORTER_LEN];
        let (n1, n2) = ([1u8; 32], [2u8; 32]);
        assert_ne!(code_of(&b, &n1, &n2), code_of(&other, &n1, &n2));
        let mut other = b.clone();
        other.acceptor = DeviceKey::generate().unwrap().spki_array();
        assert_ne!(code_of(&b, &n1, &n2), code_of(&other, &n1, &n2));
        assert_ne!(code_of(&b, &n1, &n2), code_of(&b, &n2, &n1));
    }

    #[test]
    fn a_reveal_that_does_not_match_its_commitment_aborts() {
        let b = binding();
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let cheat = b.clone();
        let attacker = std::thread::spawn(move || {
            // Commits to one nonce, reveals another: the move that lets a
            // forger pick its nonce after seeing ours.
            let committed = [3u8; NONCE_LEN];
            let mine = commitment(Side::Acceptor, &cheat.acceptor, &committed);
            let _hello: Msg = read_message(&mut theirs).unwrap();
            write_message(
                &mut theirs,
                &Msg::Hello {
                    version: PAIR_VERSION,
                    role: "worker".into(),
                    name: "worker".into(),
                    commit: hex(&mine),
                },
            )
            .unwrap();
            let _reveal: Msg = read_message(&mut theirs).unwrap();
            write_message(
                &mut theirs,
                &Msg::Reveal {
                    nonce: hex(&[4u8; NONCE_LEN]),
                },
            )
            .unwrap();
        });
        let me = Me {
            side: Side::Initiator,
            role: Role::Home,
            name: "mac",
            binding: &b,
        };
        let got = exchange_codes(&mut ours, &me, fresh_nonce().unwrap());
        attacker.join().unwrap();
        assert_eq!(got, Err(PairError::CommitmentMismatch));
    }

    #[test]
    fn nobody_reveals_before_it_holds_the_other_commitment() {
        let b = binding();
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let me = Me {
                side: Side::Initiator,
                role: Role::Home,
                name: "mac",
                binding: &b,
            };
            exchange_codes(&mut ours, &me, [9; NONCE_LEN])
        });
        // Read what the machine sends before it has heard from us.
        let first: Msg = read_message(&mut theirs).unwrap();
        assert!(matches!(first, Msg::Hello { .. }), "{first:?}");
        theirs
            .set_read_timeout(Some(std::time::Duration::from_millis(300)))
            .unwrap();
        let second: anyhow::Result<Msg> = read_message(&mut theirs);
        assert!(second.is_err(), "it revealed unprompted: {second:?}");
        drop(theirs);
        assert!(t.join().unwrap().is_err());
    }

    #[test]
    fn a_reflected_commitment_is_refused() {
        let b = binding();
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let hello: Msg = read_message(&mut theirs).unwrap();
            write_message(&mut theirs, &hello).unwrap();
        });
        let me = Me {
            side: Side::Initiator,
            role: Role::Home,
            name: "mac",
            binding: &b,
        };
        let got = exchange_codes(&mut ours, &me, fresh_nonce().unwrap());
        t.join().unwrap();
        assert!(matches!(got, Err(PairError::Violation(_))), "{got:?}");
    }

    #[test]
    fn two_machines_of_one_role_are_refused_with_the_fix() {
        let b = binding();
        let (i, a) = run_both(&b, &b, Role::Worker);
        for got in [i, a] {
            let err = got.unwrap_err();
            assert_eq!(err, PairError::SameRole(Role::Worker));
            assert!(err.to_string().contains("--as home"), "{err}");
        }
    }

    #[test]
    fn a_decision_needs_both_yes_and_a_no_ends_it_at_once() {
        let run = |here: bool, there: bool| {
            let (mut a, mut b) = UnixStream::pair().unwrap();
            let t = std::thread::spawn(move || exchange_decisions(&mut b, there));
            let ours = exchange_decisions(&mut a, here);
            (ours, t.join().unwrap())
        };
        assert_eq!(run(true, true), (Ok(()), Ok(())));
        assert_eq!(run(true, false).0, Err(PairError::DeclinedThere));
        assert_eq!(run(false, true).0, Err(PairError::DeclinedHere));
    }

    #[test]
    fn a_code_shows_in_two_groups_of_three() {
        assert_eq!(Code(482_913).to_string(), "482 913");
        assert_eq!(Code(7).to_string(), "000 007");
        assert_eq!(Code(7).digits(), "000007");
    }

    /// The attack the commitments exist to stop. A code that is only a hash of
    /// the two keys can be made to agree on both sides by choosing the
    /// forger's two keys: one for each honest side, with equal codes. Each new
    /// key on a side is a draw from 10^6 codes, so a collision between the
    /// sides comes after about 1000 keys each.
    #[test]
    fn without_commitments_a_forger_finds_agreeing_codes_with_few_keys() {
        use std::collections::HashMap;
        let naive = |first: &[u8], second: &[u8]| {
            let digest = Sha256::digest([first, second].concat());
            u64::from_be_bytes(digest[..8].try_into().unwrap()) % 1_000_000
        };
        let (alice, bob) = (
            DeviceKey::generate().unwrap(),
            DeviceKey::generate().unwrap(),
        );
        let (mut toward_alice, mut toward_bob) = (HashMap::new(), HashMap::new());
        let started = std::time::Instant::now();
        let mut keys_each = 0;
        let forged = loop {
            keys_each += 1;
            let (a, b) = (
                DeviceKey::generate().unwrap(),
                DeviceKey::generate().unwrap(),
            );
            let (to_a, to_b) = (naive(alice.spki(), a.spki()), naive(b.spki(), bob.spki()));
            toward_alice.insert(to_a, a);
            toward_bob.insert(to_b, b);
            if toward_bob.contains_key(&to_a) || toward_alice.contains_key(&to_b) {
                break true;
            }
            if keys_each >= 20_000 {
                break false;
            }
        };
        eprintln!(
            "forged agreeing codes after {keys_each} keys for each side in {:?}",
            started.elapsed()
        );
        assert!(forged, "20000 keys each should be far more than enough");
    }
}
