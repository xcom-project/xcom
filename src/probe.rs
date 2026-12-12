//! Starts an agent over TLS and reads its `Hello`, to learn whether a worker
//! is ready without placing anything on it.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::protocol::{read_frame, Frame, Hello, PROTOCOL_VERSION};
use crate::pump;
use crate::tls::{self, Identity, Open, TlsEndpoint};

/// Connects, starts a plain agent, reads its `Hello` and closes. The
/// agent has no view of home's files and runs nothing.
pub fn hello(identity: &Identity, store: &Path, endpoint: &TlsEndpoint) -> Result<(Hello, String)> {
    hello_within(identity, store, endpoint, tls::SETUP_TIMEOUT)
}

/// As `hello`, with `setup` as the time for the connection and the agent's
/// start, and as the deadline for reading its `Hello` once dialed.
pub fn hello_within(
    identity: &Identity,
    store: &Path,
    endpoint: &TlsEndpoint,
    setup: Duration,
) -> Result<(Hello, String)> {
    hello_with_dial(setup, |open| {
        tls::dial_within(identity, store, endpoint, open, setup)
    })
}

fn hello_with_dial(
    setup: Duration,
    dial: impl FnOnce(&Open) -> Result<tls::Established>,
) -> Result<(Hello, String)> {
    let open = Open {
        transport: tls::TRANSPORT_VERSION,
        view: None,
        programs: Vec::new(),
        nice: 0,
        toolchain: None,
    };
    let established = dial(&open)?;
    let deadline = Instant::now() + setup;
    let peer = format!("{} ({})", established.peer_name, established.peer.short());
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&timed_out);
    let mut bridge = pump::bridge(
        established.conn,
        established.tcp,
        Box::new(move || {
            if Instant::now() >= deadline {
                flag.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        }),
    )?;
    let first = read_frame(&mut bridge.reader);
    let expired = timed_out.load(Ordering::SeqCst);
    drop(bridge.writer);
    bridge.handle.finish();
    if expired && !matches!(first, Ok(Some(_))) {
        bail!("no hello within {}", format_timeout(setup));
    }
    match first.context("cannot read the agent's hello")? {
        Some(Frame::Hello(hello)) if hello.version == PROTOCOL_VERSION => Ok((hello, peer)),
        Some(Frame::Hello(hello)) => bail!(
            "the agent speaks protocol {}, this xcom speaks {PROTOCOL_VERSION}",
            hello.version
        ),
        Some(other) => bail!("expected hello, got {other:?}"),
        None => bail!("the agent exited before saying hello"),
    }
}

fn format_timeout(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{} s", d.as_secs())
    } else {
        format!("{:.3} s", d.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use crate::device::DeviceKey;
    use crate::private_dir::PrivateDir;
    use crate::protocol::write_frame;
    use crate::serve::{Server, ServerSettings, DEFAULT_REFUSAL_WINDOW, DEFAULT_SETUP_TIMEOUT};
    use crate::trust::{Peer, Role, TrustStore};

    fn paired_keys(dir: &Path) -> (DeviceKey, PathBuf, DeviceKey, PathBuf) {
        let home_key = DeviceKey::generate().unwrap();
        let worker_key = DeviceKey::generate().unwrap();
        let home_store = dir.join("home-trust");
        let worker_store = dir.join("worker-trust");
        TrustStore::update(&home_store, |store| {
            store
                .add(Peer {
                    id: worker_key.id(),
                    name: "worker".into(),
                    roles: BTreeSet::from([Role::Worker]),
                    made: None,
                })
                .unwrap()
        })
        .unwrap();
        TrustStore::update(&worker_store, |store| {
            store
                .add(Peer {
                    id: home_key.id(),
                    name: "home".into(),
                    roles: BTreeSet::from([Role::Home]),
                    made: None,
                })
                .unwrap()
        })
        .unwrap();
        (home_key, home_store, worker_key, worker_store)
    }

    #[test]
    fn hello_within_accepts_a_hello_after_a_dial_longer_than_setup() {
        let dir = PrivateDir::create("probe-slow-dial").unwrap();
        let (home_key, home_store, worker_key, worker_store) = paired_keys(dir.path());
        let home_id = Identity::new(&home_key).unwrap();
        let worker_id = Identity::new(&worker_key).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = TlsEndpoint {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            pin: Some(worker_key.id()),
        };
        let policy = Arc::new(tls::StorePolicy::new(worker_store, Role::Home, None));
        let config = tls::server_config(&worker_id, policy, Arc::new(|_| {})).unwrap();
        let hello = Hello {
            version: PROTOCOL_VERSION,
            fingerprints: Default::default(),
            threads: 4,
        };
        let frame = Frame::Hello(hello.clone());
        let (dialed, wait_for_dial) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let (mut stream, _, _) = tls::accept(config, tcp, tls::SETUP_TIMEOUT).unwrap();
            tls::write_message(
                &mut stream,
                &tls::Reply {
                    ok: true,
                    error: None,
                },
            )
            .unwrap();
            wait_for_dial.recv_timeout(tls::SETUP_TIMEOUT).unwrap();
            write_frame(&mut stream, &frame)
        });
        let setup = Duration::from_secs(1);
        let result = hello_with_dial(setup, |open| {
            std::thread::sleep(setup + Duration::from_millis(10));
            let established = tls::dial_within(&home_id, &home_store, &endpoint, open, setup)?;
            dialed.send(()).unwrap();
            Ok(established)
        });
        let sent = server.join().unwrap();
        assert_eq!(result.unwrap().0, hello);
        sent.unwrap();
    }

    #[test]
    fn hello_within_errors_when_agent_completes_tls_and_never_sends_hello() {
        let dir = PrivateDir::create("probe-no-hello").unwrap();
        let (home_key, home_store, worker_key, worker_store) = paired_keys(dir.path());
        let home_id = Identity::new(&home_key).unwrap();
        let worker_id = Identity::new(&worker_key).unwrap();
        let agent = dir.path().join("silent-agent");
        std::fs::write(&agent, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o700)).unwrap();

        let session_started = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&session_started);
        let server = Server::bind(
            worker_id,
            ServerSettings {
                listen: "127.0.0.1:0".into(),
                store: worker_store,
                agent_exe: agent,
                sessions: dir.path().join("sessions"),
                max_sessions: 1,
                setup_timeout: DEFAULT_SETUP_TIMEOUT,
                refusal_window: DEFAULT_REFUSAL_WINDOW,
            },
        )
        .unwrap()
        .with_log(move |line| {
            if line.starts_with("session for ") {
                flag.store(true, Ordering::SeqCst);
            }
        });
        let port = server.local_addr().unwrap().port();
        let handle = server.handle().unwrap();
        let thread = std::thread::spawn(move || server.serve());

        let endpoint = TlsEndpoint {
            host: "127.0.0.1".into(),
            port,
            pin: Some(worker_key.id()),
        };
        let deadline = Duration::from_secs(1);
        let started = Instant::now();
        let result = hello_within(&home_id, &home_store, &endpoint, deadline);
        let elapsed = started.elapsed();

        handle.stop();
        thread.join().unwrap();

        let err = result.unwrap_err();
        assert!(
            session_started.load(Ordering::SeqCst),
            "TLS setup did not complete: {err:#}"
        );
        assert!(
            elapsed <= deadline + Duration::from_secs(1),
            "hello_within took {elapsed:?}, past {deadline:?} + 1 s"
        );
        assert!(
            format!("{err:#}").contains("no hello within 1 s"),
            "unexpected error: {err:#}"
        );
    }
}
