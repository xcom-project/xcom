//! `xcom exec`, the stub cargo starts as `RUSTC_WRAPPER`. It asks the broker
//! where the process runs, then either becomes it or relays it.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::protocol::{read_frame, write_frame, ExitStatus, Frame, Place, Spawn};
use crate::rerun::{self, Forwarded, HomeRerun};
use crate::signals;

pub const SOCKET_VAR: &str = "XCOM_SOCK";

/// Variables tied to the caller's login session; they mean nothing on a worker.
const SESSION_VARS: [&str; 11] = [
    SOCKET_VAR,
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_ID",
];

/// Exit code when xcom itself fails, as `env` and `timeout` use it.
pub const XCOM_FAILED: i32 = 125;

/// The pid of this stub's rerun at home while it runs, else 0.
static RERUN_PID: AtomicU32 = AtomicU32::new(0);

/// Runs `argv` where the broker says. Returns the exit code to use.
pub fn exec(argv: Vec<OsString>) -> i32 {
    let Some(socket) = std::env::var_os(SOCKET_VAR) else {
        return exec_home(&argv);
    };
    let mut stream = match UnixStream::connect(&socket) {
        Ok(stream) => stream,
        Err(e) => {
            eprintln!("xcom: broker at {socket:?} unreachable ({e}); running at home");
            return exec_home(&argv);
        }
    };
    match ask_placement(&mut stream, &argv) {
        Ok((Place::Remote, _)) => relay(stream, &argv),
        // The connection is close-on-exec; the broker follows the process
        // by its pid, so no descendant inherits the socket.
        Ok((Place::Home, jobserver)) => exec_home_under(&argv, &jobserver),
        Err(e) => {
            eprintln!("xcom: broker did not answer ({e}); running at home");
            exec_home(&argv)
        }
    }
}

/// Where the process runs, and for a process at home the `MAKEFLAGS` of
/// home's jobserver.
fn ask_placement(stream: &mut UnixStream, argv: &[OsString]) -> io::Result<(Place, String)> {
    write_frame(stream, &Frame::Spawn(spawn_request(argv)?))?;
    match read_frame(stream)? {
        Some(Frame::Placement {
            place, jobserver, ..
        }) => Ok((place, jobserver)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("got {other:?}"),
        )),
    }
}

fn spawn_request(argv: &[OsString]) -> io::Result<Spawn> {
    let env = forwardable_env(std::env::vars_os());
    Ok(Spawn {
        id: 0,
        argv: with_program_path(argv)
            .into_iter()
            .map(OsStringExt::into_vec)
            .collect(),
        cwd: std::env::current_dir()?.into_os_string().into_vec(),
        env: env
            .into_iter()
            .map(|(k, v)| (k.into_vec(), v.into_vec()))
            .collect(),
        nice: rustix::process::getpriority_process(None)?,
    })
}

/// `argv` with a bare program name replaced by the file it names on PATH, so
/// the broker judges, and a worker runs, the file this process would have run.
/// A name that is not on PATH stays as it is; the exec then fails as before.
fn with_program_path(argv: &[OsString]) -> Vec<OsString> {
    let mut out = argv.to_vec();
    let bare = out
        .first()
        .is_some_and(|p| !p.as_encoded_bytes().contains(&b'/'));
    let found = bare.then(|| {
        out[0]
            .to_str()
            .and_then(|n| crate::launcher::find_on_path(n).ok())
    });
    if let Some(Some(path)) = found {
        out[0] = path.into_os_string();
    }
    out
}

pub fn forwardable_env(
    env: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    env.filter(|(k, _)| !SESSION_VARS.iter().any(|s| k == s))
        .collect()
}

/// Replaces this process with `argv`, drawing from home's own jobserver
/// instead of the one shared by every cargo. Returns only if exec fails.
fn exec_home_under(argv: &[OsString], makeflags: &str) -> i32 {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    rerun::use_jobserver(&mut command, makeflags);
    fail_exec(&argv[0], command.exec())
}

/// Replaces this process with `argv`. Returns only if exec fails.
fn exec_home(argv: &[OsString]) -> i32 {
    let err = Command::new(&argv[0]).args(&argv[1..]).exec();
    fail_exec(&argv[0], err)
}

fn fail_exec(program: &OsString, err: io::Error) -> i32 {
    eprintln!("xcom: cannot run {program:?}: {err}");
    match err.kind() {
        io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

/// Copies the remote process's output as it arrives and ends the way it
/// ended. When the broker has lost the worker, the process runs again at
/// home; the connection stays open until then, so the broker counts it.
fn relay(stream: UnixStream, argv: &[OsString]) -> i32 {
    if let Err(e) = forward_signals(&stream) {
        eprintln!("xcom: cannot forward signals: {e}");
    }
    let mut input = stream;
    let mut forwarded = Forwarded::default();
    loop {
        match read_frame(&mut input) {
            Ok(Some(Frame::Stdout { bytes, .. })) => {
                write_out(&mut io::stdout().lock(), &bytes);
                forwarded.stdout.extend_from_slice(&bytes);
            }
            Ok(Some(Frame::Stderr { bytes, .. })) => {
                write_out(&mut io::stderr().lock(), &bytes);
                forwarded.stderr.extend_from_slice(&bytes);
            }
            Ok(Some(Frame::Rerun { jobserver, .. })) => {
                return rerun::run(HomeRerun {
                    argv,
                    jobserver: &jobserver,
                    forwarded,
                    running: &RERUN_PID,
                })
            }
            Ok(Some(Frame::Exit {
                status: ExitStatus::Code(code),
                ..
            })) => return code,
            Ok(Some(Frame::Exit {
                status: ExitStatus::Signal(signo),
                ..
            })) => signals::reraise(signo),
            Ok(Some(Frame::Error { message, .. })) => return fail(&message),
            Ok(Some(_)) => {}
            Ok(None) => return fail("broker closed the connection before the process ended"),
            Err(e) => return fail(&format!("broker connection broken: {e}")),
        }
    }
}

/// To the remote process through the broker, or to the rerun at home.
fn forward_signals(stream: &UnixStream) -> io::Result<()> {
    let writer = stream.try_clone()?;
    signals::forward(&[libc::SIGINT, libc::SIGTERM], move |signo| match RERUN_PID
        .load(Ordering::SeqCst)
    {
        0 => drop(write_frame(&mut &writer, &Frame::Signal { id: 0, signo })),
        pid => drop(signals::send(pid, signo)),
    })
}

/// A reader that has gone away must not stop the relay: the exit code still
/// has to reach cargo.
fn write_out(out: &mut impl Write, bytes: &[u8]) {
    let _ = out.write_all(bytes).and_then(|()| out.flush());
}

fn fail(message: &str) -> i32 {
    eprintln!("xcom: {message}");
    XCOM_FAILED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_variables_stay_home() {
        let env = [
            ("PATH", "/bin"),
            ("XCOM_SOCK", "/s"),
            ("SSH_AUTH_SOCK", "/a"),
            ("TERM", "x"),
        ];
        let env = env
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let kept: Vec<_> = forwardable_env(env).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, ["PATH", "TERM"]);
    }
}
