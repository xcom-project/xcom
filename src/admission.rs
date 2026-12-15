//! Who may be in a handshake before it has proved anything. `xcom serve`, a
//! pairing window and a join offer all accept a TCP connection from anyone
//! and cannot tell a stranger from a machine that belongs until the first
//! message, so they share this gate.
//!
//! | Rule | Stops |
//! |---|---|
//! | At most `per_source` connections from one source that are still before their first message or in the handshake. A source is an IPv4 address, an IPv4-mapped IPv6 address as the IPv4 one, and any other IPv6 address as its /64 | One host filling every place, by an IPv6 prefix of addresses or by writing its IPv4 address in two forms |
//! | At most `total` such connections at all | An unbounded count of threads and sockets |
//! | At a limit, the oldest connection that has sent nothing is closed to make room, and the newcomer takes its place. With none idle, the oldest connection that has been in for `stalled_after` without finishing is closed instead | Idle or stalled connections locking out the machine that belongs. An honest handshake takes milliseconds, so one that has taken `stalled_after` is the cheapest to lose after an idle one |
//! | `first_byte` to send a first byte, a separate and shorter wait than the handshake's | A connection that connects and says nothing holding a place for the whole handshake time |
//!
//! A connection younger than `stalled_after` that has sent a first byte is
//! never evicted, so a handshake in progress is not cut by a flood. A peer that
//! sends a byte and stalls holds its place for `stalled_after`, and from then
//! on only until the next arrival at a full gate takes it. An attacker with
//! many sources and a steady stream of new connections can still win most of
//! those arrivals; the gate bounds the damage, it does not remove it.
//!
//! A caller that is about to do what cannot be undone (spend a token, count a
//! guess, start an agent) first calls `Ticket::finish`, which leaves the gate
//! and says whether the gate had already closed the connection. After it
//! returns, a stalled-handshake eviction cannot cut a peer that has proved
//! itself.

use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Accepts from a listener that is not blocking and returns a socket that is.
/// macOS and the BSDs hand the listener's `O_NONBLOCK` to the socket it
/// accepts; Linux does not. A non-blocking socket ignores a read timeout, so
/// the first-byte wait would give up at once on a connection whose hello is
/// still on the wire.
pub fn accept_blocking(listener: &TcpListener) -> std::io::Result<(TcpStream, SocketAddr)> {
    let (tcp, from) = listener.accept()?;
    tcp.set_nonblocking(false)?;
    Ok((tcp, from))
}

/// How long an accept loop waits after an error that does not clear by
/// itself, such as EMFILE: the connection that failed stays queued, so a loop
/// that tries again at once uses a whole core.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

/// What an accept loop does with the errors of `accept`. An error that is
/// about one connection is skipped; any other is logged once for as long as
/// it lasts, and the loop waits before it tries again.
#[derive(Default)]
pub struct AcceptErrors {
    failing: bool,
}

impl AcceptErrors {
    /// Call after an `accept` that did not fail, a wait for a connection
    /// included, so that the next error is logged again.
    pub fn clear(&mut self) {
        self.failing = false;
    }

    pub fn failed(&mut self, e: &std::io::Error, log: &dyn Fn(&str)) {
        if is_about_one_connection(e) {
            return;
        }
        if !std::mem::replace(&mut self.failing, true) {
            log(&format!("accept failed, trying again: {e}"));
        }
        std::thread::sleep(ACCEPT_ERROR_PAUSE);
    }
}

/// A peer that reset before it was accepted fails only its own connection;
/// the next `accept` is not affected, so there is nothing to wait for.
fn is_about_one_connection(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted};
    matches!(e.kind(), ConnectionAborted | ConnectionReset | Interrupted)
}

/// The limits of one gate.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub total: usize,
    pub per_source: usize,
    pub first_byte: Duration,
    /// How long a connection that has sent a byte may take before it can be
    /// evicted to make room.
    pub stalled_after: Duration,
}

/// What counts as one source: an IPv4 address, an IPv4-mapped IPv6 address
/// as that IPv4 address, and any other IPv6 address as its /64, the smallest
/// block a provider hands to one host.
fn source_of(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !(u128::MAX >> 64))),
        v4 => v4,
    }
}

/// One admitted connection. `started` is set when its first byte arrives.
struct Entry {
    id: u64,
    source: IpAddr,
    admitted: Instant,
    started: bool,
    /// A second handle on the socket, so that eviction can close it from
    /// another thread.
    tcp: TcpStream,
}

#[derive(Default)]
struct Table {
    next_id: u64,
    peak: usize,
    /// Oldest first.
    entries: Vec<Entry>,
}

impl Table {
    fn count_from(&self, source: IpAddr) -> usize {
        self.entries.iter().filter(|e| e.source == source).count()
    }

    /// Closes and removes the oldest connection that has sent nothing, or
    /// else the oldest that has been in for `stalled_after` without
    /// finishing, among those `of` selects. Whether there was one.
    fn make_room(&mut self, of: impl Fn(&Entry) -> bool, stalled_after: Duration) -> bool {
        let idle = self.entries.iter().position(|e| !e.started && of(e));
        let stalled = || {
            self.entries
                .iter()
                .position(|e| e.admitted.elapsed() >= stalled_after && of(e))
        };
        let Some(at) = idle.or_else(stalled) else {
            return false;
        };
        let evicted = self.entries.remove(at);
        let _ = evicted.tcp.shutdown(std::net::Shutdown::Both);
        true
    }
}

/// The gate. Clones share one table.
#[derive(Clone)]
pub struct Admission {
    limits: Limits,
    table: Arc<Mutex<Table>>,
}

impl Admission {
    pub fn new(limits: Limits) -> Self {
        Admission {
            limits,
            table: Arc::default(),
        }
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Admits a freshly accepted connection, or says no and leaves the
    /// caller to close it unread. The limits are checked and the place is
    /// taken in one critical section, so a burst cannot pass them.
    pub fn admit(&self, tcp: &TcpStream) -> Option<Ticket> {
        let source = tcp.peer_addr().ok()?.ip();
        self.admit_from(source, tcp)
    }

    /// As `admit`, for a connection that came from `source`.
    fn admit_from(&self, source: IpAddr, tcp: &TcpStream) -> Option<Ticket> {
        let source = source_of(source);
        let handle = tcp.try_clone().ok()?;
        let stalled_after = self.limits.stalled_after;
        let mut table = self.table();
        if table.count_from(source) >= self.limits.per_source
            && !table.make_room(|e| e.source == source, stalled_after)
        {
            return None;
        }
        if table.entries.len() >= self.limits.total && !table.make_room(|_| true, stalled_after) {
            return None;
        }
        let id = table.next_id;
        table.next_id += 1;
        table.entries.push(Entry {
            id,
            source,
            admitted: Instant::now(),
            started: false,
            tcp: handle,
        });
        table.peak = table.peak.max(table.entries.len());
        Some(Ticket {
            id,
            first_byte: self.limits.first_byte,
            table: Arc::clone(&self.table),
        })
    }

    /// Connections admitted and not yet finished.
    pub fn active(&self) -> usize {
        self.table().entries.len()
    }

    /// The most connections that were admitted at once.
    pub fn peak(&self) -> usize {
        self.table().peak
    }
}

/// The gate closed the connection to make room for another one.
#[derive(Debug, PartialEq, Eq)]
pub struct Evicted;

impl std::fmt::Display for Evicted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the connection was closed to make room for another one")
    }
}

impl std::error::Error for Evicted {}

/// A place in the gate. It frees when dropped, on every path, a panic
/// included.
pub struct Ticket {
    id: u64,
    first_byte: Duration,
    table: Arc<Mutex<Table>>,
}

impl Ticket {
    /// Waits for the peer's first byte, for `first_byte` or for `within` if
    /// that is shorter, without consuming it. True once it has come, which
    /// also makes this connection a handshake that eviction leaves alone.
    /// False if the peer closed, the wait ran out, or the connection was
    /// evicted to make room: the caller closes it.
    pub fn wait_for_first_byte(&self, tcp: &TcpStream, within: Duration) -> bool {
        let wait = self.first_byte.min(within).max(Duration::from_millis(1));
        if tcp.set_read_timeout(Some(wait)).is_err() {
            return false;
        }
        let mut byte = [0u8; 1];
        match tcp.peek(&mut byte) {
            Ok(1) => self.mark_started(),
            _ => false,
        }
    }

    /// Leaves the gate for good: the handshake is over and the caller is about
    /// to do something that cannot be undone. Once this returns `Ok`, no later
    /// arrival can close the connection. `Err` says the gate evicted it first,
    /// so the caller stops without doing it.
    pub fn finish(self) -> Result<(), Evicted> {
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        let at = table
            .entries
            .iter()
            .position(|e| e.id == self.id)
            .ok_or(Evicted)?;
        table.entries.remove(at);
        Ok(())
    }

    /// False if the connection is no longer in the table, so it was evicted
    /// between the byte arriving and now.
    fn mark_started(&self) -> bool {
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        match table.entries.iter_mut().find(|e| e.id == self.id) {
            Some(entry) => {
                entry.started = true;
                true
            }
            None => false,
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut table = self.table.lock().unwrap_or_else(|p| p.into_inner());
        table.entries.retain(|e| e.id != self.id);
    }
}

/// For the tests of the code that holds a ticket.
#[cfg(test)]
pub(crate) mod testing {
    use super::tests::LIMITS;
    use super::*;

    /// A ticket that holds a place no one has asked for.
    pub fn held_ticket() -> Ticket {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let server = listener.accept().unwrap().0;
        gate.admit_from(IpAddr::from([10, 0, 0, 1]), &server)
            .unwrap()
    }

    /// A ticket whose connection the gate has already closed for a newcomer.
    pub fn evicted_ticket() -> Ticket {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(Limits {
            total: 1,
            per_source: 1,
            first_byte: Duration::from_secs(1),
            stalled_after: Duration::from_secs(60),
        });
        let source = IpAddr::from([10, 0, 0, 1]);
        let _first_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let first = listener.accept().unwrap().0;
        let ticket = gate.admit_from(source, &first).unwrap();
        let _second_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let second = listener.accept().unwrap().0;
        let _newcomer = gate.admit_from(source, &second).unwrap();
        ticket
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};

    use super::*;

    pub(super) const LIMITS: Limits = Limits {
        total: 4,
        per_source: 2,
        first_byte: Duration::from_millis(300),
        stalled_after: Duration::from_secs(60),
    };

    /// A connected pair on loopback: the server's end and the client's.
    fn connection(listener: &TcpListener) -> (TcpStream, TcpStream) {
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (server, client)
    }

    fn source(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, last))
    }

    fn closed_by_peer(client: &mut TcpStream) -> bool {
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        matches!(client.read(&mut [0u8; 1]), Ok(0) | Err(_))
    }

    #[test]
    fn a_source_over_its_share_loses_its_oldest_idle_connection_to_the_newcomer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let (a, mut a_client) = connection(&listener);
        let (b, _b_client) = connection(&listener);
        let (c, _c_client) = connection(&listener);
        let first = gate.admit_from(source(1), &a).unwrap();
        let _second = gate.admit_from(source(1), &b).unwrap();
        let _third = gate.admit_from(source(1), &c).unwrap();
        assert!(closed_by_peer(&mut a_client), "the oldest was not closed");
        assert_eq!(gate.active(), 2);
        assert!(
            !first.wait_for_first_byte(&a, Duration::from_millis(50)),
            "an evicted connection must not count as a handshake"
        );
    }

    #[test]
    fn a_source_whose_connections_have_all_sent_a_byte_is_refused_not_evicting() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let mut held = Vec::new();
        for _ in 0..LIMITS.per_source {
            let (server, mut client) = connection(&listener);
            client.write_all(&[0x16]).unwrap();
            let ticket = gate.admit_from(source(1), &server).unwrap();
            assert!(ticket.wait_for_first_byte(&server, Duration::from_secs(1)));
            held.push((server, client, ticket));
        }
        let (extra, _extra_client) = connection(&listener);
        assert!(gate.admit_from(source(1), &extra).is_none());
        assert_eq!(gate.active(), LIMITS.per_source);
    }

    #[test]
    fn a_full_gate_evicts_the_oldest_idle_connection_of_any_source() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let mut held = Vec::new();
        for n in 0..LIMITS.total {
            let (server, client) = connection(&listener);
            let ticket = gate.admit_from(source(n as u8), &server).unwrap();
            held.push((server, client, ticket));
        }
        let (newcomer, _client) = connection(&listener);
        let _ticket = gate.admit_from(source(99), &newcomer).unwrap();
        assert!(closed_by_peer(&mut held[0].1), "the oldest was not closed");
        assert_eq!(gate.active(), LIMITS.total);
        assert_eq!(gate.peak(), LIMITS.total);
    }

    #[test]
    fn a_full_gate_of_connections_that_have_all_started_refuses_the_newcomer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let mut held = Vec::new();
        for n in 0..LIMITS.total {
            let (server, mut client) = connection(&listener);
            client.write_all(&[0x16]).unwrap();
            let ticket = gate.admit_from(source(n as u8), &server).unwrap();
            assert!(ticket.wait_for_first_byte(&server, Duration::from_secs(1)));
            held.push((server, client, ticket));
        }
        let (newcomer, _client) = connection(&listener);
        assert!(gate.admit_from(source(99), &newcomer).is_none());
    }

    #[test]
    fn a_connection_that_sends_nothing_fails_the_first_byte_wait_in_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let (server, _client) = connection(&listener);
        let ticket = gate.admit_from(source(1), &server).unwrap();
        let started = Instant::now();
        assert!(!ticket.wait_for_first_byte(&server, Duration::from_secs(10)));
        let waited = started.elapsed();
        assert!(
            waited >= LIMITS.first_byte && waited < Duration::from_secs(2),
            "{waited:?}"
        );
    }

    #[test]
    fn the_wait_is_cut_to_what_the_caller_allows_and_the_byte_is_left_unread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(Limits {
            first_byte: Duration::from_secs(10),
            ..LIMITS
        });
        let (server, _client) = connection(&listener);
        let ticket = gate.admit_from(source(1), &server).unwrap();
        let started = Instant::now();
        assert!(!ticket.wait_for_first_byte(&server, Duration::from_millis(100)));
        assert!(started.elapsed() < Duration::from_secs(2));

        let (server, mut client) = connection(&listener);
        let ticket = gate.admit_from(source(1), &server).unwrap();
        client.write_all(b"hi").unwrap();
        assert!(ticket.wait_for_first_byte(&server, Duration::from_secs(5)));
        let mut both = [0u8; 2];
        let mut reader = &server;
        reader.read_exact(&mut both).unwrap();
        assert_eq!(&both, b"hi", "the first byte was consumed by the wait");
    }

    /// Admits three idle connections from `sources` in turn, against a
    /// share of two for each source, and says how many places are held: two
    /// if the three sources count as one.
    fn held_after_three_idle_connections_from(sources: [IpAddr; 3]) -> usize {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let mut held = Vec::new();
        for source in sources {
            let (server, client) = connection(&listener);
            let ticket = gate.admit_from(source, &server).unwrap();
            held.push((server, client, ticket));
        }
        gate.active()
    }

    #[test]
    fn an_ipv4_mapped_ipv6_address_counts_as_the_ipv4_address() {
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        let plain = source(1);
        assert_eq!(
            held_after_three_idle_connections_from([mapped, plain, mapped]),
            LIMITS.per_source
        );
    }

    #[test]
    fn addresses_in_one_ipv6_64_count_as_one_source() {
        let same_64 = [
            "2001:db8:1:2::1",
            "2001:db8:1:2:ffff:ffff:ffff:ffff",
            "2001:db8:1:2:8000::5",
        ]
        .map(|a| a.parse::<IpAddr>().unwrap());
        assert_eq!(
            held_after_three_idle_connections_from(same_64),
            LIMITS.per_source
        );
    }

    #[test]
    fn addresses_in_different_ipv6_64s_count_as_different_sources() {
        let different = ["2001:db8:1:2::1", "2001:db8:1:3::1", "2001:db8:1:4::1"]
            .map(|a| a.parse::<IpAddr>().unwrap());
        assert_eq!(held_after_three_idle_connections_from(different), 3);
    }

    /// Fills a gate with connections that sent a byte and stalled, then
    /// admits a newcomer once `wait` has passed.
    fn newcomer_at_a_full_gate_of_stalled_handshakes(wait: Duration) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(Limits {
            stalled_after: Duration::from_millis(300),
            ..LIMITS
        });
        let mut held = Vec::new();
        for n in 0..LIMITS.total {
            let (server, mut client) = connection(&listener);
            client.write_all(&[0x16]).unwrap();
            let ticket = gate.admit_from(source(n as u8), &server).unwrap();
            assert!(ticket.wait_for_first_byte(&server, Duration::from_secs(1)));
            held.push((server, client, ticket));
        }
        std::thread::sleep(wait);
        let (newcomer, _client) = connection(&listener);
        let admitted = gate.admit_from(source(99), &newcomer).is_some();
        if admitted {
            assert!(closed_by_peer(&mut held[0].1), "the oldest was not closed");
        }
        admitted
    }

    #[test]
    fn a_handshake_that_has_stalled_is_evicted_for_a_newcomer_at_a_full_gate() {
        assert!(newcomer_at_a_full_gate_of_stalled_handshakes(
            Duration::from_millis(400)
        ));
    }

    #[test]
    fn a_handshake_still_within_its_time_is_not_evicted() {
        assert!(!newcomer_at_a_full_gate_of_stalled_handshakes(
            Duration::ZERO
        ));
    }

    #[test]
    fn an_idle_connection_goes_before_a_stalled_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(Limits {
            total: 2,
            stalled_after: Duration::from_millis(100),
            ..LIMITS
        });
        let (stalled, mut stalled_client) = connection(&listener);
        stalled_client.write_all(&[0x16]).unwrap();
        let first = gate.admit_from(source(1), &stalled).unwrap();
        assert!(first.wait_for_first_byte(&stalled, Duration::from_secs(1)));
        let (idle, mut idle_client) = connection(&listener);
        let _second = gate.admit_from(source(2), &idle).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let (newcomer, _client) = connection(&listener);
        let _third = gate.admit_from(source(3), &newcomer).unwrap();
        assert!(closed_by_peer(&mut idle_client), "the idle one stays");
        assert!(
            first.wait_for_first_byte(&stalled, Duration::from_millis(50)),
            "the stalled one was evicted while an idle one was there"
        );
    }

    #[test]
    fn a_dropped_ticket_frees_its_place() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let (server, _client) = connection(&listener);
        let ticket = gate.admit_from(source(1), &server).unwrap();
        assert_eq!(gate.active(), 1);
        drop(ticket);
        assert_eq!(gate.active(), 0);
    }

    /// A listener in the mode the window and the offer use, and the address a
    /// client connects to.
    fn nonblocking_listener() -> (TcpListener, std::net::SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        (listener, addr)
    }

    fn accepted(listener: &TcpListener) -> TcpStream {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match accept_blocking(listener) {
                Ok((tcp, _)) => return tcp,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
    }

    #[test]
    fn a_connection_taken_from_a_nonblocking_listener_is_blocking() {
        let (listener, addr) = nonblocking_listener();
        let _client = TcpStream::connect(addr).unwrap();
        let tcp = accepted(&listener);
        let flags = rustix::fs::fcntl_getfl(&tcp).unwrap();
        assert!(
            !flags.contains(rustix::fs::OFlags::NONBLOCK),
            "an accepted socket must not keep the listener's O_NONBLOCK, which macOS passes on"
        );
    }

    #[test]
    fn a_first_byte_that_comes_after_the_accept_is_waited_for() {
        let (listener, addr) = nonblocking_listener();
        let client = TcpStream::connect(addr).unwrap();
        let tcp = accepted(&listener);
        // The byte comes 200 ms late; a 5 s wait leaves a loaded gate box room
        // (a 300 ms wait failed on a busy gate machine).
        let gate = Admission::new(Limits {
            first_byte: Duration::from_secs(5),
            ..LIMITS
        });
        let ticket = gate.admit_from(source(1), &tcp).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let mut client = client;
            client.write_all(&[0x16]).unwrap();
            client
        });
        assert!(ticket.wait_for_first_byte(&tcp, Duration::from_secs(5)));
        drop(sender.join().unwrap());
    }

    #[test]
    fn a_finished_ticket_frees_its_place_and_a_closed_one_says_so() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let gate = Admission::new(LIMITS);
        let (server, _client) = connection(&listener);
        let live = gate.admit_from(source(1), &server).unwrap();
        assert_eq!(live.finish(), Ok(()));
        assert_eq!(gate.active(), 0);
        assert_eq!(testing::evicted_ticket().finish(), Err(Evicted));
    }
}
