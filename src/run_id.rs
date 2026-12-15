//! The shape of a run id, which every platform checks: `xcom mcp` refuses a
//! malformed one off Linux too. `live::rundir` makes the ids.

/// Hex digits after the dash of an id made today.
const TAIL_DIGITS: usize = 32;

/// Hex digits after the dash of an id made before ids carried 128 bits. They
/// stay readable by `xcom top`; a server that hands ids to other programs
/// takes only the long form (`is_unguessable_id`).
const LEGACY_TAIL_DIGITS: usize = 4;

/// An id of today's form or of the old one.
pub fn is_run_id(text: &str) -> bool {
    matches!(tail_of(text), Some(tail) if [TAIL_DIGITS, LEGACY_TAIL_DIGITS].contains(&tail.len()))
}

/// An id with 128 random bits: the only kind a program outside xcom is given.
pub fn is_unguessable_id(text: &str) -> bool {
    matches!(tail_of(text), Some(tail) if tail.len() == TAIL_DIGITS)
}

/// The hex tail of `text` when its first 16 bytes are `YYYYMMDDTHHMMSS-` and
/// the tail is lower-case hex.
fn tail_of(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let stamp_ok = bytes.len() > 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-';
    let tail = text.get(16..).filter(|_| stamp_ok)?;
    let hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
    tail.bytes().all(|b| hex(&b)).then_some(tail)
}
