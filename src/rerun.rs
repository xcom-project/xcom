//! A placed process whose worker was lost runs again at home (design rule 6).
//! Cargo has already read part of its output, so each stream of the rerun
//! drops the bytes the stub forwarded, after checking that the rerun wrote
//! the same bytes first.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::signals;
use crate::stub::XCOM_FAILED;

/// What the stub forwarded to cargo from the lost process, per stream.
#[derive(Debug, Default)]
pub struct Forwarded {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// One output stream of the rerun, held against what cargo already has.
pub struct Replay {
    seen: Vec<u8>,
    matched: usize,
}

/// The rerun's output differs from what cargo already has, at byte `at`.
#[derive(Debug, PartialEq, Eq)]
pub struct Diverged {
    pub at: usize,
}

impl Replay {
    pub fn new(seen: Vec<u8>) -> Self {
        Replay { seen, matched: 0 }
    }

    /// The part of `chunk` that cargo has not seen yet.
    pub fn pass<'a>(&mut self, chunk: &'a [u8]) -> Result<&'a [u8], Diverged> {
        let left = &self.seen[self.matched..];
        let n = left.len().min(chunk.len());
        if let Some(i) = (0..n).find(|&i| chunk[i] != left[i]) {
            return Err(Diverged {
                at: self.matched + i,
            });
        }
        self.matched += n;
        Ok(&chunk[n..])
    }

    /// The stream has ended. A rerun that wrote less than cargo has
    /// leaves bytes cargo saw that the rerun never wrote.
    pub fn finish(&self) -> Result<(), Diverged> {
        match self.matched < self.seen.len() {
            true => Err(Diverged { at: self.matched }),
            false => Ok(()),
        }
    }
}

/// Points `command` at home's jobserver, replacing the one cargo shares.
/// An empty `makeflags` leaves the environment as it is.
pub fn use_jobserver(command: &mut Command, makeflags: &str) {
    if makeflags.is_empty() {
        return;
    }
    command
        .env("CARGO_MAKEFLAGS", makeflags)
        .env("MAKEFLAGS", makeflags)
        .env_remove("MFLAGS");
}

/// A process to run again at home.
pub struct HomeRerun<'a> {
    pub argv: &'a [OsString],
    /// Home's jobserver, as a home placement gets it; empty for none.
    pub jobserver: &'a str,
    pub forwarded: Forwarded,
    /// Holds the rerun's pid while it runs, so the stub can pass signals on.
    pub running: &'a AtomicU32,
}

/// Runs the process at home as `exec` would, with its output past what was
/// forwarded. Returns the exit code to use; a death by signal is raised again.
pub fn run(rerun: HomeRerun) -> i32 {
    let HomeRerun {
        argv,
        jobserver,
        forwarded,
        running,
    } = rerun;
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    use_jobserver(&mut command, jobserver);
    let spawned = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return cannot_run(&argv[0], &e),
    };
    running.store(child.id(), Ordering::SeqCst);
    let out = child.stdout.take().map(|from| {
        let to = Replayed::new(forwarded.stdout, io::stdout());
        std::thread::spawn(move || to.copy_from(from))
    });
    let err = child.stderr.take().map(|from| {
        let to = Replayed::new(forwarded.stderr, io::stderr());
        std::thread::spawn(move || to.copy_from(from))
    });
    let status = child.wait();
    running.store(0, Ordering::SeqCst);
    let verdicts = [("stdout", out), ("stderr", err)].map(|(name, t)| (name, joined(t)));
    if let Some((name, Diverged { at })) = first_divergence(verdicts) {
        eprintln!(
            "xcom: the rerun at home of {} wrote other {name} than the lost worker had \
             sent (first difference at byte {at}); failing so cargo never reads corrupt output",
            argv[0].to_string_lossy()
        );
        return XCOM_FAILED;
    }
    match status {
        Ok(status) => code_of(status),
        Err(e) => {
            eprintln!("xcom: cannot wait for the rerun at home: {e}");
            XCOM_FAILED
        }
    }
}

fn joined(thread: Option<std::thread::JoinHandle<Result<(), Diverged>>>) -> Result<(), Diverged> {
    match thread.map(std::thread::JoinHandle::join) {
        Some(Ok(verdict)) => verdict,
        // A panicked copier wrote an unknown amount: treat it as corrupt.
        Some(Err(_)) => Err(Diverged { at: 0 }),
        None => Ok(()),
    }
}

fn first_divergence(
    verdicts: [(&'static str, Result<(), Diverged>); 2],
) -> Option<(&'static str, Diverged)> {
    verdicts
        .into_iter()
        .find_map(|(name, verdict)| verdict.err().map(|d| (name, d)))
}

/// One stream of the rerun on its way to cargo.
struct Replayed<W> {
    replay: Replay,
    to: W,
}

impl<W: Write> Replayed<W> {
    fn new(seen: Vec<u8>, to: W) -> Self {
        Replayed {
            replay: Replay::new(seen),
            to,
        }
    }

    /// Copies `from` past the replayed prefix. After a divergence it writes
    /// nothing more but still drains `from`, so the process can finish.
    fn copy_from(mut self, mut from: impl Read) -> Result<(), Diverged> {
        let mut buf = vec![0u8; 64 * 1024];
        let mut verdict = Ok(());
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if verdict.is_ok() {
                verdict = self.replay.pass(&buf[..n]).map(|fresh| {
                    // A reader that has gone away must not stop the rerun.
                    let _ = self.to.write_all(fresh).and_then(|()| self.to.flush());
                });
            }
        }
        verdict.and_then(|()| self.replay.finish())
    }
}

fn code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signo)) => signals::reraise(signo),
        (None, None) => XCOM_FAILED,
    }
}

fn cannot_run(program: &OsString, e: &io::Error) -> i32 {
    eprintln!("xcom: cannot run {program:?} at home: {e}");
    match e.kind() {
        io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `chunks` through a replay of `seen`; what reaches cargo.
    fn replay(seen: &[u8], chunks: &[&[u8]]) -> Result<Vec<u8>, Diverged> {
        let mut replay = Replay::new(seen.to_vec());
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(replay.pass(chunk)?);
        }
        replay.finish()?;
        Ok(out)
    }

    #[test]
    fn an_equal_prefix_is_dropped_once() {
        assert_eq!(replay(b"abc", &[b"abc"]), Ok(vec![]));
        assert_eq!(replay(b"abc", &[b"a", b"bc"]), Ok(vec![]));
        assert_eq!(replay(b"", &[b"abc"]), Ok(b"abc".to_vec()));
    }

    #[test]
    fn a_longer_rerun_passes_only_the_new_bytes() {
        assert_eq!(replay(b"ab", &[b"abcd"]), Ok(b"cd".to_vec()));
        assert_eq!(replay(b"ab", &[b"a", b"bc", b"d"]), Ok(b"cd".to_vec()));
    }

    #[test]
    fn a_shorter_rerun_diverges_where_it_ends() {
        assert_eq!(replay(b"abcd", &[b"ab"]), Err(Diverged { at: 2 }));
        assert_eq!(replay(b"abcd", &[]), Err(Diverged { at: 0 }));
    }

    #[test]
    fn a_differing_rerun_diverges_at_the_first_difference() {
        assert_eq!(replay(b"abcd", &[b"abXd"]), Err(Diverged { at: 2 }));
        assert_eq!(replay(b"abcd", &[b"ab", b"Xd"]), Err(Diverged { at: 2 }));
    }

    #[test]
    fn a_divergence_writes_nothing_more_and_drains() {
        let mut to = Vec::new();
        let from: &[u8] = b"abX-then-more";
        let verdict = Replayed::new(b"abc".to_vec(), &mut to).copy_from(from);
        assert_eq!(verdict, Err(Diverged { at: 2 }));
        assert!(to.is_empty());
    }

    #[test]
    fn a_differing_rerun_exits_125() {
        let argv: Vec<OsString> = ["/bin/sh", "-c", "printf other"].map(Into::into).into();
        let forwarded = Forwarded {
            stdout: b"remote".to_vec(),
            stderr: vec![],
        };
        assert_eq!(run(rerun_of(&argv, forwarded)), XCOM_FAILED);
    }

    #[test]
    fn a_matching_rerun_exits_with_its_own_code() {
        let argv: Vec<OsString> = ["/bin/sh", "-c", "printf same; exit 3"]
            .map(Into::into)
            .into();
        let forwarded = Forwarded {
            stdout: b"sa".to_vec(),
            stderr: vec![],
        };
        assert_eq!(run(rerun_of(&argv, forwarded)), 3);
    }

    fn rerun_of(argv: &[OsString], forwarded: Forwarded) -> HomeRerun<'_> {
        static RUNNING: AtomicU32 = AtomicU32::new(0);
        HomeRerun {
            argv,
            jobserver: "",
            forwarded,
            running: &RUNNING,
        }
    }
}
