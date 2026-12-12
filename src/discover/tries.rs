//! Trying the addresses of one discovered worker.
//!
//! A discovered worker comes as many candidates: its remembered address, the
//! addresses its owner declared, and one for each address of each mDNS
//! record. The records may be forged: a device ID is public, and anyone
//! on the LAN can announce a record that carries it. The pinned key decides
//! which candidate is the worker, so every candidate gets a real handshake.
//! Three limits keep a flood of forged records from costing a run more than a
//! bounded time, and none of them depends on where the real address sorts:
//!
//! - candidates are tried `AT_ONCE` at a time, in the order the search gave
//!   (the last good address first, then the declared ones, then round-robin
//!   over the records);
//! - each try gets `SETUP` for the connection and the handshake, so a forged
//!   address that accepts and stays silent costs that and no more;
//! - the whole worker gets `BUDGET`, and the first candidate that passes ends
//!   it at once: tries still running are left to finish on their own.

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::seen::{self, Spot};
use super::source::Candidate;
use super::{
    nearest_for, one_line, tls_precheck_for, tls_probe_within, Refusal, Route, State, Verdict,
};
use crate::tls::TlsEndpoint;

/// Candidates of one worker tried at the same time.
pub const AT_ONCE: usize = 16;

/// The time for one candidate's connection and handshake.
pub const SETUP: Duration = Duration::from_secs(3);

/// The time for all the candidates of one worker.
pub const BUDGET: Duration = Duration::from_secs(8);

/// The most candidates one worker can have tried: `AT_ONCE` at a time, in as
/// many rounds of `SETUP` as fit in `BUDGET`, rounded up. More are never
/// reached, so more are not kept.
pub const MOST_TRIES: usize = AT_ONCE * BUDGET.as_secs().div_ceil(SETUP.as_secs()) as usize;

/// What one try needs: home's architecture and the connect-time limit.
#[derive(Clone)]
pub struct Probe {
    pub arch: &'static str,
    pub limit_micros: u64,
}

impl Probe {
    /// Judges one candidate with a real, pinned handshake. It reads no cache
    /// and writes none: the cache is keyed by name, and one forged address
    /// must not be able to fail, or pass, the real worker for as long as it
    /// is kept.
    pub fn verdict(&self, candidate: &Candidate) -> Verdict {
        let mut verdict = Verdict::of(candidate);
        if let Err((state, reason)) = self.examine(candidate, &mut verdict) {
            verdict.state = state;
            verdict.reason = reason;
        }
        verdict.reason = one_line(&verdict.reason);
        verdict
    }

    fn examine(&self, candidate: &Candidate, verdict: &mut Verdict) -> Result<(), Refusal> {
        let id = tls_precheck_for(self.arch, candidate)?;
        let port = candidate.tls().unwrap_or_default();
        let nearest = nearest_for(self.limit_micros, candidate, port)?;
        verdict.address = Some(nearest.address.clone());
        verdict.connect_us = nearest.micros;
        let endpoint = TlsEndpoint {
            host: nearest.address,
            port,
            pin: Some(id),
        };
        verdict.route = Some(Route::Tls(endpoint.clone()));
        tls_probe_within(&endpoint, SETUP).map_err(|reason| (State::DoctorFailed, reason))?;
        verdict.reason = format!("over TLS as device {}", id.short());
        Ok(())
    }
}

/// The verdict for a worker whose candidates are `candidates`, in the order
/// to try them. The first that passes is the worker. If none does, the verdict
/// is the first failure's, and says how many were tried.
pub fn try_worker(probe: &Probe, candidates: Vec<Candidate>) -> Verdict {
    let total = candidates.len();
    let queue = Arc::new(Mutex::new(
        candidates
            .iter()
            .cloned()
            .enumerate()
            .collect::<VecDeque<_>>(),
    ));
    let (tx, answers) = mpsc::channel::<(usize, Verdict)>();
    for _ in 0..AT_ONCE.min(total) {
        let (queue, tx, probe) = (Arc::clone(&queue), tx.clone(), probe.clone());
        std::thread::spawn(move || {
            while let Some((at, candidate)) = next(&queue) {
                if tx.send((at, probe.verdict(&candidate))).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let mut failures: Vec<(usize, Verdict)> = Vec::new();
    let end = Instant::now() + BUDGET;
    let gave_up = loop {
        let left = end.saturating_duration_since(Instant::now());
        match answers.recv_timeout(left) {
            Ok((at, verdict)) if verdict.state == State::Admitted => {
                drain(&queue);
                note_good_address(&candidates[at], &verdict);
                return verdict;
            }
            Ok(failed) => failures.push(failed),
            Err(mpsc::RecvTimeoutError::Timeout) => break true,
            Err(mpsc::RecvTimeoutError::Disconnected) => break false,
        }
    };
    drain(&queue);
    failure_verdict(&candidates, failures, gave_up)
}

fn next(queue: &Mutex<VecDeque<(usize, Candidate)>>) -> Option<(usize, Candidate)> {
    queue.lock().ok()?.pop_front()
}

/// Stops the pool from starting more tries.
fn drain(queue: &Mutex<VecDeque<(usize, Candidate)>>) {
    if let Ok(mut waiting) = queue.lock() {
        waiting.clear();
    }
}

/// Notes the address that passed the pinned handshake, to be tried first
/// next time. Only a handshake the pinned key signed gets here.
fn note_good_address(candidate: &Candidate, verdict: &Verdict) {
    let spot = verdict.address.clone().zip(candidate.tls());
    let id = candidate.device_id.as_deref().and_then(|t| t.parse().ok());
    if let (Some((address, port)), Some(id), Ok(path)) = (spot, id, seen::path()) {
        let _ = seen::remember(&path, &id, Spot { address, port });
    }
}

fn failure_verdict(
    candidates: &[Candidate],
    mut failures: Vec<(usize, Verdict)>,
    gave_up: bool,
) -> Verdict {
    failures.sort_by_key(|(at, _)| *at);
    let total = candidates.len();
    let mut verdict = match failures.first() {
        Some((_, first)) => first.clone(),
        None => {
            let mut none = Verdict::of(&candidates[0]);
            none.state = State::NoReach;
            none.reason = "no address answered".to_string();
            none
        }
    };
    let answered = failures.len();
    verdict.reason = match (gave_up, total) {
        (_, 1) => verdict.reason,
        (true, _) => format!(
            "{} (gave up after {} s: {answered} of {total} addresses answered)",
            verdict.reason,
            BUDGET.as_secs()
        ),
        (false, _) => format!(
            "{} (and {} other addresses failed)",
            verdict.reason,
            total - 1
        ),
    };
    verdict
}
