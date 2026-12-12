//! The TLS channel a pairing runs in. It is the transport of `xcom serve`
//! with one difference: the policy takes any Ed25519 key, and the ALPN is
//! `xcom-pair/1`, so the channel can carry only pairing messages. The code
//! both people compare is bound to this channel's keys and exporter.

use std::fmt;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ConnectionCommon, ServerConnection, SideData, StreamOwned};

use super::proto::{
    self, Binding, Me, PairError, Seen, Side, ALPN, EXPORTER_LABEL, EXPORTER_LEN, NONCE_LEN,
};
use crate::device::{DeviceId, SPKI_LEN};
use crate::tls::{self, DeadlineStream, Identity, PeerPolicy, Refusal, TlsEndpoint};
use crate::trust::Role;

/// What distinguishes one kind of channel from another: the ALPN, so a client
/// of one cannot talk to a listener of the other, and the exporter label, so
/// nothing bound to one channel's keys is valid on the other.
#[derive(Debug, Clone, Copy)]
pub struct Protocol {
    pub alpn: &'static [u8],
    pub exporter_label: &'static [u8],
}

/// Pairing by a code that two people compare.
pub const PAIRING: Protocol = Protocol {
    alpn: ALPN,
    exporter_label: EXPORTER_LABEL,
};

/// Joining with a token: a secret that the joining machine proves it holds.
pub const JOINING: Protocol = Protocol {
    alpn: b"xcom-join/1",
    exporter_label: b"EXPORTER-xcom-join",
};

/// The one policy in xcom that accepts a key it has not met, on a pairing or
/// a join channel. The key decides nothing here: a person compares it as a
/// code, or a secret binds to it. The joining machine, which knows whom it
/// dials, uses `Pinned` instead.
#[derive(Debug)]
pub struct AnyKey;

impl PeerPolicy for AnyKey {
    fn admit(&self, _: &DeviceId) -> std::result::Result<String, Refusal> {
        Ok(String::new())
    }
}

/// Admits one device and no other.
#[derive(Debug)]
pub struct Pinned(pub DeviceId);

impl PeerPolicy for Pinned {
    fn admit(&self, id: &DeviceId) -> std::result::Result<String, Refusal> {
        match *id == self.0 {
            true => Ok(String::new()),
            false => Err(Refusal::NotPinned {
                got: *id,
                want: self.0,
            }),
        }
    }
}

/// A TLS stream whose reads and writes share one deadline, which a caller
/// moves between the phases of a pairing.
pub trait Wire: Read + Write + Send {
    fn allow(&mut self, within: Duration);

    /// Says goodbye and lets the other end read what is in flight. Closing a
    /// socket that holds unread bytes makes the kernel send a reset, which
    /// can wipe the other end's last message ("Broken pipe" instead of
    /// "declined") before it reads it. So: close_notify, FIN, then read what
    /// the other end already sent, for a moment.
    fn hang_up(&mut self);
}

/// How long a closing end reads what the other end still sends.
const LINGER: Duration = Duration::from_millis(200);

impl<C, D> Wire for StreamOwned<C, DeadlineStream>
where
    C: DerefMut + Deref<Target = ConnectionCommon<D>> + Send,
    D: SideData,
{
    fn allow(&mut self, within: Duration) {
        self.sock.deadline = std::time::Instant::now() + within;
    }

    fn hang_up(&mut self) {
        self.conn.send_close_notify();
        while self.conn.wants_write() {
            if self.conn.write_tls(&mut self.sock.tcp).is_err() {
                break;
            }
        }
        let tcp = &mut self.sock.tcp;
        let _ = tcp.shutdown(std::net::Shutdown::Write);
        let until = std::time::Instant::now() + LINGER;
        let _ = tcp.set_read_timeout(Some(LINGER));
        let mut sink = [0u8; 4096];
        let mut drained = 0usize;
        while std::time::Instant::now() < until && drained < 64 * 1024 {
            match tcp.read(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    }
}

/// A pairing channel past its handshake: both keys are known and the
/// exporter is fixed, and no pairing message has been sent.
pub struct Channel {
    wire: Box<dyn Wire>,
    pub side: Side,
    pub peer: DeviceId,
    pub binding: Binding,
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Channel({:?} with {})", self.side, self.peer.short())
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.wire.hang_up();
    }
}

impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.wire.read(buf)
    }
}

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.wire.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.wire.flush()
    }
}

impl Channel {
    /// Moves the deadline: every read and write from now on must finish
    /// within `within`.
    pub fn allow(&mut self, within: Duration) {
        self.wire.allow(within);
    }

    /// Commit, reveal and the code. This end's nonce is fresh.
    pub fn exchange(&mut self, role: Role, name: &str) -> Result<Seen, PairError> {
        let nonce = proto::fresh_nonce().map_err(PairError::from)?;
        self.exchange_with(role, name, nonce)
    }

    /// As `exchange`, but `before_reveal` runs first, before this end's nonce
    /// goes out. See `proto::exchange_codes_gated`.
    pub fn exchange_gated(
        &mut self,
        role: Role,
        name: &str,
        before_reveal: &mut dyn FnMut() -> Result<(), PairError>,
    ) -> Result<Seen, PairError> {
        let nonce = proto::fresh_nonce().map_err(PairError::from)?;
        let binding = self.binding.clone();
        let me = Me {
            side: self.side,
            role,
            name,
            binding: &binding,
        };
        proto::exchange_codes_gated(self, &me, nonce, before_reveal)
    }

    /// As `exchange`, with a nonce the caller chose, for tests.
    pub fn exchange_with(
        &mut self,
        role: Role,
        name: &str,
        nonce: [u8; NONCE_LEN],
    ) -> Result<Seen, PairError> {
        let binding = self.binding.clone();
        let me = Me {
            side: self.side,
            role,
            name,
            binding: &binding,
        };
        proto::exchange_codes(self, &me, nonce)
    }

    /// Says whether this end's person confirmed, and learns the other's.
    pub fn decide(&mut self, accept: bool) -> Result<(), PairError> {
        proto::exchange_decisions(self, accept)
    }
}

fn no_alert() -> tls::Observer {
    Arc::new(|_| {})
}

/// Completes the handshake now and reads what the pairing is bound to.
fn finish<C, D>(
    mut stream: StreamOwned<C, DeadlineStream>,
    side: Side,
    own: [u8; SPKI_LEN],
    exporter_label: &[u8],
) -> Result<Channel, PairError>
where
    C: DerefMut + Deref<Target = ConnectionCommon<D>> + Send + 'static,
    D: SideData + 'static,
{
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::TimedOut => PairError::TimedOut,
                _ => PairError::Io(e.to_string()),
            })?;
    }
    let key = stream
        .conn
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|k| k.as_ref().to_vec())
        .ok_or_else(|| PairError::Violation("the peer showed no key".into()))?;
    let theirs: [u8; SPKI_LEN] = key
        .as_slice()
        .try_into()
        .map_err(|_| PairError::Violation("the peer's key is not an Ed25519 key".into()))?;
    let exporter = stream
        .conn
        .export_keying_material([0u8; EXPORTER_LEN], exporter_label, None)
        .map_err(|e| PairError::Io(format!("no exporter: {e}")))?;
    let binding = match side {
        Side::Initiator => Binding {
            initiator: own,
            acceptor: theirs,
            exporter,
        },
        Side::Acceptor => Binding {
            initiator: theirs,
            acceptor: own,
            exporter,
        },
    };
    Ok(Channel {
        peer: DeviceId::of_spki(&theirs),
        wire: Box::new(stream),
        side,
        binding,
    })
}

fn own_spki(identity: &Identity) -> [u8; SPKI_LEN] {
    identity.spki_array()
}

/// The accepting end of a pairing: a connected socket, handshaken as a
/// server.
pub fn open_server(
    identity: &Identity,
    tcp: TcpStream,
    within: Duration,
) -> Result<Channel, PairError> {
    serve_channel(PAIRING, identity, tcp, within)
}

/// The accepting end of a channel of `protocol`; any key is admitted.
pub fn serve_channel(
    protocol: Protocol,
    identity: &Identity,
    tcp: TcpStream,
    within: Duration,
) -> Result<Channel, PairError> {
    let build = || -> anyhow::Result<_> {
        tcp.set_nodelay(true)?;
        let config = tls::server_config_for(protocol.alpn, identity, Arc::new(AnyKey), no_alert())?;
        Ok(StreamOwned::new(
            ServerConnection::new(config)?,
            DeadlineStream::new(tcp, within),
        ))
    };
    let stream = build().map_err(PairError::from)?;
    let channel = finish(
        stream,
        Side::Acceptor,
        own_spki(identity),
        protocol.exporter_label,
    )?;
    refuse_itself(identity, channel)
}

/// The connecting end of a pairing: dials `endpoint` and handshakes as a
/// client that admits any key.
pub fn open_client(
    identity: &Identity,
    endpoint: &TlsEndpoint,
    within: Duration,
) -> Result<Channel, PairError> {
    let hint = "Check the address and that `xcom pair --accept` is running there";
    dial_channel(
        PAIRING,
        identity,
        endpoint,
        Arc::new(AnyKey),
        no_alert(),
        hint,
        within,
    )
}

/// The connecting end of a channel of `protocol`. `policy` decides which
/// key the other end may show; `on_refusal` hears why it said no. `hint` is
/// what to do when the connection cannot be made.
pub fn dial_channel(
    protocol: Protocol,
    identity: &Identity,
    endpoint: &TlsEndpoint,
    policy: Arc<dyn PeerPolicy>,
    on_refusal: tls::Observer,
    hint: &str,
    within: Duration,
) -> Result<Channel, PairError> {
    let build = || -> anyhow::Result<_> {
        let config = tls::client_config_for(protocol.alpn, identity, policy, on_refusal)?;
        let tcp = tls::connect_tcp(endpoint)?;
        Ok(StreamOwned::new(
            ClientConnection::new(config, ServerName::try_from("xcom")?)?,
            DeadlineStream::new(tcp, within),
        ))
    };
    let stream = build().map_err(|e| PairError::Io(format!("{e:#}. {hint}")))?;
    let channel = finish(
        stream,
        Side::Initiator,
        own_spki(identity),
        protocol.exporter_label,
    )?;
    refuse_itself(identity, channel)
}

fn refuse_itself(identity: &Identity, channel: Channel) -> Result<Channel, PairError> {
    match channel.peer == identity.id() {
        true => Err(PairError::Itself),
        false => Ok(channel),
    }
}
