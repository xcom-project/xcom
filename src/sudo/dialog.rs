//! The dialog that asks the person for their password, showing the exact
//! command: zenity, else kdialog, on Linux with a display; osascript on
//! macOS.

use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

use crate::shell;

const TITLE: &str = "xcom sudo";

/// A password, wiped from memory when dropped.
pub struct Secret(pub Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        for byte in self.0.iter_mut() {
            // A volatile write is not optimised away as a dead store.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

pub enum Answer {
    Password(Secret),
    Cancelled,
    Unavailable(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zenity,
    Kdialog,
    Osascript,
}

pub struct Dialog {
    program: PathBuf,
    kind: Kind,
}

impl Dialog {
    /// macOS asks through osascript; Linux through zenity, else kdialog,
    /// and only with a display to show them on.
    pub fn find() -> Option<Dialog> {
        let kinds: &[Kind] = match cfg!(target_os = "macos") {
            true => &[Kind::Osascript],
            false if has_display() => &[Kind::Zenity, Kind::Kdialog],
            false => &[],
        };
        kinds
            .iter()
            .find_map(|&kind| shell::find(kind.program()).map(|program| Dialog { program, kind }))
    }

    pub fn ask(&self, shown: &str) -> Answer {
        let output = Command::new(&self.program)
            .args(self.kind.args(&prompt(shown)))
            .stdin(Stdio::null())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(e) => {
                return Answer::Unavailable(format!("cannot start {}: {e}", self.kind.program()))
            }
        };
        let mut answer = Secret(output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        match output.status {
            s if s.success() => {
                if answer.0.last() == Some(&b'\n') {
                    answer.0.pop();
                }
                Answer::Password(answer)
            }
            s if self.kind.cancelled(s, &stderr) => Answer::Cancelled,
            _ => Answer::Unavailable(format!(
                "the {} dialog failed: {}",
                self.kind.program(),
                stderr.trim()
            )),
        }
    }
}

impl Kind {
    fn program(self) -> &'static str {
        match self {
            Kind::Zenity => "zenity",
            Kind::Kdialog => "kdialog",
            Kind::Osascript => "osascript",
        }
    }

    /// The dialog's argv for `text`, which it shows as written.
    fn args(self, text: &str) -> Vec<String> {
        let owned = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        match self {
            Kind::Zenity => {
                let mut args = owned(&["--entry", "--hide-text", "--title", TITLE, "--text"]);
                args.push(zenity_text(text));
                args
            }
            Kind::Kdialog => {
                let mut args = owned(&["--title", TITLE, "--password"]);
                args.push(text.to_string());
                args
            }
            Kind::Osascript => {
                let mut args = owned(&[
                    "-e",
                    "on run argv",
                    "-e",
                    OSASCRIPT_DIALOG,
                    "-e",
                    "return text returned of result",
                    "-e",
                    "end run",
                ]);
                args.push(text.to_string());
                args
            }
        }
    }

    /// zenity and kdialog exit 1 for Cancel, and also when they cannot
    /// open the display, which they then say on stderr; osascript reports
    /// error -128 for Cancel.
    fn cancelled(self, status: ExitStatus, stderr: &str) -> bool {
        match self {
            Kind::Zenity | Kind::Kdialog => status.code() == Some(1) && !display_failed(stderr),
            Kind::Osascript => stderr.contains("(-128)"),
        }
    }
}

/// The command reaches the script as an argument, never as script text.
const OSASCRIPT_DIALOG: &str = "display dialog (item 1 of argv) with title \"xcom sudo\" \
    default answer \"\" with hidden answer with icon caution \
    buttons {\"Cancel\", \"Run as root\"} default button \"Run as root\" cancel button \"Cancel\"";

/// The first line has no markup, so a dialog that guesses between plain
/// and rich text (kdialog) takes the whole text as plain.
fn prompt(shown: &str) -> String {
    format!(
        "An agent asks to run this command as root:\n\n{shown}\n\n\
         Your password goes to sudo for this one command."
    )
}

/// zenity reads backslash escapes in `--text`, and takes `_` as the mark of
/// a keyboard shortcut; doubling each shows them as written.
fn zenity_text(text: &str) -> String {
    text.replace('\\', r"\\").replace('_', "__")
}

fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
}

/// GTK says "cannot open display" (GTK 3) or "Failed to open display"
/// (GTK 4); Qt says "could not connect to display".
fn display_failed(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "cannot open display",
        "failed to open display",
        "could not connect to display",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zenity_text_survives_its_escapes_and_shortcuts() {
        assert_eq!(zenity_text(r"a_b \n c"), r"a__b \\n c");
    }

    #[test]
    fn osascript_gets_the_command_as_an_argument_not_as_script() {
        let args = Kind::Osascript.args("rm -rf \"/\" & say hi");
        assert_eq!(
            args.last().map(String::as_str),
            Some("rm -rf \"/\" & say hi")
        );
        assert!(args[..args.len() - 1].iter().all(|a| !a.contains("say hi")));
        assert!(args.iter().any(|a| a.contains("with hidden answer")));
    }

    /// The osascript path runs on macOS only; here a fake osascript stands
    /// in for it, answering as the real one does on OK and on Cancel.
    #[test]
    fn osascript_answers_with_the_password_or_cancels() {
        let dir = crate::private_dir::PrivateDir::create("sudo-osascript").unwrap();
        let fake = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Dialog {
                program: path,
                kind: Kind::Osascript,
            }
        };
        let ok = fake("ok", "printf 'pw\\n'");
        assert!(matches!(ok.ask("true"), Answer::Password(Secret(ref p)) if p == b"pw"));
        let cancel = fake(
            "cancel",
            "echo '0:1: execution error: User canceled. (-128)' >&2; exit 1",
        );
        assert!(matches!(cancel.ask("true"), Answer::Cancelled));
        let broken = fake("broken", "echo 'no GUI session' >&2; exit 1");
        assert!(matches!(broken.ask("true"), Answer::Unavailable(why) if why.contains("no GUI")));
    }

    #[test]
    fn a_display_error_is_no_cancel() {
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .status()
            .unwrap();
        let gtk = "(zenity:7): Gtk-WARNING **: 10:00:00.000: cannot open display: :9";
        assert!(!Kind::Zenity.cancelled(status, gtk));
        assert!(Kind::Zenity.cancelled(status, ""));
        assert!(!Kind::Kdialog.cancelled(status, "qt.qpa.xcb: could not connect to display :9"));
    }
}
