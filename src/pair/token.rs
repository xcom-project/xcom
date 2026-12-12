//! The join token: a 128-bit secret, the proof that a joining machine holds
//! it, and the line that carries it to that machine.
//!
//! The proof is `HMAC-SHA256(secret, label || initiator key || acceptor key ||
//! TLS exporter)`. The keys and the exporter belong to one TLS session, so a
//! proof that is relayed, replayed on another session, or made for a session
//! with a different key does not verify there.

use std::fmt;
use std::time::Duration;

use anyhow::{bail, Result};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};

use super::proto::{hex, unhex, Binding};
use crate::device::DeviceId;

pub const SECRET_LEN: usize = 16;
pub const PROOF_LEN: usize = 32;

/// How long a token lives unless `--for` says otherwise.
pub const DEFAULT_LIFE: Duration = Duration::from_secs(10 * 60);

/// The longest a token may live. A longer life is a longer time for anyone
/// who read the join line to use it.
pub const MAX_LIFE: Duration = Duration::from_secs(60 * 60);

/// Wrong proofs a token allows before its listener closes.
pub const MAX_FAILURES: usize = 3;

const PROOF_LABEL: &[u8] = b"xcom join v1 proof";

/// The secret of a join token. It is never written to disk and its `Debug`
/// form shows nothing.
#[derive(Clone)]
pub struct Secret([u8; SECRET_LEN]);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    pub fn fresh() -> Result<Self> {
        let mut bytes = [0u8; SECRET_LEN];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("the system cannot make random bytes"))?;
        Ok(Secret(bytes))
    }

    /// Reads the 32 hex digits of a secret, in either case.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim().to_ascii_lowercase();
        match unhex::<SECRET_LEN>(&text) {
            Some(bytes) => Ok(Secret(bytes)),
            None => bail!(
                "the secret is {SECRET_LEN} bytes as {} hex digits; this is not. Copy the whole \
                 line that `xcom pair --token` printed",
                SECRET_LEN * 2
            ),
        }
    }

    /// The text that goes into the join line. Call it where the secret is
    /// meant to be shown.
    pub fn reveal(&self) -> String {
        hex(&self.0)
    }

    fn key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.0)
    }

    /// The proof that the holder of this secret is the initiator on the
    /// session `binding` describes.
    pub fn prove(&self, binding: &Binding) -> [u8; PROOF_LEN] {
        let tag = hmac::sign(&self.key(), &message(binding));
        let mut proof = [0u8; PROOF_LEN];
        proof.copy_from_slice(tag.as_ref());
        proof
    }

    /// Whether `proof` is this secret's proof for `binding`. The comparison
    /// takes the same time wherever the two differ.
    pub fn accepts(&self, binding: &Binding, proof: &[u8; PROOF_LEN]) -> bool {
        hmac::verify(&self.key(), &message(binding), proof).is_ok()
    }
}

fn message(binding: &Binding) -> Vec<u8> {
    let mut message = PROOF_LABEL.to_vec();
    message.extend_from_slice(&binding.initiator);
    message.extend_from_slice(&binding.acceptor);
    message.extend_from_slice(&binding.exporter);
    message
}

/// The line a person runs on the machine that is to join. The secret goes in
/// on stdin through a shell builtin, so it is in no process's argument list,
/// where `ps` shows it to every user of the machine.
pub fn join_line(address: &str, home: &DeviceId, secret: &Secret) -> String {
    format!(
        "printf '%s\\n' {} | xcom join {address} {home} -",
        secret.reveal()
    )
}

/// `10m`, `90s`, `2h`, or a bare number of seconds, for `--for`.
pub fn parse_life(text: &str) -> Result<Duration> {
    let text = text.trim();
    let (digits, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let count: u64 = digits
        .parse()
        .map_err(|_| anyhow::anyhow!("'{text}' is not a time such as 90s, 10m or 1h"))?;
    let seconds = match unit {
        "s" => count,
        "m" => count.saturating_mul(60),
        "h" => count.saturating_mul(3600),
        _ => bail!("'{text}' is not a time such as 90s, 10m or 1h"),
    };
    let life = Duration::from_secs(seconds);
    if life.is_zero() || life > MAX_LIFE {
        bail!(
            "a token lives from 1 s to {} min; '{text}' is outside that",
            MAX_LIFE.as_secs() / 60
        );
    }
    Ok(life)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pair::proto::EXPORTER_LEN;

    fn binding(exporter: u8) -> Binding {
        Binding {
            initiator: [1; crate::device::SPKI_LEN],
            acceptor: [2; crate::device::SPKI_LEN],
            exporter: [exporter; EXPORTER_LEN],
        }
    }

    #[test]
    fn a_secret_is_128_bits_and_reads_back_in_any_case() {
        let secret = Secret::fresh().unwrap();
        let text = secret.reveal();
        assert_eq!(text.len(), 32);
        let again = Secret::parse(&text.to_ascii_uppercase()).unwrap();
        assert_eq!(again.reveal(), text);
        assert!(Secret::parse("abc").is_err());
        assert!(Secret::parse(&"zz".repeat(16)).is_err());
        assert_eq!(format!("{secret:?}"), "Secret(..)");
    }

    #[test]
    fn a_proof_holds_for_one_session_and_one_secret_only() {
        let (secret, other) = (Secret::fresh().unwrap(), Secret::fresh().unwrap());
        let proof = secret.prove(&binding(7));
        assert!(secret.accepts(&binding(7), &proof));
        assert!(!secret.accepts(&binding(8), &proof), "another exporter");
        let mut swapped = binding(7);
        swapped.initiator = [9; crate::device::SPKI_LEN];
        assert!(!secret.accepts(&swapped, &proof), "another initiator key");
        let mut swapped = binding(7);
        swapped.acceptor = [9; crate::device::SPKI_LEN];
        assert!(!secret.accepts(&swapped, &proof), "another acceptor key");
        assert!(!other.accepts(&binding(7), &proof), "another secret");
    }

    #[test]
    fn the_join_line_feeds_the_secret_on_stdin_and_keeps_it_off_the_joining_command() {
        let secret = Secret::fresh().unwrap();
        let home = crate::device::DeviceKey::generate().unwrap().id();
        let line = join_line("192.0.2.5:7620", &home, &secret);
        let (feed, command) = line
            .split_once(" | ")
            .unwrap_or_else(|| panic!("the secret is not fed on stdin: {line}"));
        assert!(feed.contains(&secret.reveal()), "{line}");
        assert_eq!(command, format!("xcom join 192.0.2.5:7620 {home} -"));
    }

    #[test]
    fn a_life_reads_in_seconds_minutes_and_hours_and_is_bounded() {
        assert_eq!(parse_life("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_life("10m").unwrap(), DEFAULT_LIFE);
        assert_eq!(parse_life("1h").unwrap(), MAX_LIFE);
        assert_eq!(parse_life("45").unwrap(), Duration::from_secs(45));
        for bad in ["", "0s", "2h", "10x", "m", "-5m"] {
            assert!(parse_life(bad).is_err(), "{bad}");
        }
    }
}
