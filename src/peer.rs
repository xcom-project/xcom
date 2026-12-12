//! The process at the other end of a stub connection, which the broker waits
//! on although it is not the broker's child: a home stub execs the program.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use rustix::event::{poll, PollFd, PollFlags};
use rustix::net::sockopt::socket_peercred;
use rustix::process::{pidfd_open, PidfdFlags};

/// A handle on the peer process. Open it while the peer is known to be
/// alive (blocked on a reply), so its pid cannot have been reused.
pub struct PeerProcess {
    pidfd: OwnedFd,
    pid: u32,
}

impl PeerProcess {
    pub fn of(stream: &UnixStream) -> io::Result<Self> {
        let pid = socket_peercred(stream)?.pid;
        Ok(PeerProcess {
            pidfd: pidfd_open(pid, PidfdFlags::empty())?,
            pid: pid.as_raw_nonzero().get() as u32,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Blocks until the process exits.
    pub fn wait_exit(&self) -> io::Result<()> {
        let mut fds = [PollFd::new(&self.pidfd, PollFlags::IN)];
        loop {
            match poll(&mut fds, None) {
                Ok(_) => return Ok(()),
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}
