#![allow(dead_code)]
//! Helpers for the pairing and discovery tests: a forged mDNS record (whatever
//! TXT keys, port and address a test wants, announced on loopback on a private
//! UDP port: the attacker's pen) and a scratch directory that removes itself.

use std::ffi::OsStr;
use std::net::TcpListener;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

pub struct Forged {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for Forged {
    fn drop(&mut self) {
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(std::time::Duration::from_millis(500));
        }
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(std::time::Duration::from_millis(500));
        }
    }
}

/// Announces `instance` on `_xcom._tcp` with exactly these TXT pairs, at
/// 127.0.0.1.
pub fn forge(mdns_port: u16, instance: &str, port: u16, props: &[(&str, &str)]) -> Forged {
    forge_at(mdns_port, instance, "127.0.0.1", port, props)
}

/// As `forge`, at another address of the loopback network (127.0.0.0/8, all
/// of which this box answers on).
pub fn forge_at(
    mdns_port: u16,
    instance: &str,
    address: &str,
    port: u16,
    props: &[(&str, &str)],
) -> Forged {
    let daemon = ServiceDaemon::new_with_port(mdns_port).unwrap();
    daemon.disable_interface(IfKind::IPv6).unwrap();
    let host = format!("{}.local.", instance.replace(['.', '_'], "-"));
    let mut info =
        ServiceInfo::new("_xcom._tcp.local.", instance, &host, address, port, props).unwrap();
    info.set_requires_probe(false);
    info.set_interfaces(vec![IfKind::LoopbackV4]);
    let fullname = info.get_fullname().to_string();
    daemon.register(info).unwrap();
    Forged { daemon, fullname }
}

/// A TCP listener that counts the connections that send anything, and drops
/// them: a port that is open but is not xcom. A bare connect, which a finder
/// makes to see whether an address answers, sends nothing and is not counted.
pub fn dead_port() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut tcp = tcp;
                let _ = tcp.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                let mut byte = [0u8; 1];
                if std::io::Read::read(&mut tcp, &mut byte).is_ok_and(|n| n > 0) {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    (port, count)
}

/// A fresh directory under the system temp dir, removed on drop, a failing
/// test included.
pub struct Tmp(PathBuf);

impl Tmp {
    pub fn new(prefix: &str, name: &str) -> Tmp {
        let dir = std::env::temp_dir().join(format!("{prefix}-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Tmp(dir)
    }
}

impl Deref for Tmp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<OsStr> for Tmp {
    fn as_ref(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A TCP listener on every loopback address that accepts and then says
/// nothing and reads nothing: a forged worker that stalls a finder for as
/// long as the finder lets it.
pub fn silent_port() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for tcp in listener.incoming().flatten() {
            seen.fetch_add(1, Ordering::SeqCst);
            held.push(tcp);
        }
    });
    (port, count)
}

/// `count` forged records from one daemon, all at `address`, each with its own
/// instance name and port (`first_port` upward): one machine announcing a
/// crowd.
pub fn forge_many(
    mdns_port: u16,
    count: u16,
    address: &str,
    first_port: u16,
    props: &[(&str, &str)],
) -> Forged {
    let daemon = ServiceDaemon::new_with_port(mdns_port).unwrap();
    daemon.disable_interface(IfKind::IPv6).unwrap();
    let mut first = String::new();
    for n in 0..count {
        let instance = format!("crowd{n}-forged-serve");
        let mut info = ServiceInfo::new(
            "_xcom._tcp.local.",
            &instance,
            &format!("crowd{n}.local."),
            address,
            first_port + n,
            props,
        )
        .unwrap();
        info.set_requires_probe(false);
        info.set_interfaces(vec![IfKind::LoopbackV4]);
        if n == 0 {
            first = info.get_fullname().to_string();
        }
        daemon.register(info).unwrap();
        // The daemon's command queue holds 100.
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    Forged {
        daemon,
        fullname: first,
    }
}

/// Process CPU time, all threads.
pub fn cpu_time() -> Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    let of = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    of(usage.ru_utime) + of(usage.ru_stime)
}

/// Fills this process's file table, so that the accept loop soon fails with
/// EMFILE, and leaves one descriptor free. A blocked `accept` has already
/// taken its own descriptor, so the connection it returns must be kept, not
/// refused and closed, for the next `accept` to find the table full: the
/// server keeps it by taking the one free descriptor for its own handle.
pub fn exhaust_file_descriptors() -> Vec<std::fs::File> {
    let limit = libc::rlimit {
        rlim_cur: 256,
        rlim_max: 256,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let mut held: Vec<_> = std::iter::from_fn(|| std::fs::File::open("/dev/null").ok()).collect();
    held.pop();
    held
}
