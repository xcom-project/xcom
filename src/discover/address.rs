//! Address choice: the TCP connect time to a worker's ssh port, per address.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

/// A worker above this is not used: about 21 home round trips per compile
/// cost about 75 ms at a laptop's 3.5 ms, and placement carries no
/// per-worker fixed cost yet (design, "Address").
pub const LIMIT_MICROS: u64 = 1_000;

/// Overrides the limit, in microseconds. A test hook: loopback cannot be
/// made slow without privilege.
pub const LIMIT_ENV: &str = "XCOM_MAX_CONNECT_US";

/// Connects per address; the lowest time is kept, because a connect only
/// ever takes longer than the path does.
const ATTEMPTS: usize = 3;

/// Above the limit by far; a slower answer need not be timed exactly.
const GIVE_UP: Duration = Duration::from_millis(250);

/// Pauses before each extra round when the first round is over the limit.
/// Only a far reading pays these; near and silent workers finish in one round.
const RETRY_PAUSES: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(250)];

// Candidates with many dropping addresses must release their admission slots.
const MEASUREMENT_BUDGET: Duration = crate::tls::SETUP_TIMEOUT;

// The system resolver cannot be interrupted. Bound the lookups left running
// after their callers reach the deadline.
static RESOLVER_SLOTS: [Mutex<()>; 16] = [const { Mutex::new(()) }; 16];

#[derive(Debug, Clone, PartialEq)]
pub struct Timing {
    pub address: String,
    /// The lowest of the connects, or none when one failed.
    pub micros: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Near(Timing),
    /// The best address is over the limit.
    Far(Timing),
    /// No address accepted a connection.
    Silent,
}

pub fn limit_from_env() -> u64 {
    std::env::var(LIMIT_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(LIMIT_MICROS)
}

/// The lowest time; the first address wins a tie.
pub fn choose(timings: &[Timing], limit_micros: u64) -> Choice {
    let best = timings
        .iter()
        .filter(|t| t.micros.is_some())
        .min_by_key(|t| t.micros);
    match best {
        None => Choice::Silent,
        Some(t) if t.micros.is_some_and(|m| m > limit_micros) => Choice::Far(t.clone()),
        Some(t) => Choice::Near(t.clone()),
    }
}

/// Measures a round and, when its best address is over `limit_micros`,
/// measures again after each pause in `RETRY_PAUSES`. Judges on the best
/// reading across all rounds. Every round and pause shares one deadline.
pub fn choose_with_retries(
    limit_micros: u64,
    measure_round: impl FnMut(Instant) -> Vec<Timing>,
    pause: impl FnMut(Duration),
) -> Choice {
    choose_until(
        limit_micros,
        Instant::now() + MEASUREMENT_BUDGET,
        measure_round,
        pause,
    )
}

fn choose_until(
    limit_micros: u64,
    deadline: Instant,
    mut measure_round: impl FnMut(Instant) -> Vec<Timing>,
    mut pause: impl FnMut(Duration),
) -> Choice {
    let mut best = match choose(&measure_round(deadline), limit_micros) {
        Choice::Far(timing) => timing,
        other => return other,
    };
    for delay in RETRY_PAUSES {
        if deadline.saturating_duration_since(Instant::now()) <= delay {
            break;
        }
        pause(delay);
        if Instant::now() >= deadline {
            break;
        }
        match choose(&measure_round(deadline), limit_micros) {
            Choice::Near(timing) => return Choice::Near(timing),
            Choice::Far(timing) if timing.micros < best.micros => best = timing,
            Choice::Far(_) | Choice::Silent => {}
        }
    }
    Choice::Far(best)
}

pub fn measure(addresses: &[String], port: u16, deadline: Instant) -> Vec<Timing> {
    addresses
        .iter()
        .take_while(|_| Instant::now() < deadline)
        .map(|address| Timing {
            address: address.clone(),
            micros: connect_micros(address, port, deadline),
        })
        .collect()
}

/// The time to the first address `address` resolves to that answers, in the
/// order the TLS dial tries them (`tls::connect_tcp`). A name can resolve to
/// an IPv6 address first and a worker listen on IPv4 only, as `localhost`
/// and a Tailscale MagicDNS name do; timing only the first would call a
/// worker the dial reaches silent.
fn connect_micros(address: &str, port: u16, deadline: Instant) -> Option<u64> {
    if let Ok(ip) = address.parse() {
        return first_answer([SocketAddr::new(ip, port)], deadline);
    }
    let targets = resolve_until(address, port, deadline)?;
    first_answer(targets, deadline)
}

fn resolve_until(address: &str, port: u16, deadline: Instant) -> Option<Vec<SocketAddr>> {
    let host = address.to_owned();
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let Some(_slot) = RESOLVER_SLOTS.iter().find_map(|slot| slot.try_lock().ok()) else {
                return;
            };
            if Instant::now() >= deadline {
                return;
            }
            if let Ok(targets) = (host.as_str(), port).to_socket_addrs() {
                let _ = send.send(targets.collect());
            }
        })
        .ok()?;
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

fn first_answer(targets: impl IntoIterator<Item = SocketAddr>, deadline: Instant) -> Option<u64> {
    first_answer_with(targets, deadline, |target, timeout| {
        TcpStream::connect_timeout(target, timeout).map(drop)
    })
}

fn first_answer_with(
    targets: impl IntoIterator<Item = SocketAddr>,
    deadline: Instant,
    mut connect: impl FnMut(&SocketAddr, Duration) -> io::Result<()>,
) -> Option<u64> {
    targets
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .find_map(|target| fastest_connect(&target, deadline, &mut connect))
}

/// The lowest of `ATTEMPTS` connects, or none when one fails.
fn fastest_connect(
    target: &SocketAddr,
    deadline: Instant,
    connect: &mut impl FnMut(&SocketAddr, Duration) -> io::Result<()>,
) -> Option<u64> {
    let mut best: Option<u64> = None;
    for _ in 0..ATTEMPTS {
        let started = Instant::now();
        let timeout = deadline.saturating_duration_since(started).min(GIVE_UP);
        if timeout.is_zero() {
            return None;
        }
        connect(target, timeout).ok()?;
        let finished = Instant::now();
        if finished >= deadline {
            return None;
        }
        let micros = u64::try_from((finished - started).as_micros()).unwrap_or(u64::MAX);
        best = Some(best.map_or(micros, |b| b.min(micros)));
    }
    best
}

/// `3.5 ms`, or `45 µs` below a millisecond, for people.
pub fn show(micros: u64) -> String {
    match micros {
        m if m < 1000 => format!("{m} µs"),
        m => format!("{:.1} ms", m as f64 / 1000.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(address: &str, micros: Option<u64>) -> Timing {
        Timing {
            address: address.into(),
            micros,
        }
    }

    #[test]
    fn the_lowest_time_wins_and_the_first_wins_a_tie() {
        let timings = [
            t("lan", Some(400)),
            t("tailnet", Some(250)),
            t("b", Some(250)),
        ];
        assert_eq!(
            choose(&timings, 1000),
            Choice::Near(t("tailnet", Some(250)))
        );
    }

    #[test]
    fn an_address_that_did_not_answer_is_passed_over() {
        let timings = [t("dead", None), t("live", Some(900))];
        assert_eq!(choose(&timings, 1000), Choice::Near(t("live", Some(900))));
    }

    #[test]
    fn a_best_time_over_the_limit_is_too_far() {
        let timings = [t("a", Some(3500)), t("b", Some(4100))];
        assert_eq!(choose(&timings, 1000), Choice::Far(t("a", Some(3500))));
        assert_eq!(choose(&timings, 3500), Choice::Near(t("a", Some(3500))));
    }

    #[test]
    fn no_answer_anywhere_is_silent() {
        assert_eq!(choose(&[t("a", None)], 1000), Choice::Silent);
        assert_eq!(choose(&[], 1000), Choice::Silent);
    }

    #[test]
    fn a_listening_port_gets_a_time_and_a_closed_one_does_not() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let deadline = Instant::now() + crate::tls::SETUP_TIMEOUT;
        assert!(connect_micros("127.0.0.1", port, deadline).is_some());
        drop(listener);
        assert!(connect_micros("127.0.0.1", port, deadline).is_none());
    }

    #[test]
    fn a_name_whose_first_address_is_closed_is_timed_at_the_next_that_answers() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_at = closed.local_addr().unwrap();
        drop(closed);
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open_at = open.local_addr().unwrap();
        let deadline = Instant::now() + crate::tls::SETUP_TIMEOUT;
        assert!(first_answer([closed_at, open_at], deadline).is_some());
        assert!(first_answer([closed_at], deadline).is_none());
    }

    #[test]
    fn microseconds_show_as_milliseconds() {
        assert_eq!(show(3500), "3.5 ms");
        assert_eq!(show(45), "45 µs");
    }

    #[test]
    fn choosing_addresses_stops_within_one_measurement_budget() {
        let budget = Duration::from_millis(200);
        let started = Instant::now();
        let targets = (1..=5).map(|last| SocketAddr::from(([127, 0, 0, last], 7620)));
        let mut attempts = 0;
        let result = choose_until(
            1000,
            started + budget,
            |deadline| {
                let micros = first_answer_with(targets.clone(), deadline, |_, timeout| {
                    attempts += 1;
                    assert!(timeout <= budget);
                    std::thread::sleep(timeout);
                    Err(io::ErrorKind::TimedOut.into())
                });
                vec![t("blackholes", micros)]
            },
            std::thread::sleep,
        );

        assert_eq!(result, Choice::Silent);
        assert_eq!(attempts, 1);
        assert!(started.elapsed() < budget + Duration::from_millis(400));
    }

    #[test]
    fn choosing_addresses_skips_a_retry_pause_that_cannot_fit() {
        let result = choose_until(
            1000,
            Instant::now() + RETRY_PAUSES[0] / 2,
            |_| vec![t("far", Some(4000))],
            |_| panic!("the retry pause would spend the remaining budget"),
        );
        assert_eq!(result, Choice::Far(t("far", Some(4000))));
    }

    #[test]
    fn choose_with_retries_keeps_the_lowest_far_reading_and_skips_retries_when_near() {
        let mut near_pauses = Vec::new();
        let mut near_calls = 0;
        let near = choose_with_retries(
            1000,
            |_| {
                near_calls += 1;
                vec![t("a", Some(400))]
            },
            |d| near_pauses.push(d),
        );
        assert_eq!(near, Choice::Near(t("a", Some(400))));
        assert_eq!(near_calls, 1);
        assert!(near_pauses.is_empty());

        let mut rounds = [
            vec![t("a", Some(2_900))],
            vec![t("a", Some(3_400))],
            vec![t("a", None)],
        ]
        .into_iter();
        let mut far_pauses = Vec::new();
        let far = choose_with_retries(1000, |_| rounds.next().unwrap(), |d| far_pauses.push(d));
        assert_eq!(far, Choice::Far(t("a", Some(2_900))));
        assert_eq!(
            far_pauses,
            vec![Duration::from_millis(100), Duration::from_millis(250)],
        );
    }
}
