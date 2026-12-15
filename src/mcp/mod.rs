//! `xcom mcp`: a stateless Model Context Protocol server over stdio for xcom
//! runs (`docs/mcp.md`). It keeps nothing between requests: every call reads
//! or writes a run directory (`docs/spec/events.md`). Off Linux it serves
//! `machines` and `doctor`, and the run tools say they need Linux.

mod args;
#[cfg(target_os = "linux")]
mod cancel;
mod error;
mod machines;
mod protocol;
#[cfg(target_os = "linux")]
mod reads;
mod schema;
#[cfg(target_os = "linux")]
mod start;
#[cfg(target_os = "linux")]
mod store;
mod tools;

use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::Value;

use error::{RpcError, INVALID_REQUEST, PARSE_ERROR};

/// A longer line is refused: a run id and a few arguments are small.
const MAX_LINE: usize = 1 << 20;

/// Requests answered at once, each on its thread. A client that sends more
/// before the first ends is answered in order instead.
const MAX_IN_FLIGHT: usize = 64;

type Out = Arc<Mutex<io::Stdout>>;

enum Line {
    End,
    Text(String),
    Refused(RpcError),
}

/// Serves requests until standard input ends, then returns 0. Standard
/// output carries protocol messages and nothing else.
pub fn run() -> i32 {
    let out: Out = Arc::new(Mutex::new(io::stdout()));
    let mut input = io::stdin().lock();
    let mut pending: Vec<JoinHandle<()>> = Vec::new();
    loop {
        match read_line(&mut input) {
            Ok(Line::End) => break,
            Ok(Line::Text(text)) => dispatch(text, &out, &mut pending),
            Ok(Line::Refused(error)) => send(&out, &protocol::failure(Value::Null, &error)),
            Err(e) => {
                eprintln!("xcom: mcp: cannot read standard input: {e}");
                break;
            }
        }
    }
    for handle in pending {
        let _ = handle.join();
    }
    0
}

fn dispatch(text: String, out: &Out, pending: &mut Vec<JoinHandle<()>>) {
    pending.retain(|handle| !handle.is_finished());
    if pending.len() >= MAX_IN_FLIGHT {
        return answer(&text, out);
    }
    let out = Arc::clone(out);
    pending.push(std::thread::spawn(move || answer(&text, &out)));
}

fn answer(text: &str, out: &Out) {
    if let Some(reply) = protocol::respond(text) {
        send(out, &reply);
    }
}

/// One line, whole, under a lock: two answers never interleave. A client
/// that has gone away ends the server.
fn send(out: &Out, message: &Value) {
    let mut stdout = out.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let written = writeln!(stdout, "{message}").and_then(|()| stdout.flush());
    if written.is_err() {
        std::process::exit(0);
    }
}

fn read_line(input: &mut impl BufRead) -> io::Result<Line> {
    loop {
        let mut bytes = Vec::new();
        let read = input
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            return Ok(Line::End);
        }
        if bytes.last() != Some(&b'\n') && bytes.len() > MAX_LINE {
            skip_rest_of_line(input)?;
            return Ok(Line::Refused(RpcError::new(
                INVALID_REQUEST,
                format!("a message is at most {MAX_LINE} bytes on one line"),
            )));
        }
        match String::from_utf8(bytes) {
            Ok(text) if text.trim().is_empty() => continue,
            Ok(text) => return Ok(Line::Text(text)),
            Err(_) => {
                return Ok(Line::Refused(RpcError::new(
                    PARSE_ERROR,
                    "a message is UTF-8 JSON",
                )))
            }
        }
    }
}

fn skip_rest_of_line(input: &mut impl BufRead) -> io::Result<()> {
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        match chunk.iter().position(|b| *b == b'\n') {
            Some(at) => {
                input.consume(at + 1);
                return Ok(());
            }
            None => {
                let all = chunk.len();
                input.consume(all);
            }
        }
    }
}
