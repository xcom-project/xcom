#![cfg(target_os = "linux")]
//! `xcom sudo -- COMMAND`: one command as root after the person approves
//! it in a dialog. `sudo`, `zenity` and `kdialog` here are fakes on PATH
//! that record their argv (NUL-separated), environment and stdin.
//! `scripts/sudo-real-check.sh` runs the same cases against a real sudo.

use std::path::PathBuf;
use std::process::{Command, Output};

mod common;

use common::Scratch;

const PASSWORD: &str = "hunter2 with spaces";

/// A sudo as sudo(8) describes it, for a user whose sudoers entry needs a
/// password. Each call appends its argv, one word per `|`, as a line of
/// `sudo.calls`. Nothing is ever cached: xcom must not depend on a cache.
///
/// - `-n ...` fails with "a password is required", unless
///   `$FAKE_NOPASSWD_CMD` models a NOPASSWD rule for the command (any
///   command but `true`).
/// - `-k -S -p '' -v` reads and checks a password, and runs nothing.
/// - `-A -k -- CMD` asks `$SUDO_ASKPASS PROMPT` for the password, up to
///   three times, unless `$FAKE_NOPASSWD_CMD`. An empty answer is a cancel.
///   `$FAKE_NOT_ALLOWED` refuses CMD after a right password.
/// - Running CMD records its argv (`sudo.argv`), its environment
///   (`sudo.env`) and what it reads on stdin (`cmd.stdin`), and exits
///   `$FAKE_SUDO_EXIT`.
const FAKE_SUDO: &str = r#"for word in "$@"; do printf '%s|' "$word"; done >> "$FAKE_OUT/sudo.calls"
echo >> "$FAKE_OUT/sudo.calls"
askpass=no stdin_pw=no list=no validate=no nonint=no
while [ "$#" -gt 0 ]; do
    case "$1" in
        -A) askpass=yes ;;
        -S) stdin_pw=yes ;;
        -n) nonint=yes ;;
        -l) list=yes ;;
        -v) validate=yes ;;
        -k) ;;
        -p) shift ;;
        --) shift; break ;;
        *) break ;;
    esac
    shift
done
accepted=$(cat "$FAKE_OUT/accepted")
cmd=${1:-}
authenticate() {
    [ -n "$FAKE_NOPASSWD_CMD" ] && [ "$validate" = no ] && [ "$cmd" != true ] && return 0
    if [ "$nonint" = yes ]; then
        echo 'sudo: a password is required' >&2
        return 1
    fi
    if [ "$stdin_pw" = yes ]; then
        IFS= read -r pw
        [ "$pw" = "$accepted" ] && return 0
        echo 'sudo: 1 incorrect password attempt' >&2
        return 1
    fi
    if [ "$askpass" = yes ]; then
        [ -n "$SUDO_ASKPASS" ] || { echo 'sudo: no askpass program specified' >&2; return 1; }
        for try in 1 2 3; do
            pw=$("$SUDO_ASKPASS" "[sudo] password for tester: " 3>&- 4>&-)
            [ -n "$pw" ] || { echo 'sudo: no password was provided' >&2; return 1; }
            [ "$pw" = "$accepted" ] && return 0
            echo 'Sorry, try again.' >&2
        done
        echo 'sudo: 3 incorrect password attempts' >&2
        return 1
    fi
    echo 'sudo: a terminal is required to read the password' >&2
    return 1
}
authenticate || exit 1
[ "$validate" = yes ] && exit 0
[ "$list" = yes ] && exit 0
if [ -n "$FAKE_NOT_ALLOWED" ]; then
    echo "Sorry, user tester is not allowed to execute '$*' as root on box." >&2
    exit 1
fi
printf '%s\0' "$@" > "$FAKE_OUT/sudo.argv"
export -p > "$FAKE_OUT/sudo.env"
cat > "$FAKE_OUT/cmd.stdin"
exit "${FAKE_SUDO_EXIT:-0}"
"#;

/// A dialog that answers with the password from a file, so the password is
/// never in the test's own environment. It appends its argv to
/// `NAME.argv` and its environment to `NAME.env`, one call after another.
/// `$FAKE_CANCEL` cancels; `$FAKE_NO_DISPLAY` fails as GTK does when it
/// cannot open the display. Both exit 1, as zenity does.
const FAKE_DIALOG: &str = r#"name=${0##*/}
printf '%s\0' "$@" >> "$FAKE_OUT/$name.argv"
printf '\n' >> "$FAKE_OUT/$name.argv"
export -p >> "$FAKE_OUT/$name.env"
if [ -n "$FAKE_NO_DISPLAY" ]; then
    echo "($name:4242): Gtk-WARNING **: 10:00:00.000: cannot open display: $DISPLAY" >&2
    exit 1
fi
[ -n "$FAKE_CANCEL" ] && exit 1
cat "$FAKE_OUT/password"
"#;

struct Setup {
    scratch: Scratch,
    fakes: PathBuf,
    tools: PathBuf,
    out: PathBuf,
}

impl Setup {
    fn with(programs: &[&str]) -> Setup {
        let scratch = Scratch::new("sudo");
        let fakes = scratch.path().join("fakes");
        let out = scratch.path().join("out");
        std::fs::create_dir_all(&fakes).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("password"), format!("{PASSWORD}\n")).unwrap();
        std::fs::write(out.join("accepted"), format!("{PASSWORD}\n")).unwrap();
        for program in programs {
            let body = match *program {
                "sudo" => FAKE_SUDO,
                _ => FAKE_DIALOG,
            };
            scratch.script(&format!("fakes/{program}"), body);
        }
        let tools = scratch.tools("tools", &["cat"]);
        Setup {
            scratch,
            fakes,
            tools,
            out,
        }
    }

    fn path(&self) -> std::ffi::OsString {
        std::env::join_paths([&self.fakes, &self.tools]).unwrap()
    }

    /// `xcom sudo -- COMMAND` on a desktop: DISPLAY is set.
    fn sudo(&self, command: &[&str]) -> Command {
        let mut xcom = common::xcom(self.scratch.path());
        xcom.args(["sudo", "--"])
            .args(command)
            .env("PATH", self.path())
            .env("FAKE_OUT", &self.out)
            .env("DISPLAY", ":0")
            .env_remove("WAYLAND_DISPLAY");
        xcom
    }

    fn recorded(&self, what: &str) -> Option<String> {
        std::fs::read_to_string(self.out.join(what)).ok()
    }

    /// Each call of the fake sudo, as its words.
    fn sudo_calls(&self) -> Vec<Vec<String>> {
        let calls = self.recorded("sudo.calls").unwrap_or_default();
        calls
            .lines()
            .map(|l| l.split_terminator('|').map(String::from).collect())
            .collect()
    }

    /// The argv of the command that sudo ran, if it ran one.
    fn command_argv(&self) -> Option<Vec<String>> {
        let argv = self.recorded("sudo.argv")?;
        Some(argv.split_terminator('\0').map(String::from).collect())
    }

    /// Each call of a fake dialog, as its argv.
    fn dialog_calls(&self, program: &str) -> Vec<Vec<String>> {
        let calls = self
            .recorded(&format!("{program}.argv"))
            .unwrap_or_default();
        calls
            .split_terminator("\0\n")
            .map(|call| call.split('\0').map(String::from).collect())
            .collect()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The text zenity's entry dialog shows for `--text`: it reads backslash
/// escapes (`g_strcompress`), then a mnemonic, where `__` is one `_`.
fn zenity_shows(text: &str) -> String {
    let mut shown = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => shown.extend(chars.next()),
            '_' => {
                shown.push('_');
                chars.next();
            }
            c => shown.push(c),
        }
    }
    shown
}

fn words(w: &[&str]) -> Vec<String> {
    w.iter().map(|s| s.to_string()).collect()
}

/// The one call xcom makes: sudo asks the helper, and caches nothing.
fn the_one_call(command: &[&str]) -> Vec<Vec<String>> {
    vec![words(&[&["-A", "-k", "--"][..], command].concat())]
}

fn says_nothing_ran(out: &Output) -> bool {
    text(&out.stderr)
        .lines()
        .any(|l| l.starts_with("xcom sudo: nothing ran"))
}

const COMMAND: [&str; 3] = ["apt-get", "install", "fuse3"];

#[test]
fn an_approved_command_runs_and_the_password_goes_only_to_sudo() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out: Output = setup.sudo(&COMMAND).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));

    assert_eq!(setup.command_argv().unwrap(), COMMAND);
    assert_eq!(setup.sudo_calls(), the_one_call(&COMMAND));
    assert_eq!(setup.dialog_calls("zenity").len(), 1);
    assert_eq!(
        setup.recorded("cmd.stdin").unwrap(),
        "",
        "the command read the password"
    );
    let calls = setup.recorded("sudo.calls").unwrap();
    assert!(!calls.contains("hunter2"), "the password is in sudo's argv");
    for env in ["sudo.env", "zenity.env"] {
        let env = setup.recorded(env).unwrap();
        assert!(
            !env.contains("hunter2"),
            "the password is in an environment"
        );
    }
    let dialog = setup.dialog_calls("zenity").concat();
    assert!(dialog.iter().all(|a| !a.contains("hunter2")), "{dialog:?}");
    assert!(
        dialog
            .iter()
            .any(|a| zenity_shows(a).contains("apt-get install fuse3")),
        "the dialog does not show the command: {dialog:?}"
    );
    for stream in [&out.stdout, &out.stderr] {
        assert!(!text(stream).contains("hunter2"));
    }
}

#[test]
fn each_command_needs_its_own_approval() {
    let setup = Setup::with(&["sudo", "zenity"]);
    for _ in 0..2 {
        let out = setup.sudo(&COMMAND).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    assert_eq!(setup.dialog_calls("zenity").len(), 2);
}

#[test]
fn the_command_reads_xcoms_own_stdin() {
    use std::io::Write;
    let setup = Setup::with(&["sudo", "zenity"]);
    let mut child = setup
        .sudo(&["tee", "/etc/x"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"line\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(setup.recorded("cmd.stdin").unwrap(), "line\n");
}

#[test]
fn a_nopasswd_rule_runs_the_command_with_no_dialog() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup
        .sudo(&COMMAND)
        .env("FAKE_NOPASSWD_CMD", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(setup.dialog_calls("zenity").is_empty());
    assert_eq!(setup.command_argv().unwrap(), COMMAND);
    assert_eq!(setup.recorded("cmd.stdin").unwrap(), "");
}

#[test]
fn with_no_zenity_it_asks_through_kdialog() {
    let setup = Setup::with(&["sudo", "kdialog"]);
    let out = setup.sudo(&COMMAND).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(setup.dialog_calls("kdialog").len(), 1);
    assert_eq!(setup.command_argv().unwrap(), COMMAND);
}

#[test]
fn a_wrong_password_runs_nothing_and_is_not_asked_again() {
    let setup = Setup::with(&["sudo", "zenity"]);
    std::fs::write(setup.out.join("accepted"), "another\n").unwrap();
    let out = setup.sudo(&COMMAND).output().unwrap();
    assert_eq!(out.status.code(), Some(77), "{}", text(&out.stderr));
    assert!(setup.command_argv().is_none(), "the command ran");
    assert!(says_nothing_ran(&out), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("password"));
    assert_eq!(setup.dialog_calls("zenity").len(), 1);
}

#[test]
fn a_cancelled_dialog_runs_nothing() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup
        .sudo(&COMMAND)
        .env("FAKE_CANCEL", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(77), "{}", text(&out.stderr));
    assert!(says_nothing_ran(&out), "{}", text(&out.stderr));
    assert_eq!(setup.dialog_calls("zenity").len(), 1);
    assert!(setup.command_argv().is_none(), "sudo ran after a cancel");
}

fn prints_the_sudo_line(out: &Output, line: &str) -> bool {
    text(&out.stderr).lines().any(|l| l.trim() == line)
}

#[test]
fn with_no_display_it_prints_the_sudo_line_and_exits_75() {
    let setup = Setup::with(&["sudo", "zenity", "kdialog"]);
    let out = setup
        .sudo(&COMMAND)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{}", text(&out.stderr));
    assert!(says_nothing_ran(&out), "{}", text(&out.stderr));
    assert!(
        prints_the_sudo_line(&out, "sudo apt-get install fuse3"),
        "{}",
        text(&out.stderr)
    );
    assert!(setup.dialog_calls("zenity").is_empty());
    assert!(setup.dialog_calls("kdialog").is_empty());
    assert!(setup.command_argv().is_none(), "sudo ran with no approval");
}

#[test]
fn a_dialog_that_cannot_open_the_display_is_no_dialog_not_a_cancel() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup
        .sudo(&COMMAND)
        .env("FAKE_NO_DISPLAY", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75), "{}", text(&out.stderr));
    assert!(says_nothing_ran(&out), "{}", text(&out.stderr));
    assert!(prints_the_sudo_line(&out, "sudo apt-get install fuse3"));
    assert!(setup.command_argv().is_none());
}

#[test]
fn a_command_too_long_to_show_is_refused_not_cut() {
    let long = "x".repeat(5000);
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup.sudo(&["echo", &long]).output().unwrap();
    assert_eq!(out.status.code(), Some(75), "{}", text(&out.stderr));
    assert!(says_nothing_ran(&out), "{}", text(&out.stderr));
    assert!(prints_the_sudo_line(&out, &format!("sudo echo {long}")));
    assert!(setup.dialog_calls("zenity").is_empty());
    assert!(setup.command_argv().is_none());
}

#[test]
fn a_command_with_spaces_and_quotes_arrives_as_the_same_argv() {
    let command = ["sh", "-c", r#"echo 'a b' "c" $HOME"#, "x y"];
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup.sudo(&command).output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(setup.command_argv().unwrap(), command);

    let shown = r#"sh -c 'echo '\''a b'\'' "c" $HOME' 'x y'"#;
    let dialog = setup.dialog_calls("zenity").concat();
    assert!(
        dialog.iter().any(|a| zenity_shows(a).contains(shown)),
        "{dialog:?}"
    );
    let out = setup.sudo(&command).env_remove("DISPLAY").output().unwrap();
    assert!(prints_the_sudo_line(&out, &format!("sudo {shown}")));
}

#[test]
fn a_right_to_left_override_shows_as_an_escape() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup
        .sudo(&["touch", "/tmp/a\u{202e}txt.sh"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let dialog = setup.dialog_calls("zenity").concat();
    assert!(
        dialog
            .iter()
            .any(|a| zenity_shows(a).contains(r"touch $'/tmp/a\xe2\x80\xaetxt.sh'")),
        "{dialog:?}"
    );
    assert!(dialog.iter().all(|a| !a.contains('\u{202e}')), "{dialog:?}");
}

#[test]
fn the_commands_exit_code_is_passed_through() {
    let setup = Setup::with(&["sudo", "zenity"]);
    let out = setup
        .sudo(&COMMAND)
        .env("FAKE_SUDO_EXIT", "3")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
}

/// sudo starts its askpass as `PROGRAM PROMPT`. xcom answers that way only
/// for a run of `xcom sudo` that it can prove started it.
#[test]
fn xcom_is_no_askpass_without_a_running_xcom_sudo() {
    let setup = Setup::with(&["zenity"]);
    for marker in [None, Some("forged")] {
        let mut xcom = common::xcom(setup.scratch.path());
        xcom.arg("[sudo] password for tester: ")
            .env("PATH", setup.path())
            .env("FAKE_OUT", &setup.out)
            .env("DISPLAY", ":0");
        if let Some(marker) = marker {
            xcom.env("XCOM_SUDO_ASKPASS", marker);
        }
        let out = xcom.output().unwrap();
        assert!(!out.status.success(), "{marker:?}");
        assert!(out.stdout.is_empty(), "{marker:?}: {}", text(&out.stdout));
    }
    assert!(setup.dialog_calls("zenity").is_empty());
}
