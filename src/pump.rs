//! Carries plaintext between a TLS connection and two local file descriptors.
//!
//! A rustls connection is one object that both reading and writing threads
//! would need, and the broker has both: a thread that reads frames and many
//! that write them. One thread owns the connection instead and turns it into
//! a plain byte stream: the broker gets a socket, the worker's serve loop
//! gets the agent's pipes, and the code behind either end stays as it was
//! over ssh.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
use rustix::io::Errno;

const CHUNK: usize = 64 * 1024;

/// How often a quiet pump looks at its stop condition.
const TICK: rustix::fs::Timespec = rustix::fs::Timespec {
    tv_sec: 0,
    tv_nsec: 250_000_000,
};

/// How long a pump whose app can no longer read waits for the peer to close,
/// once it has sent its own close. Nothing the peer sends then has a reader.
pub const DRAIN_WAIT: Duration = Duration::from_secs(1);

/// How the connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// Both sides sent close_notify.
    Clean,
    /// The connection or a stop condition cut it short.
    Broken(String),
}

/// The local side of a pump: bytes to send, and where received bytes go.
/// They may be one socket or the two ends of an agent's pipes.
pub struct Local {
    pub from_app: OwnedFd,
    pub to_app: OwnedFd,
}

/// Runs the connection to its end. `stop` is asked on every wake-up; true
/// ends the connection at once.
pub fn run(
    mut conn: rustls::Connection,
    tcp: TcpStream,
    local: Local,
    stop: &dyn Fn() -> bool,
) -> Ending {
    let ending = match drive(&mut conn, &tcp, local, stop) {
        Ok(()) => Ending::Clean,
        Err(why) => Ending::Broken(why),
    };
    if matches!(ending, Ending::Broken(_)) {
        // An alert queued by a failure is sent if the socket takes it.
        let _ = conn.write_tls(&mut &tcp);
    }
    let _ = tcp.shutdown(Shutdown::Both);
    ending
}

/// One direction's bytes that the other side has not taken yet.
#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    taken: usize,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.taken == self.bytes.len()
    }

    fn fill(&mut self, bytes: &[u8]) {
        self.bytes.clear();
        self.bytes.extend_from_slice(bytes);
        self.taken = 0;
    }

    fn rest(&self) -> &[u8] {
        &self.bytes[self.taken..]
    }

    fn discard(&mut self) {
        self.taken = self.bytes.len();
    }
}

fn set_nonblocking(fd: &impl AsFd) -> Result<(), String> {
    let flags = fcntl_getfl(fd).map_err(|e| e.to_string())?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|e| e.to_string())
}

/// Ends the app's view of the stream: it reads end of file after this. A
/// socket is shut down for writing; a pipe is closed.
fn finish_to_app(fd: Option<OwnedFd>) {
    if let Some(fd) = fd {
        let _ = rustix::net::shutdown(&fd, rustix::net::Shutdown::Write);
    }
}

fn drive(
    conn: &mut rustls::Connection,
    tcp: &TcpStream,
    local: Local,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(None).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(None).map_err(|e| e.to_string())?;
    set_nonblocking(&local.from_app)?;
    set_nonblocking(&local.to_app)?;
    let from_app = local.from_app;
    let mut to_app = Some(local.to_app);

    let mut toward_app = Pending::default();
    let mut toward_peer = Pending::default();
    let (mut app_eof, mut peer_closed, mut sent_close, mut tcp_eof) = (false, false, false, false);
    let mut write_shut = false;
    let mut drain_until: Option<Instant> = None;
    let mut buf = vec![0u8; CHUNK];

    loop {
        if stop() {
            return Err("stopped".into());
        }

        // Received bytes to the app, until the app is full or rustls is
        // empty. Stopping with plaintext left in rustls would strand it: the
        // poll below then waits on neither the socket (rustls wants no reads
        // while it holds plaintext) nor the app, and only the tick wakes it.
        loop {
            if toward_app.is_empty() && !peer_closed {
                match conn.reader().read(&mut buf) {
                    Ok(0) => peer_closed = true,
                    Ok(n) => toward_app.fill(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("the peer cut the connection: {e}")),
                }
            }
            if toward_app.is_empty() {
                break;
            }
            // Once the app stopped reading, what it would have read is
            // dropped, so rustls keeps reading and the peer's close is seen.
            let Some(fd) = to_app.as_ref() else {
                toward_app.discard();
                continue;
            };
            match rustix::io::write(fd, toward_app.rest()) {
                Ok(n) => toward_app.taken += n,
                Err(Errno::AGAIN) => break,
                Err(Errno::PIPE) => {
                    toward_app.discard();
                    to_app = None;
                }
                Err(e) => return Err(format!("local write: {e}")),
            }
        }
        if peer_closed && toward_app.is_empty() {
            finish_to_app(to_app.take());
        }

        // The app's bytes to the peer, until the socket is full or the app
        // has none. rustls takes only part of a write when its own buffer is
        // full; stopping once that buffer is flushed, with bytes still
        // pending, would leave the poll below waiting on neither.
        loop {
            if toward_peer.is_empty() && !app_eof {
                match rustix::io::read(&from_app, &mut buf) {
                    Ok(0) => app_eof = true,
                    Ok(n) => toward_peer.fill(&buf[..n]),
                    Err(Errno::AGAIN) => {}
                    Err(Errno::CONNRESET) => app_eof = true,
                    Err(e) => return Err(format!("local read: {e}")),
                }
            }
            if !toward_peer.is_empty() {
                let n = conn
                    .writer()
                    .write(toward_peer.rest())
                    .map_err(|e| e.to_string())?;
                toward_peer.taken += n;
            }
            if app_eof && toward_peer.is_empty() && !sent_close {
                conn.send_close_notify();
                sent_close = true;
            }
            let socket_full = write_tls(conn, tcp)?;
            if socket_full || toward_peer.is_empty() {
                break;
            }
        }

        if sent_close && !conn.wants_write() && !write_shut {
            // The peer reads end of stream after the close_notify.
            let _ = tcp.shutdown(Shutdown::Write);
            write_shut = true;
        }
        if peer_closed && sent_close && !conn.wants_write() && to_app.is_none() {
            return Ok(());
        }
        // With no reader left and this side closed, only the peer's close is
        // still to come; a peer that never sends it is cut.
        if to_app.is_none() && sent_close && !peer_closed {
            let until = *drain_until.get_or_insert_with(|| Instant::now() + DRAIN_WAIT);
            if Instant::now() >= until {
                return Err(format!("the peer did not close within {DRAIN_WAIT:?}"));
            }
        }

        let mut fds = vec![PollFd::new(tcp, poll_flags(conn, tcp_eof))];
        if toward_peer.is_empty() && !app_eof {
            fds.push(PollFd::new(&from_app, PollFlags::IN));
        }
        if let (false, Some(fd)) = (toward_app.is_empty(), to_app.as_ref()) {
            fds.push(PollFd::new(fd, PollFlags::OUT));
        }
        match poll(&mut fds, Some(&TICK)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(format!("poll: {e}")),
        }

        // Encrypted bytes from the peer.
        if conn.wants_read() && !tcp_eof {
            match conn.read_tls(&mut &*tcp) {
                // The next read of the plaintext reports a missing
                // close_notify as an error, after the bytes still buffered.
                Ok(0) => tcp_eof = true,
                Ok(_) => {
                    conn.process_new_packets().map_err(|e| e.to_string())?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("network read: {e}")),
            }
        }
    }
}

/// Sends what rustls has encrypted. True when the socket took less than all.
fn write_tls(conn: &mut rustls::Connection, tcp: &TcpStream) -> Result<bool, String> {
    while conn.wants_write() {
        match conn.write_tls(&mut &*tcp) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(e) => return Err(format!("network write: {e}")),
        }
    }
    Ok(false)
}

fn poll_flags(conn: &rustls::Connection, tcp_eof: bool) -> PollFlags {
    let mut flags = PollFlags::empty();
    if conn.wants_read() && !tcp_eof {
        flags |= PollFlags::IN;
    }
    if conn.wants_write() {
        flags |= PollFlags::OUT;
    }
    flags
}

/// The app's end of a pump: a stream pair that behaves like a child's stdio.
pub struct Bridge {
    pub reader: UnixStream,
    pub writer: StreamWriter,
    pub handle: PumpHandle,
}

/// Dropping the writer ends the stream toward the peer, as closing a child's
/// stdin does.
pub struct StreamWriter(UnixStream);

impl Write for StreamWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for StreamWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

/// Control over a running pump.
pub struct PumpHandle {
    app: UnixStream,
    ending: Arc<OnceLock<Ending>>,
    abort: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// How long `finish` waits for the peer to close before it cuts.
const FINISH_WAIT: Duration = Duration::from_secs(10);

impl PumpHandle {
    pub fn ending(&self) -> Option<Ending> {
        self.ending.get().cloned()
    }

    /// True once the connection has ended and the pump has stopped.
    pub fn ended(&self) -> bool {
        let thread = self.thread.lock().unwrap_or_else(|p| p.into_inner());
        thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Cuts the connection now. The app sees end of stream.
    pub fn cut(&self) {
        self.abort.store(true, Ordering::SeqCst);
        let _ = self.app.shutdown(Shutdown::Both);
    }

    /// Waits for the connection to end, cutting it after `FINISH_WAIT`.
    pub fn finish(&self) {
        let Some(thread) = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take() else {
            return;
        };
        let until = Instant::now() + FINISH_WAIT;
        while !thread.is_finished() {
            if Instant::now() >= until {
                self.abort.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = thread.join();
    }
}

/// Starts a pump for a connection and returns the app's end of it.
pub fn bridge(
    conn: rustls::Connection,
    tcp: TcpStream,
    revoked: Box<dyn Fn() -> bool + Send>,
) -> io::Result<Bridge> {
    let (app, pump_side) = UnixStream::pair()?;
    let local = Local {
        from_app: OwnedFd::from(pump_side.try_clone()?),
        to_app: OwnedFd::from(pump_side),
    };
    let ending: Arc<OnceLock<Ending>> = Arc::default();
    let abort = Arc::new(AtomicBool::new(false));
    let (done, stopped) = (Arc::clone(&ending), Arc::clone(&abort));
    let thread = std::thread::spawn(move || {
        let stop = || stopped.load(Ordering::SeqCst) || revoked();
        let _ = done.set(run(conn, tcp, local, &stop));
    });
    Ok(Bridge {
        reader: app.try_clone()?,
        writer: StreamWriter(app.try_clone()?),
        handle: PumpHandle {
            app,
            ending,
            abort,
            thread: Mutex::new(Some(thread)),
        },
    })
}
