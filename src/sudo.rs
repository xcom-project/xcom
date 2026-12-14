//! `xcom sudo -- COMMAND`: one command as root, for an agent session that
//! has no terminal of its own. It runs `sudo -A -k -- COMMAND`: `-k` makes
//! sudo ignore any cached login and cache none, and `-A` makes sudo ask
//! its askpass program, which is this xcom, for the password. That helper
//! shows a dialog with the exact command and prints the password to sudo
//! on a pipe, so the password is never on disk, in the environment, in
//! argv, in a log, or on the command's stdin. One approval runs one
//! command, given to sudo as argv, never through a shell.
//!
//! sudo closes every descriptor above stderr before it starts the helper,
//! and ignores the helper's exit status. The helper tells this process why
//! it gave no password through a file in a private directory that both
//! can reach.

pub mod dialog;

use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use crate::private_dir::{self, PrivateDir};
use crate::shell;
use dialog::{Answer, Dialog};

/// Nothing ran, and the person runs the printed line in a terminal of
/// their own (EX_TEMPFAIL): no dialog could show the command.
pub const IN_OWN_TERMINAL: i32 = 75;
/// The person cancelled the dialog, or sudo refused the password
/// (EX_NOPERM): nothing ran.
pub const NOT_APPROVED: i32 = 77;
/// xcom failed before the command could run.
pub const FAILED: i32 = 125;

/// The longest command a dialog shows, in characters. A longer one is
/// refused rather than cut, since a cut would hide part of what runs.
pub const MAX_SHOWN: usize = 1000;

/// Names the running `xcom sudo` that set it: `TOKEN:DIR`. The helper acts
/// only when DIR is a private directory of this user holding TOKEN.
const ASKPASS_ENV: &str = "XCOM_SUDO_ASKPASS";
/// The command as the dialog shows it.
const COMMAND_ENV: &str = "XCOM_SUDO_COMMAND";

/// Runs `command` as root and returns its exit code, or one of the codes
/// above when it did not run. Every case where it did not run ends with a
/// line that starts `xcom sudo: nothing ran`.
pub fn run(command: &[String]) -> i32 {
    let shown = shell::quote(command);
    let ready = shell::find("sudo")
        .ok_or_else(|| "sudo is not on PATH".to_string())
        .and_then(|sudo| Ok((sudo, own_path()?, Session::open()?)));
    let (sudo, xcom, session) = match ready {
        Ok(ready) => ready,
        Err(why) => return nothing_ran(&why, FAILED),
    };
    let status = Command::new(sudo)
        .args(["-A", "-k", "--"])
        .args(command)
        .env("SUDO_ASKPASS", xcom)
        .env(ASKPASS_ENV, session.marker())
        .env(COMMAND_ENV, &shown)
        .status();
    match session.outcome() {
        Some(Outcome::Cancelled) => nothing_ran("the dialog was cancelled", NOT_APPROVED),
        Some(Outcome::Refused) => nothing_ran("sudo did not accept the password", NOT_APPROVED),
        Some(Outcome::NoDialog(why)) => in_own_terminal(&why, &shown),
        None => exit_code(status),
    }
}

/// This xcom as an absolute path, for SUDO_ASKPASS.
fn own_path() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|e| format!("cannot find xcom's own program: {e}"))
}

fn nothing_ran(why: &str, code: i32) -> i32 {
    eprintln!("xcom sudo: nothing ran: {why}");
    code
}

fn in_own_terminal(why: &str, shown: &str) -> i32 {
    eprintln!("xcom sudo: nothing ran: {why}. Run this in your own terminal:\n  sudo {shown}");
    IN_OWN_TERMINAL
}

fn exit_code(status: std::io::Result<ExitStatus>) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(FAILED),
        Err(e) => nothing_ran(&format!("cannot start sudo: {e}"), FAILED),
    }
}

/// When sudo started this process as its askpass, `xcom PROMPT` with the
/// marker of a running `xcom sudo`: answers sudo and returns the exit code.
/// `None` for any other start.
pub fn as_askpass(args: &[OsString]) -> Option<i32> {
    let marker = std::env::var_os(ASKPASS_ENV)?;
    (args.len() == 2).then(|| askpass(&marker))
}

/// Shows the dialog once. A second call from the same sudo means sudo
/// refused the first password: it is not asked again.
fn askpass(marker: &OsStr) -> i32 {
    let Some(session) = Session::find(marker) else {
        eprintln!("xcom: {ASKPASS_ENV} names no running xcom sudo; no password given");
        return 1;
    };
    if !session.first_ask() {
        return session.record(&Outcome::Refused);
    }
    let shown = std::env::var(COMMAND_ENV).unwrap_or_default();
    let count = shown.chars().count();
    if count > MAX_SHOWN {
        let why = format!(
            "the command is too long to show in a dialog ({count} characters, at most {MAX_SHOWN})"
        );
        return session.record(&Outcome::NoDialog(why));
    }
    let answer = match Dialog::find() {
        Some(dialog) => dialog.ask(&shown),
        None => Answer::Unavailable(
            "no dialog can ask for the password here: it needs zenity or kdialog with DISPLAY \
             or WAYLAND_DISPLAY set, or osascript on macOS"
                .into(),
        ),
    };
    match answer {
        Answer::Password(password) => give(&password),
        Answer::Cancelled => session.record(&Outcome::Cancelled),
        Answer::Unavailable(why) => session.record(&Outcome::NoDialog(why)),
    }
}

/// The password, on stdout, which sudo reads through a pipe.
fn give(password: &dialog::Secret) -> i32 {
    let mut out = std::io::stdout().lock();
    let written = out
        .write_all(&password.0)
        .and_then(|()| out.write_all(b"\n"))
        .and_then(|()| out.flush());
    match written {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

/// Why the helper gave sudo no password. sudo then runs nothing.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Cancelled,
    Refused,
    NoDialog(String),
}

impl Outcome {
    fn text(&self) -> String {
        match self {
            Outcome::Cancelled => "cancelled".into(),
            Outcome::Refused => "refused".into(),
            Outcome::NoDialog(why) => format!("no-dialog\n{why}"),
        }
    }

    fn parse(text: &str) -> Option<Outcome> {
        match text.split_once('\n') {
            Some(("no-dialog", why)) => Some(Outcome::NoDialog(why.into())),
            _ if text == "cancelled" => Some(Outcome::Cancelled),
            _ if text == "refused" => Some(Outcome::Refused),
            _ => None,
        }
    }
}

/// The private directory one `xcom sudo` shares with its helper.
struct Session {
    dir: PathBuf,
    token: String,
    _owned: Option<PrivateDir>,
}

const TOKEN_FILE: &str = "token";
const ASKED_FILE: &str = "asked";
const OUTCOME_FILE: &str = "outcome";

impl Session {
    fn open() -> Result<Session, String> {
        let made = PrivateDir::create("sudo").and_then(|dir| {
            let token = private_dir::random_hex()?;
            write_new(&dir.path().join(TOKEN_FILE), token.as_bytes())?;
            Ok((dir, token))
        });
        let (dir, token) = made.map_err(|e| format!("cannot make a private directory: {e}"))?;
        Ok(Session {
            dir: dir.path().to_path_buf(),
            token,
            _owned: Some(dir),
        })
    }

    fn marker(&self) -> OsString {
        let mut marker = OsString::from(format!("{}:", self.token));
        marker.push(&self.dir);
        marker
    }

    /// The session a marker names, if its directory is this user's alone
    /// and holds the marker's token.
    fn find(marker: &OsStr) -> Option<Session> {
        let marker = marker.to_str()?;
        let (token, dir) = marker.split_once(':')?;
        let dir = PathBuf::from(dir);
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        let mine = meta.uid() == rustix::process::geteuid().as_raw();
        let private = meta.is_dir() && meta.mode() & 0o077 == 0;
        let held = std::fs::read_to_string(dir.join(TOKEN_FILE)).ok()?;
        (mine && private && !token.is_empty() && held == token).then(|| Session {
            dir,
            token: token.into(),
            _owned: None,
        })
    }

    /// True for the first ask of this session only.
    fn first_ask(&self) -> bool {
        write_new(&self.dir.join(ASKED_FILE), b"").is_ok()
    }

    /// Records why no password was given, and returns the helper's code.
    fn record(&self, outcome: &Outcome) -> i32 {
        let path = self.dir.join(OUTCOME_FILE);
        let _ = std::fs::remove_file(&path);
        let _ = write_new(&path, outcome.text().as_bytes());
        1
    }

    fn outcome(&self) -> Option<Outcome> {
        Outcome::parse(&std::fs::read_to_string(self.dir.join(OUTCOME_FILE)).ok()?)
    }
}

/// A new file of mode 0600 that no link or earlier file can stand in for.
fn write_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_reads_back_as_written() {
        let outcomes = [
            Outcome::Cancelled,
            Outcome::Refused,
            Outcome::NoDialog("no display".into()),
        ];
        for outcome in outcomes {
            assert_eq!(Outcome::parse(&outcome.text()), Some(outcome));
        }
        assert_eq!(Outcome::parse("garbage"), None);
    }

    #[test]
    fn a_marker_names_its_session_and_no_other() {
        let session = Session::open().unwrap();
        let found = Session::find(&session.marker()).unwrap();
        assert_eq!(found.dir, session.dir);
        let forged = format!("{}:{}", "0".repeat(32), session.dir.display());
        assert!(Session::find(OsStr::new(&forged)).is_none());
        assert!(Session::find(OsStr::new("forged")).is_none());
        assert!(Session::find(OsStr::new(":/tmp")).is_none());
    }

    #[test]
    fn only_the_first_ask_of_a_session_shows_a_dialog() {
        let session = Session::open().unwrap();
        assert!(session.first_ask());
        assert!(!session.first_ask());
        assert_eq!(session.outcome(), None);
        session.record(&Outcome::Refused);
        assert_eq!(session.outcome(), Some(Outcome::Refused));
    }
}
