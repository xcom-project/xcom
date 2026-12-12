//! Signal forwarding without an async runtime: the handler writes the signal
//! number to a pipe, and a thread calls the forwarder outside signal context.

use std::io::{self, Read};
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicI32, Ordering};

use rustix::pipe::{pipe_with, PipeFlags};

static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(signo: libc::c_int) {
    let byte = signo as u8;
    let fd = WAKE_FD.load(Ordering::Relaxed);
    // SAFETY: write(2) is async-signal-safe; the fd lives for the process.
    unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
}

/// Calls `forward` with each of `signals` as it arrives. Call once per process.
pub fn forward(signals: &[i32], forward: impl Fn(i32) + Send + 'static) -> io::Result<()> {
    let (read_end, write_end) = pipe_with(PipeFlags::CLOEXEC)?;
    WAKE_FD.store(write_end.into_raw_fd(), Ordering::Relaxed);
    for &signo in signals {
        // SAFETY: on_signal only calls write(2) on a valid fd.
        unsafe { libc::signal(signo, on_signal as *const () as libc::sighandler_t) };
    }
    let mut reader = std::fs::File::from(read_end);
    std::thread::spawn(move || {
        let mut byte = [0u8; 1];
        while let Ok(1) = reader.read(&mut byte) {
            forward(i32::from(byte[0]));
        }
    });
    Ok(())
}

/// Dies of `signo`, so the parent sees the same death as the child had.
pub fn reraise(signo: i32) -> ! {
    // SAFETY: restoring the default action has no preconditions.
    unsafe { libc::signal(signo, libc::SIG_DFL) };
    if let Some(sig) = rustix::process::Signal::from_named_raw(signo) {
        let _ = rustix::process::kill_process(rustix::process::getpid(), sig);
    }
    std::process::exit(128 + signo)
}

/// Delivers `signo` to `pid`; an unknown signal number is an error.
pub fn send(pid: u32, signo: i32) -> io::Result<()> {
    let sig = rustix::process::Signal::from_named_raw(signo)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("signal {signo}")))?;
    let pid = rustix::process::Pid::from_raw(pid as i32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pid 0"))?;
    Ok(rustix::process::kill_process(pid, sig)?)
}

/// Delivers `signo` to the process group `pgid`: a placed process and
/// everything it started.
pub fn send_group(pgid: u32, signo: i32) -> io::Result<()> {
    let sig = rustix::process::Signal::from_named_raw(signo)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("signal {signo}")))?;
    let pgid = rustix::process::Pid::from_raw(pgid as i32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pgid 0"))?;
    Ok(rustix::process::kill_process_group(pgid, sig)?)
}
