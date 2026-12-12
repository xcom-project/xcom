//! Jobservers (design rule 5). Each box has one: a FIFO holding one token per
//! slot, minus the one its owner holds implicitly. The owner, the agent or
//! for home the broker, takes a token for each process it places there, and
//! the process draws its codegen threads from this box's count, never from
//! another's. `xcom run` also has one shared jobserver, holding the slots of
//! home and of each live worker, which only cargo draws from.
//!
//! A process killed while its threads hold tokens never writes them back:
//! the stub vanished and the agent sent SIGKILL. So each time the agent
//! holds no token, no process of it runs and every token belongs in the
//! FIFO; the agent counts them there and writes back any that are missing.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustix::event::{poll, PollFd, PollFlags};
use rustix::fs::{mkfifoat, Mode, OFlags, CWD};

/// Jobserver variables a child may carry from home; all are replaced.
const JOBSERVER_VARS: [&str; 3] = ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"];

pub struct Jobserver {
    path: PathBuf,
    /// The owner's own handle, close-on-exec and non-blocking, so it reads
    /// under the `held` lock without waiting there.
    fifo: File,
    /// Read and write ends every child inherits, for clients that only
    /// understand `--jobserver-fds`. A jobserver whose clients reach it by
    /// path, as home's processes do through their stub, has none.
    inherited: Option<(OwnedFd, OwnedFd)>,
    /// Tokens in the FIFO when nothing holds one: threads less one.
    tokens: u32,
    held: Mutex<Held>,
    #[cfg(test)]
    on_release: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// What the owner holds itself, one token for each process it runs.
#[derive(Default)]
struct Held {
    implicit: bool,
    from_fifo: u32,
}

impl Held {
    fn none(&self) -> bool {
        !self.implicit && self.from_fifo == 0
    }
}

/// A held slot. Dropping it gives the slot back.
pub struct Token {
    jobserver: Arc<Jobserver>,
    implicit: bool,
}

impl Jobserver {
    /// A jobserver of `threads` slots whose children inherit its fds.
    pub fn create(dir: &Path, threads: u32) -> io::Result<Arc<Self>> {
        let inherit = |path: &Path| Ok(Some(inheritable_pair(path)?));
        Self::build(dir, threads, inherit)
    }

    /// A jobserver of `threads` slots that clients reach by path only.
    pub fn create_by_path(dir: &Path, threads: u32) -> io::Result<Arc<Self>> {
        Self::build(dir, threads, |_| Ok(None))
    }

    fn build(
        dir: &Path,
        threads: u32,
        inherit: impl FnOnce(&Path) -> io::Result<Option<(OwnedFd, OwnedFd)>>,
    ) -> io::Result<Arc<Self>> {
        let path = dir.join("jobserver.fifo");
        let fifo = new_fifo(&path)?;
        let inherited = inherit(&path)?;
        let tokens = threads.saturating_sub(1);
        (&fifo).write_all(&vec![b'+'; tokens as usize])?;
        Ok(Arc::new(Jobserver {
            path,
            fifo,
            inherited,
            tokens,
            held: Mutex::default(),
            #[cfg(test)]
            on_release: Mutex::default(),
        }))
    }

    /// Blocks until a slot is free.
    pub fn acquire(self: &Arc<Self>) -> io::Result<Token> {
        loop {
            if let Some(implicit) = self.try_take()? {
                return Ok(Token {
                    jobserver: Arc::clone(self),
                    implicit,
                });
            }
            self.wait_for_token()?;
        }
    }

    #[cfg(test)]
    pub(crate) fn on_release_for_test(&self, hook: impl FnOnce() + Send + 'static) {
        *self.on_release.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(hook));
    }

    /// The implicit slot if free, else a token from the FIFO if one is
    /// there. `Some(true)` is the implicit slot.
    fn try_take(&self) -> io::Result<Option<bool>> {
        let mut held = self.lock_held();
        if !held.implicit {
            held.implicit = true;
            return Ok(Some(true));
        }
        let mut byte = [0u8; 1];
        match (&self.fifo).read(&mut byte) {
            Ok(1) => {
                held.from_fifo += 1;
                Ok(Some(false))
            }
            Ok(_) => Err(io::ErrorKind::UnexpectedEof.into()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    fn wait_for_token(&self) -> io::Result<()> {
        let mut fds = [PollFd::new(&self.fifo, PollFlags::IN)];
        match poll(&mut fds, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The value for `MAKEFLAGS` and `CARGO_MAKEFLAGS`.
    pub fn makeflags(&self) -> String {
        makeflags(self.inherited.as_ref(), &self.path)
    }

    fn release(&self, implicit: bool) {
        #[cfg(test)]
        if let Some(hook) = self
            .on_release
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            hook();
        }
        let mut held = self.lock_held();
        match implicit {
            true => held.implicit = false,
            false => {
                held.from_fifo -= 1;
                self.put_back(1);
            }
        }
        if held.none() {
            self.refill();
        }
    }

    /// Called with nothing held, so no process runs and every token is in
    /// the FIFO unless a killed process took it with it.
    fn refill(&self) {
        let present = match rustix::io::ioctl_fionread(&self.fifo) {
            Ok(n) => u32::try_from(n).unwrap_or(u32::MAX),
            Err(e) => return eprintln!("xcom: worker: cannot count jobserver tokens: {e}"),
        };
        let missing = self.tokens.saturating_sub(present);
        if missing > 0 {
            eprintln!(
                "xcom: worker: {missing} jobserver token(s) left with a killed process; returned"
            );
            self.put_back(missing);
        }
    }

    fn put_back(&self, count: u32) {
        if let Err(e) = (&self.fifo).write_all(&vec![b'+'; count as usize]) {
            eprintln!("xcom: worker: cannot return a jobserver token: {e}");
        }
    }

    fn lock_held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        self.jobserver.release(self.implicit);
    }
}

/// The fifo form comes last because the jobserver crate takes the last auth
/// option it finds.
fn makeflags(inherited: Option<&(OwnedFd, OwnedFd)>, path: &Path) -> String {
    let fds = inherited.map_or_else(String::new, |(r, w)| {
        format!(" --jobserver-fds={},{}", r.as_raw_fd(), w.as_raw_fd())
    });
    format!("-j{fds} --jobserver-auth=fifo:{}", path.display())
}

fn new_fifo(path: &Path) -> io::Result<File> {
    mkfifoat(CWD, path, Mode::from_raw_mode(0o600))?;
    let fifo = OpenOptions::new().read(true).write(true).open(path)?;
    let flags = rustix::fs::fcntl_getfl(&fifo)?;
    rustix::fs::fcntl_setfl(&fifo, flags | OFlags::NONBLOCK)?;
    Ok(fifo)
}

fn inheritable_pair(path: &Path) -> io::Result<(OwnedFd, OwnedFd)> {
    Ok((open_inheritable(path)?, open_inheritable(path)?))
}

/// The one jobserver every cargo of a run shares: a token for each slot of
/// home and of each live worker. A lost worker's slots are retired as cargo
/// returns tokens.
pub struct SharedJobserver {
    path: PathBuf,
    fifo: File,
    inherited: (OwnedFd, OwnedFd),
}

impl SharedJobserver {
    pub fn create(dir: &Path, slots: u32) -> io::Result<Self> {
        let path = dir.join("shared.fifo");
        let fifo = new_fifo(&path)?;
        let inherited = inheritable_pair(&path)?;
        (&fifo).write_all(&vec![b'+'; slots as usize])?;
        Ok(SharedJobserver {
            path,
            fifo,
            inherited,
        })
    }

    pub fn makeflags(&self) -> String {
        makeflags(Some(&self.inherited), &self.path)
    }

    /// Tokens in the FIFO now, which no client holds.
    pub fn available(&self) -> u32 {
        rustix::io::ioctl_fionread(&self.fifo).map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// Adds up to `slots` tokens to the FIFO for a worker that joined mid-run,
    /// returning how many tokens were actually written.
    pub fn add(&self, slots: u32) -> u32 {
        if slots == 0 {
            return 0;
        }
        let buf = vec![b'+'; slots as usize];
        let mut written = 0usize;
        while written < buf.len() {
            match (&self.fifo).write(&buf[written..]) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!(
                        "xcom: cannot add jobserver tokens for a new worker ({written}/{slots} added): {e}"
                    );
                    break;
                }
            }
        }
        written as u32
    }

    /// Takes `slots` tokens out for good, each as it comes back: a client
    /// that holds one keeps it until it is done, and a thread waits for it.
    pub fn retire(&self, slots: u32) {
        if slots == 0 {
            return;
        }
        let path = self.path.clone();
        std::thread::spawn(move || {
            let Ok(mut fifo) = OpenOptions::new().read(true).write(true).open(&path) else {
                return;
            };
            let mut byte = [0u8; 1];
            for _ in 0..slots {
                if fifo.read_exact(&mut byte).is_err() {
                    return;
                }
            }
        });
    }

    /// Fills the non-blocking FIFO until no more bytes fit, returning how many
    /// filler bytes were written.
    #[cfg(test)]
    pub(crate) fn fill_for_test(&self) -> usize {
        let mut total = 0;
        for chunk in [&[b'+'; 4096][..], &[b'+'; 1][..]] {
            loop {
                match (&self.fifo).write(chunk) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("unexpected fifo write error: {e}"),
                }
            }
        }
        total
    }

    /// Reads `count` filler bytes back out of the FIFO.
    #[cfg(test)]
    pub(crate) fn drain_for_test(&self, mut count: usize) {
        let mut buf = [0u8; 4096];
        while count > 0 {
            let want = count.min(buf.len());
            match (&self.fifo).read(&mut buf[..want]) {
                Ok(0) => panic!("fifo empty with {count} bytes left"),
                Ok(n) => count -= n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("unexpected fifo read error: {e}"),
            }
        }
    }
}

fn open_inheritable(path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::RDWR; // No CLOEXEC: children inherit it.
    Ok(rustix::fs::open(path, flags, Mode::empty())?)
}

/// Replaces home's jobserver variables with this box's.
pub fn rewrite_env(env: Vec<(OsString, OsString)>, makeflags: &str) -> Vec<(OsString, OsString)> {
    let is_jobserver_var = |k: &OsString| JOBSERVER_VARS.iter().any(|v| k == v);
    let mut out: Vec<_> = env
        .into_iter()
        .filter(|(k, _)| !is_jobserver_var(k))
        .collect();
    out.push(("CARGO_MAKEFLAGS".into(), makeflags.into()));
    out.push(("MAKEFLAGS".into(), makeflags.into()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn rewrite_replaces_home_jobserver() {
        let env = vec![
            ("PATH".into(), "/bin".into()),
            (
                "CARGO_MAKEFLAGS".into(),
                "-j --jobserver-fds=3,4 --jobserver-auth=3,4".into(),
            ),
            ("MFLAGS".into(), "-j".into()),
        ];
        let out = rewrite_env(env, "-j --jobserver-auth=fifo:/x");
        let want: Vec<(OsString, OsString)> = vec![
            ("PATH".into(), "/bin".into()),
            (
                "CARGO_MAKEFLAGS".into(),
                "-j --jobserver-auth=fifo:/x".into(),
            ),
            ("MAKEFLAGS".into(), "-j --jobserver-auth=fifo:/x".into()),
        ];
        assert_eq!(out, want);
    }

    #[test]
    fn tokens_bound_concurrency_to_the_thread_count() {
        let dir = PrivateDir::create("test-js").unwrap();
        let js = Jobserver::create(dir.path(), 3).unwrap();
        let held: Vec<Token> = (0..3).map(|_| js.acquire().unwrap()).collect();
        let (tx, rx) = mpsc::channel();
        let js2 = Arc::clone(&js);
        std::thread::spawn(move || tx.send(js2.acquire().map(|_| ())).unwrap());
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a 4th token appeared"
        );
        drop(held);
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap().is_ok());
    }

    /// A child that takes a token and is killed before it writes it back.
    fn leak_one(js: &Jobserver) {
        let mut child_end = OpenOptions::new().read(true).open(&js.path).unwrap();
        let mut byte = [0u8; 1];
        child_end.read_exact(&mut byte).unwrap();
    }

    #[test]
    fn tokens_a_killed_process_held_return_once_nothing_runs() {
        let dir = PrivateDir::create("test-js").unwrap();
        let js = Jobserver::create(dir.path(), 3).unwrap();
        let first = js.acquire().unwrap();
        leak_one(&js);
        let second = js.acquire().unwrap();
        assert!(
            js.try_take().unwrap().is_none(),
            "a leaked token came back early"
        );
        drop((first, second));
        let held: Vec<Token> = (0..3).map(|_| js.acquire().unwrap()).collect();
        assert!(js.try_take().unwrap().is_none(), "a 4th token appeared");
        drop(held);
        assert_eq!(rustix::io::ioctl_fionread(&js.fifo).unwrap(), 2);
    }

    #[test]
    fn makeflags_names_the_fifo_last() {
        let dir = PrivateDir::create("test-js").unwrap();
        let js = Jobserver::create(dir.path(), 2).unwrap();
        let flags = js.makeflags();
        assert!(flags.starts_with("-j --jobserver-fds="), "{flags}");
        assert!(flags.ends_with(&format!("--jobserver-auth=fifo:{}", js.path.display())));
    }

    #[test]
    fn a_jobserver_reached_by_path_names_no_fds() {
        let dir = PrivateDir::create("test-js").unwrap();
        let js = Jobserver::create_by_path(dir.path(), 4).unwrap();
        let want = format!("-j --jobserver-auth=fifo:{}", js.path.display());
        assert_eq!(js.makeflags(), want);
        let held: Vec<Token> = (0..4).map(|_| js.acquire().unwrap()).collect();
        assert!(js.try_take().unwrap().is_none(), "a 5th slot appeared");
        drop(held);
    }

    #[test]
    fn the_shared_jobserver_holds_every_slot_and_retires_a_lost_workers() {
        let dir = PrivateDir::create("test-js").unwrap();
        let shared = SharedJobserver::create(dir.path(), 5).unwrap();
        assert_eq!(shared.available(), 5);
        assert!(shared.makeflags().contains("--jobserver-fds="));
        // A client holds two tokens when the worker with 3 slots is lost.
        let mut client = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&shared.path)
            .unwrap();
        let mut two = [0u8; 2];
        client.read_exact(&mut two).unwrap();
        shared.retire(3);
        let settle = |want: u32| {
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while shared.available() != want && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            shared.available()
        };
        // The 3 tokens in the FIFO are retired at once; none is left over.
        assert_eq!(settle(0), 0);
        // The client's two come back, and the retiring thread has nothing
        // left to take, so both stay.
        client.write_all(&two).unwrap();
        assert_eq!(settle(2), 2);
        assert_eq!(shared.add(4), 4);
        assert_eq!(shared.available(), 6);
    }

    #[test]
    fn add_counts_only_tokens_actually_written_to_a_full_fifo() {
        let dir = PrivateDir::create("test-js-full").unwrap();
        let shared = SharedJobserver::create(dir.path(), 4).unwrap();
        let filler = shared.fill_for_test();
        assert_eq!(shared.add(4), 0);
        shared.drain_for_test(filler);
        assert_eq!(shared.available(), 4);
        shared.retire(0);
        assert_eq!(shared.available(), 4);
    }
}
