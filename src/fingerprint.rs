//! Tool versions, compared between home and a worker.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::eligibility::program_key;

/// The programs a run may place besides rustc, as absolute paths joined by
/// `:`. `xcom run` reads it as `--program`; a worker gets it from home.
pub const PLACE_VAR: &str = "XCOM_PLACE";

/// How long one tool version probe may run before it is killed and reaped.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const POLL_STEP: Duration = Duration::from_millis(10);
const READER_GRACE: Duration = Duration::from_millis(100);
const MAX_VERSION_BYTES: usize = 1024 * 1024;

/// Each tool and the arguments that print its version. The design compares
/// version text, not file hashes: NixOS patches the ELF interpreter, so the
/// same rustc commit hashes differently across boxes.
const TOOLS: [(&str, &str); 4] = [
    ("rustc", "-vV"),
    ("cc", "--version"),
    ("clang", "--version"),
    ("mold", "--version"),
];

/// Cancellation handle for tool version probes. Cancelling kills every
/// in-flight probe's process group and lets shutdown wait until each probe
/// child is reaped.
#[derive(Default)]
pub struct Cancel {
    state: Mutex<CancelState>,
    changed: Condvar,
}

#[derive(Default)]
struct CancelState {
    cancelled: bool,
    in_flight: usize,
}

impl Cancel {
    pub fn new() -> Self {
        Cancel::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Requests that each running probe kill its process group.
    pub fn cancel(&self) {
        self.lock().cancelled = true;
    }

    /// Waits up to `timeout` for every cancelled probe child to be reaped.
    pub fn wait_reaped(&self, timeout: Duration) {
        let guard = self.lock();
        let _ = self
            .changed
            .wait_timeout_while(guard, timeout, |s| s.in_flight > 0);
    }

    /// Cancels all active probes and waits up to `timeout` for them to be reaped.
    pub fn cancel_and_wait(&self, timeout: Duration) {
        self.cancel();
        self.wait_reaped(timeout);
    }

    fn start_probe(&self) -> Option<ActiveProbe<'_>> {
        let mut state = self.lock();
        if state.cancelled {
            return None;
        }
        state.in_flight += 1;
        Some(ActiveProbe(self))
    }

    fn lock(&self) -> MutexGuard<'_, CancelState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct ActiveProbe<'a>(&'a Cancel);

impl Drop for ActiveProbe<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.in_flight -= 1;
        self.0.changed.notify_all();
    }
}

/// Version text of each tool found on PATH. A missing or timed-out tool has
/// no entry.
pub fn local() -> BTreeMap<String, String> {
    local_within(PROBE_TIMEOUT, None)
}

/// As `local`, stopping early and killing any active tool probe when
/// `cancel` fires.
pub fn local_cancellable(cancel: &Cancel) -> BTreeMap<String, String> {
    local_within(PROBE_TIMEOUT, Some(cancel))
}

fn local_within(timeout: Duration, cancel: Option<&Cancel>) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    for (tool, flag) in TOOLS {
        if cancel.is_some_and(Cancel::is_cancelled) {
            break;
        }
        if let Some(version) = version_of(tool, flag, timeout, cancel) {
            found.insert(tool.to_string(), version);
        }
    }
    found
}

fn version_of(
    tool: &str,
    flag: &str,
    timeout: Duration,
    cancel: Option<&Cancel>,
) -> Option<String> {
    let active = match cancel {
        Some(cancel) => Some(cancel.start_probe()?),
        None => None,
    };
    let mut child = Command::new(tool)
        .arg(flag)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let started = Instant::now();
    let stdout = child.stdout.take().expect("piped probe stdout");
    let reader = thread::Builder::new().spawn(move || {
        let mut text = String::new();
        let mut capped = stdout.take(MAX_VERSION_BYTES as u64);
        capped.read_to_string(&mut text).ok()?;
        if capped.limit() == 0 && capped.get_mut().read(&mut [0]).ok()? != 0 {
            return None;
        }
        Some(text)
    });
    let Ok(reader) = reader else {
        kill_and_reap(&mut child);
        return None;
    };

    let success = loop {
        if cancel.is_some_and(Cancel::is_cancelled) || started.elapsed() >= timeout {
            kill_and_reap(&mut child);
            break false;
        }
        // Keep the group leader's PID reserved while a descendant can still
        // hold stdout open. The deadline applies to the reader too.
        if reader.is_finished() {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) => {}
                Err(_) => {
                    kill_and_reap(&mut child);
                    break false;
                }
            }
        }
        thread::sleep(POLL_STEP);
    };
    drop(active);
    if crate::shutdown::wait_until(|| reader.is_finished(), &|| false, READER_GRACE)
        != crate::shutdown::Wait::Done
    {
        return None;
    }
    let text = reader.join().ok()??;
    success.then(|| text.trim().to_string())
}

fn kill_and_reap(child: &mut Child) {
    let _ = crate::signals::send_group(child.id(), libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

/// The sha256 of each program's file, keyed by `program_key`. A program with
/// no readable file has no entry, so it never matches.
pub fn of_programs(programs: &[PathBuf]) -> BTreeMap<String, String> {
    programs
        .iter()
        .filter_map(|path| Some((program_key(path), sha256_of(path)?)))
        .collect()
}

fn sha256_of(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(format!("{:x}", Sha256::digest(bytes)))
}

/// What `PLACE_VAR` names in this process's environment.
pub fn programs_from_env() -> Vec<PathBuf> {
    let value = std::env::var_os(PLACE_VAR).unwrap_or_default();
    value
        .to_string_lossy()
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Why `entry` cannot name a placed program, or `None` when it can. An entry
/// is an absolute path with no `:` or white space, because it travels in
/// `PLACE_VAR` and on a worker's command line.
pub fn program_problem(entry: &str) -> Option<String> {
    if !entry.starts_with('/') {
        return Some(format!(
            "{entry:?} is not an absolute path; give the program's full path"
        ));
    }
    entry.contains(char::is_whitespace).then(|| {
        format!("{entry:?} has white space in it, which a worker's command line cannot carry")
    })
}

/// Tools present on both sides with the same version text.
pub fn matching(
    home: &BTreeMap<String, String>,
    worker: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    home.iter()
        .filter(|(tool, version)| worker.get(*tool) == Some(version))
        .map(|(tool, _)| tool.clone())
        .collect()
}

/// The first line of a tool's version text, for a warning.
pub fn headline(version: Option<&String>) -> &str {
    version.and_then(|v| v.lines().next()).unwrap_or("missing")
}

#[cfg(test)]
mod tests {
    use std::io;

    use rustix::process::Pid;

    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn matching_needs_equal_text_on_both_sides() {
        let home = map(&[
            ("rustc", "1.99.1"),
            ("clang", "23"),
            ("mold", "3.0"),
            ("cc", "x"),
        ]);
        let worker = map(&[("rustc", "1.99.1"), ("clang", "22"), ("mold", "3.0")]);
        let names: Vec<_> = matching(&home, &worker).into_iter().collect();
        assert_eq!(names, ["mold", "rustc"]);
    }

    #[test]
    fn a_program_is_keyed_by_its_path_and_hashed_by_its_bytes() {
        let dir = std::env::temp_dir().join(format!("xcom-fp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, gone) = (dir.join("kernel"), dir.join("missing"));
        std::fs::write(&kept, b"abc").unwrap();
        let hashes = of_programs(&[kept.clone(), gone]);
        std::fs::remove_dir_all(&dir).unwrap();
        let key = format!("program:{}", kept.display());
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(hashes, map(&[(&key, abc)]));
    }

    #[test]
    fn an_entry_must_be_an_absolute_path_without_white_space() {
        assert!(program_problem("/srv/m10/bin/kernel").is_none());
        assert!(program_problem("kernel").unwrap().contains("absolute"));
        assert!(program_problem("/srv/my dir/k")
            .unwrap()
            .contains("white space"));
    }

    #[test]
    fn headline_takes_the_first_line() {
        assert_eq!(
            headline(Some(&"rustc 1.99.1\nhost: x".to_string())),
            "rustc 1.99.1"
        );
        assert_eq!(headline(None), "missing");
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn wait_for_pid(path: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            assert!(Instant::now() < until, "no pid in {}", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn process_is_gone(pid: i32) -> bool {
        let Some(raw) = Pid::from_raw(pid) else {
            return true;
        };
        if rustix::process::test_kill_process(raw) == Err(rustix::io::Errno::SRCH) {
            return true;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                stat.rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim_start().bytes().next())
                    == Some(b'Z')
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    #[test]
    fn a_fast_tool_probe_returns_its_trimmed_stdout() {
        let dir = crate::private_dir::PrivateDir::create("fp-fast").unwrap();
        let script = write_script(dir.path(), "tool", "echo 'tool 1.2.3'");
        let version = version_of(
            script.to_str().unwrap(),
            "--version",
            Duration::from_secs(2),
            None,
        );
        assert_eq!(version.as_deref(), Some("tool 1.2.3"));
    }

    #[test]
    fn a_hanging_tool_probe_is_killed_and_reaped_at_timeout() {
        let dir = crate::private_dir::PrivateDir::create("fp-timeout").unwrap();
        let self_pid_path = dir.path().join("self.pid");
        let child_pid_path = dir.path().join("child.pid");
        let script = write_script(
            dir.path(),
            "hang",
            &format!(
                "sleep 60 & echo $! > '{c}.tmp' && mv '{c}.tmp' '{c}'; \
                 echo $$ > '{s}.tmp' && mv '{s}.tmp' '{s}'; wait",
                c = child_pid_path.display(),
                s = self_pid_path.display()
            ),
        );
        let started = Instant::now();
        let version = version_of(
            script.to_str().unwrap(),
            "--version",
            Duration::from_millis(600),
            None,
        );
        assert!(version.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));

        let self_pid = wait_for_pid(&self_pid_path);
        let child_pid = wait_for_pid(&child_pid_path);
        assert_eq!(
            rustix::process::test_kill_process(Pid::from_raw(self_pid).unwrap()),
            Err(rustix::io::Errno::SRCH),
            "timed-out probe {self_pid} was not reaped"
        );
        let until = Instant::now() + Duration::from_secs(2);
        while !process_is_gone(child_pid) {
            assert!(
                Instant::now() < until,
                "timed-out probe child {child_pid} survived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_timed_out_tool_probe_detaches_a_reader_held_open_by_a_setsid_helper() {
        let dir = crate::private_dir::PrivateDir::create("fp-escaped-reader").unwrap();
        let pid = dir.path().join("helper.pid");
        let script = write_script(
            dir.path(),
            "cc",
            &format!(
                "setsid sh -c 'echo $$ > \"{p}.tmp\" && mv \"{p}.tmp\" \"{p}\"; exec sleep 10' & wait",
                p = pid.display()
            ),
        );
        let timeout = Duration::from_millis(600);
        let (tx, rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let probe = thread::spawn(move || {
            let answer = version_of(script.to_str().unwrap(), "--version", timeout, None);
            let _ = tx.send(answer);
        });
        let helper = wait_for_pid(&pid);
        let remaining = (timeout + Duration::from_secs(1)).saturating_sub(started.elapsed());
        let answer = rx.recv_timeout(remaining);
        let _ = crate::signals::send_group(helper as u32, libc::SIGKILL);
        probe.join().unwrap();
        assert_eq!(
            answer.expect("the reader outlived the probe deadline"),
            None
        );
    }

    #[test]
    fn a_hanging_tool_probe_is_killed_and_reaped_on_cancel() {
        let dir = crate::private_dir::PrivateDir::create("fp-cancel").unwrap();
        let self_pid_path = dir.path().join("self.pid");
        let child_pid_path = dir.path().join("child.pid");
        let script = write_script(
            dir.path(),
            "hang",
            &format!(
                "sleep 60 & echo $! > '{c}.tmp' && mv '{c}.tmp' '{c}'; \
                 echo $$ > '{s}.tmp' && mv '{s}.tmp' '{s}'; wait",
                c = child_pid_path.display(),
                s = self_pid_path.display()
            ),
        );
        let cancel = std::sync::Arc::new(Cancel::new());
        let flag = std::sync::Arc::clone(&cancel);
        let tool = script.to_str().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            version_of(&tool, "--version", Duration::from_secs(30), Some(&flag))
        });

        let self_pid = wait_for_pid(&self_pid_path);
        let child_pid = wait_for_pid(&child_pid_path);
        let started = Instant::now();
        cancel.cancel_and_wait(Duration::from_secs(2));
        assert!(handle.join().unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(2));

        assert_eq!(
            rustix::process::test_kill_process(Pid::from_raw(self_pid).unwrap()),
            Err(rustix::io::Errno::SRCH),
            "cancelled probe {self_pid} was not reaped"
        );
        let until = Instant::now() + Duration::from_secs(2);
        while !process_is_gone(child_pid) {
            assert!(
                Instant::now() < until,
                "cancelled probe child {child_pid} survived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
