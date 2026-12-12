//! xcom's own transport: TLS 1.3 where each side proves a device key and
//! checks the other's against the trust store. No certificates: the key goes
//! over the wire as a raw public key (RFC 7250), and the device ID is its
//! hash. The frame stream runs inside this channel unchanged, after one
//! length-prefixed JSON exchange (`Open`, `Reply`) that starts the agent.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::AlwaysResolvesClientRawPublicKeys;
use rustls::crypto::{ring as ring_provider, verify_tls13_signature_with_raw_key, CryptoProvider};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer,
    UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::AlwaysResolvesServerRawPublicKeys;
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName,
    Error as TlsError, ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use serde::{Deserialize, Serialize};

use crate::device::{DeviceId, DeviceKey, SPKI_LEN};
use crate::trust::{Role, TrustStore};

/// The frame protocol this transport carries, as ALPN: `xcom/5`. A peer that
/// speaks another frame protocol fails the handshake, before any frame.
pub const ALPN: &[u8] = b"xcom/5";

/// The version of the `Open` exchange below.
pub const TRANSPORT_VERSION: u32 = 1;

/// The port `xcom serve` listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 7620;

/// How long home gives a worker to finish the handshake and start an agent.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A session's socket probes a peer that has been idle this long, every
/// `KEEPALIVE_INTERVAL`, and drops it after `KEEPALIVE_PROBES` unanswered
/// probes: 30 s. The kernel's own defaults take 2 hours.
#[cfg(target_os = "linux")]
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
#[cfg(target_os = "linux")]
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
const KEEPALIVE_PROBES: u32 = 4;

/// Data the peer does not acknowledge for this long ends the connection.
/// Probes do not cover a connection that is sending: a worker whose home
/// vanished keeps sending heartbeats into the void, and the kernel retries
/// those for about 15 minutes.
#[cfg(target_os = "linux")]
const USER_TIMEOUT_MS: u32 = 30_000;

/// A socket whose every read and write must finish before one deadline, so a
/// peer that sends a byte at a time cannot hold a handshake open: a timeout on
/// each read would restart with every byte.
pub struct DeadlineStream {
    pub tcp: TcpStream,
    pub deadline: Instant,
}

impl DeadlineStream {
    pub fn new(tcp: TcpStream, within: Duration) -> Self {
        DeadlineStream {
            tcp,
            deadline: Instant::now() + within,
        }
    }

    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        match left.is_zero() {
            true => Err(setup_timed_out()),
            false => Ok(left),
        }
    }
}

fn setup_timed_out() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the setup did not finish in time",
    )
}

fn timed_out(e: std::io::Error) -> std::io::Error {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => setup_timed_out(),
        _ => e,
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.tcp.set_read_timeout(Some(self.remaining()?))?;
        self.tcp.read(buf).map_err(timed_out)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tcp.set_write_timeout(Some(self.remaining()?))?;
        self.tcp.write(buf).map_err(timed_out)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

/// The largest `Open` or `Reply`: both are a few hundred bytes.
const MAX_MESSAGE: u32 = 64 * 1024;

/// Where a TLS worker listens, and the one device it must be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsEndpoint {
    pub host: String,
    pub port: u16,
    /// With a pin, any other device is refused even if it is paired as a
    /// worker. Without one, any paired worker will do.
    pub pin: Option<DeviceId>,
}

impl TlsEndpoint {
    /// `HOST` or `HOST:PORT`, the part after `tls:`.
    pub fn parse(text: &str) -> Result<Self> {
        let (host, port) = match text.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (
                host,
                port.parse::<u16>()
                    .with_context(|| format!("'{port}' is not a port"))?,
            ),
            _ => (text, DEFAULT_PORT),
        };
        crate::ssh::check_host(host).context("unknown worker")?;
        Ok(TlsEndpoint {
            host: host.into(),
            port,
            pin: None,
        })
    }
}

/// This machine's key in the form rustls signs with.
#[derive(Clone)]
pub struct Identity {
    id: DeviceId,
    spki: [u8; SPKI_LEN],
    certified: Arc<CertifiedKey>,
}

impl Identity {
    pub fn new(key: &DeviceKey) -> Result<Self> {
        let provider = provider();
        let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.pkcs8().to_vec()));
        let signer = provider
            .key_provider
            .load_private_key(private)
            .context("the device key cannot sign")?;
        let spki = CertificateDer::from(key.spki().to_vec());
        Ok(Identity {
            id: key.id(),
            spki: key.spki_array(),
            certified: Arc::new(CertifiedKey::new(vec![spki], signer)),
        })
    }

    pub fn id(&self) -> DeviceId {
        self.id
    }

    /// The SubjectPublicKeyInfo this identity presents.
    pub fn spki_array(&self) -> [u8; SPKI_LEN] {
        self.spki
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring_provider::default_provider())
}

/// Why a peer was turned away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NotPaired(DeviceId),
    WrongRole {
        id: DeviceId,
        name: String,
        needed: Role,
    },
    NotPinned {
        got: DeviceId,
        want: DeviceId,
    },
    NotEd25519,
    StoreUnusable(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotPaired(id) => write!(f, "device {id} is not paired"),
            Refusal::WrongRole { id, name, needed } => write!(
                f,
                "device {name} ({}) is paired, but not as a {needed}",
                id.short()
            ),
            Refusal::NotPinned { got, want } => {
                write!(f, "the peer is device {got}, not the pinned {want}")
            }
            Refusal::NotEd25519 => f.write_str("the peer's key is not an Ed25519 key"),
            Refusal::StoreUnusable(why) => write!(f, "the trust store is unusable: {why}"),
        }
    }
}

/// Decides whether a device may connect. Both ends use one: the worker with
/// `Role::Home`, home with `Role::Worker`.
pub trait PeerPolicy: Send + Sync + fmt::Debug {
    /// The name the device is paired under, or why it is refused.
    fn admit(&self, id: &DeviceId) -> std::result::Result<String, Refusal>;
}

/// What identifies a version of the trust store file: a change to the file's
/// content, owner or mode changes at least one of these.
type Stamp = Option<(u64, u64, u64, i64, i64, i64, i64, u32, u32)>;

fn stamp_of(path: &std::path::Path) -> std::io::Result<Stamp> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some((
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
            m.mode(),
            m.uid(),
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

type Parsed = std::result::Result<Arc<TrustStore>, String>;

/// The parsed trust store, read again only when the file changes. A flood of
/// handshakes then costs one `stat` each and not an open, a read and a parse.
#[derive(Debug, Default)]
pub struct StoreCache {
    held: Mutex<Option<(Stamp, Parsed)>>,
    reads: std::sync::atomic::AtomicUsize,
}

impl StoreCache {
    pub fn get(&self, path: &std::path::Path) -> Parsed {
        let stamp =
            stamp_of(path).map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
        let mut held = self.held.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, store)) = held.as_ref().filter(|(seen, _)| *seen == stamp) {
            return store.clone();
        }
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let store = TrustStore::load(path)
            .map(Arc::new)
            .map_err(|e| format!("{e:#}"));
        *held = Some((stamp, store.clone()));
        store
    }

    /// How many times the file was read.
    pub fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// The policy that looks at the trust store at every handshake, so a pairing
/// or a removal takes effect without a restart.
#[derive(Debug, Clone)]
pub struct StorePolicy {
    pub store: PathBuf,
    pub role: Role,
    pub pin: Option<DeviceId>,
    cache: Arc<StoreCache>,
}

impl StorePolicy {
    pub fn new(store: PathBuf, role: Role, pin: Option<DeviceId>) -> Self {
        StorePolicy {
            store,
            role,
            pin,
            cache: Arc::default(),
        }
    }

    /// The cache, to count its reads.
    pub fn cache(&self) -> Arc<StoreCache> {
        Arc::clone(&self.cache)
    }

    /// The name of a device that was paired once and removed.
    pub fn retired_name(&self, id: &DeviceId) -> Option<String> {
        let store = self.cache.get(&self.store).ok()?;
        store.find_retired(id).map(|r| r.name.clone())
    }
}

impl PeerPolicy for StorePolicy {
    fn admit(&self, id: &DeviceId) -> std::result::Result<String, Refusal> {
        if let Some(want) = self.pin.filter(|want| want != id) {
            return Err(Refusal::NotPinned { got: *id, want });
        }
        let store = self
            .cache
            .get(&self.store)
            .map_err(Refusal::StoreUnusable)?;
        let peer = store.find(id).ok_or(Refusal::NotPaired(*id))?;
        match peer.can(self.role) {
            true => Ok(peer.name.clone()),
            false => Err(Refusal::WrongRole {
                id: *id,
                name: peer.name.clone(),
                needed: self.role,
            }),
        }
    }
}

/// Told why a peer was turned away, as it happens inside the handshake.
pub type Observer = Arc<dyn Fn(&Refusal) + Send + Sync>;

/// Checks a peer's raw public key against a policy. One type serves both
/// directions of the handshake.
struct Verifier {
    policy: Arc<dyn PeerPolicy>,
    provider: Arc<CryptoProvider>,
    on_refusal: Observer,
}

impl fmt::Debug for Verifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Verifier")
            .field("policy", &self.policy)
            .finish()
    }
}

/// The DER prefix that every Ed25519 SubjectPublicKeyInfo starts with.
fn is_ed25519_spki(spki: &[u8]) -> bool {
    spki.len() == SPKI_LEN
        && spki.starts_with(&[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70])
}

impl Verifier {
    fn check(&self, key: &CertificateDer<'_>) -> std::result::Result<(), TlsError> {
        let spki = key.as_ref();
        let verdict = match is_ed25519_spki(spki) {
            true => self.policy.admit(&DeviceId::of_spki(spki)).map(drop),
            false => Err(Refusal::NotEd25519),
        };
        verdict.map_err(|refusal| {
            (self.on_refusal)(&refusal);
            // Sent to the peer as the alert access_denied.
            TlsError::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
        })
    }

    fn signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
}

fn tls12_refused() -> TlsError {
    TlsError::General("TLS 1.2 is not accepted".into())
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        self.check(end_entity)
            .map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for Verifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, TlsError> {
        self.check(end_entity)
            .map(|()| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        Err(tls12_refused())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        self.signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn verifier(policy: Arc<dyn PeerPolicy>, on_refusal: Observer) -> Arc<Verifier> {
    Arc::new(Verifier {
        policy,
        provider: provider(),
        on_refusal,
    })
}

pub fn client_config(
    identity: &Identity,
    policy: Arc<dyn PeerPolicy>,
    on_refusal: Observer,
) -> Result<Arc<ClientConfig>> {
    client_config_for(ALPN, identity, policy, on_refusal)
}

/// A client config for the protocol `alpn` names. Pairing uses its own, so a
/// session socket and a pairing socket can never be mistaken for each other.
pub fn client_config_for(
    alpn: &[u8],
    identity: &Identity,
    policy: Arc<dyn PeerPolicy>,
    on_refusal: Observer,
) -> Result<Arc<ClientConfig>> {
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier(policy, on_refusal))
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
            identity.certified.clone(),
        )));
    config.alpn_protocols = vec![alpn.to_vec()];
    config.resumption = rustls::client::Resumption::disabled();
    Ok(Arc::new(config))
}

pub fn server_config(
    identity: &Identity,
    policy: Arc<dyn PeerPolicy>,
    on_refusal: Observer,
) -> Result<Arc<ServerConfig>> {
    server_config_for(ALPN, identity, policy, on_refusal)
}

/// A server config for the protocol `alpn` names; see `client_config_for`.
pub fn server_config_for(
    alpn: &[u8],
    identity: &Identity,
    policy: Arc<dyn PeerPolicy>,
    on_refusal: Observer,
) -> Result<Arc<ServerConfig>> {
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier(policy, on_refusal))
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(
            identity.certified.clone(),
        )));
    config.alpn_protocols = vec![alpn.to_vec()];
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Where home sits, for a worker that must show home's files to its processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeView {
    pub uid: u32,
    pub gid: u32,
    pub hostname: String,
    pub rustup: PathBuf,
    /// Home's roots as the view holds them, and the aliases of the others.
    pub roots: Vec<PathBuf>,
    pub aliases: Vec<(PathBuf, PathBuf)>,
}

/// What home asks of the worker before the frame stream starts. It holds what
/// ssh puts on the agent's command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
    pub transport: u32,
    /// None: a plain agent with no view of home's files (a probe).
    pub view: Option<HomeView>,
    /// Programs besides rustc that the agent hashes for home.
    pub programs: Vec<PathBuf>,
    pub nice: i32,
    /// Home's `RUSTUP_TOOLCHAIN`.
    pub toolchain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    /// Why the worker will not start an agent, when `ok` is false.
    pub error: Option<String>,
}

pub fn write_message<T: Serialize>(out: &mut impl Write, message: &T) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    let len = u32::try_from(body.len()).ok().filter(|l| *l <= MAX_MESSAGE);
    let len = len.context("message too long")?;
    out.write_all(&len.to_be_bytes())?;
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}

pub fn read_message<T: for<'de> Deserialize<'de>>(input: &mut impl Read) -> Result<T> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len);
    if len > MAX_MESSAGE {
        bail!("a setup message of {len} bytes is over the {MAX_MESSAGE} limit");
    }
    let mut body = vec![0u8; len as usize];
    input.read_exact(&mut body)?;
    serde_json::from_slice(&body).context("the setup message is not valid")
}

/// The device whose key a finished handshake carries.
pub fn peer_id(conn: &rustls::Connection) -> Option<DeviceId> {
    let key = conn.peer_certificates()?.first()?;
    Some(DeviceId::of_spki(key.as_ref()))
}

/// A TLS connection past its handshake and setup, with the worker's reply.
pub struct Established {
    pub conn: rustls::Connection,
    pub tcp: TcpStream,
    pub peer: DeviceId,
    pub peer_name: String,
}

/// Connects to a worker, proves this device, checks the worker, and asks it
/// to start an agent. Every failure says what to do next.
pub fn dial(
    identity: &Identity,
    store: &std::path::Path,
    endpoint: &TlsEndpoint,
    open: &Open,
) -> Result<Established> {
    dial_within(identity, store, endpoint, open, SETUP_TIMEOUT)
}

/// As `dial`, with `setup` as the time for the connect, the handshake and the
/// worker's reply, in all. Discovery tries many addresses and gives each a
/// short one.
pub fn dial_within(
    identity: &Identity,
    store: &std::path::Path,
    endpoint: &TlsEndpoint,
    open: &Open,
    setup: Duration,
) -> Result<Established> {
    let refused: Arc<Mutex<Option<Refusal>>> = Arc::default();
    let seen = Arc::clone(&refused);
    let observer: Observer = Arc::new(move |r| {
        *seen.lock().unwrap_or_else(|p| p.into_inner()) = Some(r.clone());
    });
    let policy = Arc::new(StorePolicy::new(
        store.to_path_buf(),
        Role::Worker,
        endpoint.pin,
    ));
    let policy_view = Arc::clone(&policy);
    let config = client_config(identity, policy, observer)?;
    let tcp = connect_tcp_within(endpoint, setup.min(CONNECT_TIMEOUT))?;
    let conn = ClientConnection::new(config, ServerName::try_from("xcom")?)?;
    let mut stream = StreamOwned::new(conn, DeadlineStream::new(tcp, setup));
    let exchange = (|| -> Result<Reply> {
        write_message(&mut stream, open)?;
        read_message(&mut stream)
    })();
    let reply = exchange.map_err(|e| {
        let reason = refused.lock().unwrap_or_else(|p| p.into_inner()).take();
        // An extra socket read can spend the probe deadline. Use it only
        // to recover a peer alert from a connection that closed without a verdict.
        let closed = matches!(
            e.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
        );
        let error = if reason.is_none() && closed {
            late_alert(&mut stream).map_or(e, |alert| anyhow!(alert))
        } else {
            e
        };
        dial_failure(endpoint, identity, reason, &error)
    })?;
    if !reply.ok {
        bail!(
            "{}:{} would not start an agent: {}",
            endpoint.host,
            endpoint.port,
            reply.error.unwrap_or_else(|| "no reason given".into())
        );
    }
    let StreamOwned { conn, sock } = stream;
    let sock = sock.tcp;
    let conn = rustls::Connection::from(conn);
    let peer = peer_id(&conn).context("the worker presented no key")?;
    let peer_name = policy_view.admit(&peer).unwrap_or_default();
    Ok(Established {
        conn,
        tcp: sock,
        peer,
        peer_name,
    })
}

/// After a write failed because the worker closed the connection, the
/// worker's alert may still be waiting in the socket. Reads it, so the error
/// says why the worker refused and not only that it hung up.
fn late_alert(stream: &mut StreamOwned<ClientConnection, DeadlineStream>) -> Option<String> {
    let read = stream.conn.read_tls(&mut stream.sock);
    match read {
        Ok(n) if n > 0 => stream
            .conn
            .process_new_packets()
            .err()
            .map(|e| e.to_string()),
        _ => None,
    }
}

/// Makes the kernel end a connection whose peer vanished within about 30 s,
/// so a session does not hold an agent and a slot for 15 minutes.
#[cfg(target_os = "linux")]
fn set_liveness(tcp: &TcpStream) -> std::io::Result<()> {
    use rustix::net::sockopt;
    sockopt::set_socket_keepalive(tcp, true)?;
    sockopt::set_tcp_keepidle(tcp, KEEPALIVE_IDLE)?;
    sockopt::set_tcp_keepintvl(tcp, KEEPALIVE_INTERVAL)?;
    sockopt::set_tcp_keepcnt(tcp, KEEPALIVE_PROBES)?;
    sockopt::set_tcp_user_timeout(tcp, USER_TIMEOUT_MS)?;
    Ok(())
}

/// Only the sessions of a worker run on Linux; elsewhere the socket is a
/// pairing socket, which the handshake deadlines bound.
#[cfg(not(target_os = "linux"))]
fn set_liveness(_tcp: &TcpStream) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn connect_tcp(endpoint: &TlsEndpoint) -> Result<TcpStream> {
    connect_tcp_within(endpoint, CONNECT_TIMEOUT)
}

fn connect_tcp_within(endpoint: &TlsEndpoint, timeout: Duration) -> Result<TcpStream> {
    let addrs: Vec<_> = (endpoint.host.as_str(), endpoint.port)
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve {}", endpoint.host))?
        .collect();
    connect_addrs_with(&addrs, &endpoint.host, timeout, TcpStream::connect_timeout)
}

fn connect_addrs_with<F>(
    addrs: &[SocketAddr],
    host: &str,
    timeout: Duration,
    mut connect: F,
) -> Result<TcpStream>
where
    F: FnMut(&SocketAddr, Duration) -> std::io::Result<TcpStream>,
{
    let mut last = anyhow!("{host} has no address");
    for addr in addrs {
        match connect(addr, timeout) {
            Ok(tcp) => {
                tcp.set_nodelay(true)?;
                set_liveness(&tcp)?;
                return Ok(tcp);
            }
            Err(e) => last = anyhow!("cannot connect to {addr}: {e}"),
        }
    }
    Err(last)
}

/// A worker that would not work with this machine, or that this machine will
/// not use: the one failure of a dial whose cause is pairing. `what` says
/// what happened and `fix` what to do; their joined text is the message.
#[derive(Debug)]
pub struct PeerRefused {
    pub what: String,
    pub fix: String,
}

impl fmt::Display for PeerRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.what, self.fix)
    }
}

impl std::error::Error for PeerRefused {}

/// The message for a handshake or setup that failed.
fn dial_failure(
    endpoint: &TlsEndpoint,
    identity: &Identity,
    refusal: Option<Refusal>,
    error: &anyhow::Error,
) -> anyhow::Error {
    let at = format!("{}:{}", endpoint.host, endpoint.port);
    if let Some(refusal) = refusal {
        let fix = match refusal {
            Refusal::NotPaired(id) => {
                format!("pair it on this machine: xcom trust add {id} --name NAME --role worker")
            }
            Refusal::WrongRole { .. } => {
                "add the role: xcom trust add ID --name NAME --role worker".into()
            }
            Refusal::NotPinned { .. } => {
                "the address now answers with another device; check the address, or the pin".into()
            }
            Refusal::NotEd25519 | Refusal::StoreUnusable(_) => "see `xcom doctor`".into(),
        };
        return anyhow::Error::new(PeerRefused {
            what: format!("{at} was refused here: {refusal}."),
            fix,
        });
    }
    let text = format!("{error:#}");
    if text.contains("AccessDenied") {
        return anyhow::Error::new(PeerRefused {
            what: format!(
                "{at} refused this machine: it has not paired device {}.",
                identity.id().short()
            ),
            fix: format!(
                "On the worker run: xcom trust add {} --name NAME --role home",
                identity.id()
            ),
        });
    }
    if text.contains("Broken pipe") || text.contains("reset") {
        return anyhow!(
            "{at} closed the connection during setup. If it refused this machine, run on the \
             worker: xcom trust add {} --name NAME --role home",
            identity.id()
        );
    }
    if text.contains("NoApplicationProtocol") {
        return anyhow!(
            "{at} speaks a different xcom protocol than this xcom ({})",
            String::from_utf8_lossy(ALPN)
        );
    }
    anyhow!("cannot start a TLS session with {at}: {text}")
}

/// A server-side stream: TLS over a socket with a deadline.
pub type ServerStream = StreamOwned<ServerConnection, DeadlineStream>;

/// Handshakes with a connecting home and reads its `Open`, all within
/// `within` of now. On a refusal the verifier's observer has already been
/// told why.
pub fn accept(
    config: Arc<ServerConfig>,
    tcp: TcpStream,
    within: Duration,
) -> Result<(ServerStream, Open, DeviceId)> {
    tcp.set_nodelay(true)?;
    set_liveness(&tcp)?;
    let mut stream = StreamOwned::new(
        ServerConnection::new(config)?,
        DeadlineStream::new(tcp, within),
    );
    let open: Result<Open> = read_message(&mut stream);
    let open = match open {
        Ok(open) => open,
        Err(e) => {
            linger_close(stream.sock.tcp);
            return Err(e);
        }
    };
    let peer = stream
        .conn
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|key| DeviceId::of_spki(key.as_ref()))
        .context("the home presented no key")?;
    Ok((stream, open, peer))
}

/// How long a refused peer gets to read the alert before the socket closes.
const LINGER: Duration = Duration::from_millis(200);

/// Closes a socket after a failed handshake without losing the alert. The
/// alert is already sent. Closing a socket that still holds the peer's unread
/// bytes makes the kernel send a reset, which can wipe the alert from the
/// peer's receive queue before it reads it. So: send the FIN, read what the
/// peer already sent for a moment, then close.
fn linger_close(tcp: TcpStream) {
    let _ = tcp.shutdown(std::net::Shutdown::Write);
    let _ = tcp.set_read_timeout(Some(LINGER));
    let until = Instant::now() + LINGER;
    let mut sink = [0u8; 4096];
    let mut drained = 0usize;
    let mut tcp = tcp;
    while Instant::now() < until && drained < 64 * 1024 {
        match tcp.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

/// The connection and socket of a server-side stream, to hand to a pump.
pub struct StreamParts {
    pub conn: rustls::Connection,
    pub sock: TcpStream,
}

pub fn parts(stream: ServerStream) -> StreamParts {
    let StreamOwned { conn, sock } = stream;
    StreamParts {
        conn: rustls::Connection::from(conn),
        sock: sock.tcp,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod liveness_tests {
    use super::*;
    use rustix::net::sockopt;
    use std::net::TcpListener;

    /// A vanished peer must be noticed within this, whatever the options.
    const BOUND: Duration = Duration::from_secs(60);

    #[derive(Debug)]
    struct Anyone;

    impl PeerPolicy for Anyone {
        fn admit(&self, _: &DeviceId) -> std::result::Result<String, Refusal> {
            Ok("anyone".into())
        }
    }

    /// Asserts that `tcp` probes an idle peer and gives up on unacknowledged
    /// data, both within `BOUND`.
    fn assert_a_vanished_peer_is_noticed_in_time(tcp: &TcpStream) {
        assert!(sockopt::socket_keepalive(tcp).unwrap(), "keepalive is off");
        let idle = sockopt::tcp_keepidle(tcp).unwrap();
        let interval = sockopt::tcp_keepintvl(tcp).unwrap();
        let probes = sockopt::tcp_keepcnt(tcp).unwrap();
        let probing = idle + interval * probes;
        assert!(probing <= BOUND, "idle probing gives up after {probing:?}");
        let user = Duration::from_millis(u64::from(sockopt::tcp_user_timeout(tcp).unwrap()));
        assert!(
            !user.is_zero() && user <= BOUND,
            "unacknowledged data gives up after {user:?} (0 is the kernel's 15 minutes)"
        );
    }

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = TlsEndpoint {
            host: "127.0.0.1".into(),
            port: addr.port(),
            pin: None,
        };
        let dialled = connect_tcp(&endpoint).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        (dialled, accepted)
    }

    #[test]
    fn a_dialled_connection_notices_a_vanished_peer_in_time() {
        let (dialled, _accepted) = connected_pair();
        assert_a_vanished_peer_is_noticed_in_time(&dialled);
    }

    #[test]
    fn an_accepted_connection_notices_a_vanished_peer_in_time() {
        let (_dialled, accepted) = connected_pair();
        let seen = accepted.try_clone().unwrap();
        let identity = Identity::new(&DeviceKey::generate().unwrap()).unwrap();
        let config = server_config(&identity, Arc::new(Anyone), Arc::new(|_| {})).unwrap();
        // The handshake never comes, so this fails; the options are set first.
        let _ = accept(config, accepted, Duration::from_millis(50));
        assert_a_vanished_peer_is_noticed_in_time(&seen);
    }
}

#[cfg(test)]
mod connect_tests {
    use super::*;
    use std::net::{IpAddr, Ipv6Addr, TcpListener};

    #[test]
    fn tls_host_with_unreachable_first_address_and_working_second_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let working = listener.local_addr().unwrap();
        let unreachable = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
            working.port(),
        );
        let per_addr = Duration::from_millis(50);
        let mut seen_timeouts = Vec::new();
        let tcp = connect_addrs_with(
            &[unreachable, working],
            "worker.example",
            per_addr,
            |addr, timeout| {
                seen_timeouts.push((*addr, timeout));
                if *addr == unreachable {
                    std::thread::sleep(timeout);
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out",
                    ))
                } else {
                    TcpStream::connect_timeout(addr, timeout)
                }
            },
        )
        .unwrap();
        let (_accepted, _) = listener.accept().unwrap();
        assert_eq!(tcp.peer_addr().unwrap(), working);
        assert_eq!(
            seen_timeouts,
            vec![(unreachable, per_addr), (working, per_addr)]
        );
    }
}
