//! `xcom doctor` with no worker: this machine's device key, trust store and
//! paired workers, and what `xcom run` and `xcom mcp` need here. It also
//! holds the report's shape, which the checks of workers (`doctor.rs`) share.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{device, trust};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    /// Not run, because a check it needs failed.
    Skip,
    /// Did not work, and the design has a fallback for it.
    Warn,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub check: &'static str,
    pub status: Status,
    pub detail: String,
    pub fix: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HostReport {
    pub host: String,
    pub checks: Vec<Check>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub ok: bool,
    pub hosts: Vec<HostReport>,
}

/// How long the bwrap probe may take before it is stopped.
#[cfg(target_os = "linux")]
const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Why bwrap and FUSE only warn here: a home that places all its work on
/// workers needs neither.
#[cfg(target_os = "linux")]
const ONLY_TO_RUN_HERE: &str = "needed for this machine to be a worker or to run work locally";

pub const BWRAP_FIX: &str = "install bubblewrap and allow unprivileged user namespaces \
    (user.max_user_namespaces above 0; kernel.unprivileged_userns_clone=1 where it exists)";

pub const FUSE_FIX: &str = "install fuse3 (fusermount3, setuid) and make /dev/fuse mode 0666";

/// `xcom doctor` with no worker. Exit 0 only when no check fails.
pub fn run_local(json: bool) -> i32 {
    print_report(&local_report(), json)
}

/// The checks of this machine alone.
pub fn local_report() -> Report {
    let mut checks = vec![
        check_device_key(),
        check_trust_store(),
        check_worker_paired(),
        check_xcom_on_path(),
    ];
    checks.extend(platform_checks());
    Report::of(vec![HostReport {
        host: "this machine".into(),
        checks,
    }])
}

pub fn print_report(report: &Report, json: bool) -> i32 {
    match json {
        true => println!("{}", serde_json::to_string(report).unwrap_or_default()),
        false => print!("{}", report.human()),
    }
    match report.ok {
        true => 0,
        false => 1,
    }
}

/// Reads the key only; a missing key is made on first use, not by a check.
fn check_device_key() -> Check {
    const NAME: &str = "device_key";
    let path = match device::key_path() {
        Ok(path) => path,
        Err(e) => return fail(NAME, format!("{e:#}"), "set HOME or XDG_STATE_HOME"),
    };
    match device::check_private_file(&path) {
        Err(device::KeyFileProblem::Missing) => warn(
            NAME,
            format!(
                "none yet at {}; `xcom id`, `xcom serve` or a tls: worker makes it",
                path.display()
            ),
        ),
        Err(problem) => fail(
            NAME,
            problem.to_string(),
            format!("chmod 600 {}", path.display()),
        ),
        Ok(()) => match device::DeviceKey::load(&path) {
            Ok(key) => pass(NAME, format!("{} ({})", key.id(), path.display())),
            Err(e) => fail(
                NAME,
                format!("{e:#}"),
                "move the file away; `xcom id` makes a new device",
            ),
        },
    }
}

fn check_trust_store() -> Check {
    const NAME: &str = "trust_store";
    let path = match trust::store_path() {
        Ok(path) => path,
        Err(e) => return fail(NAME, format!("{e:#}"), "set HOME or XDG_STATE_HOME"),
    };
    match trust::TrustStore::load(&path) {
        Err(e) => fail(
            NAME,
            format!("{e:#}"),
            "restore the file from a copy, or remove it and pair again with `xcom trust add`",
        ),
        Ok(store) if store.peers().is_empty() => warn(
            NAME,
            format!("no paired devices in {}; pair one with `xcom trust add ID --name NAME --role worker`", path.display()),
        ),
        Ok(store) => {
            let peers: Vec<String> = store
                .peers()
                .iter()
                .map(|p| {
                    let roles: Vec<&str> = p.roles.iter().map(|r| r.label()).collect();
                    format!("{} ({})", p.name, roles.join("+"))
                })
                .collect();
            pass(NAME, format!("{} paired: {}", peers.len(), peers.join(", ")))
        }
    }
}

/// The names of the devices paired as workers.
pub fn paired_workers() -> anyhow::Result<Vec<String>> {
    let store = trust::TrustStore::load(&trust::store_path()?)?;
    Ok(store
        .peers()
        .iter()
        .filter(|p| p.can(trust::Role::Worker))
        .map(|p| p.name.clone())
        .collect())
}

/// Not a failure here: with no worker a run still runs everything at home.
fn check_worker_paired() -> Check {
    const NAME: &str = "worker_paired";
    match paired_workers() {
        Err(e) => fail(
            NAME,
            format!("{e:#}"),
            "see the trust_store check of `xcom doctor`",
        ),
        Ok(workers) if workers.is_empty() => warn_with_fix(
            NAME,
            "no device is paired as a worker, so runs stay at home",
            "on the worker run `xcom pair --accept --as worker`, then here `xcom pair`",
        ),
        Ok(workers) => pass(NAME, workers.join(", ")),
    }
}

fn check_xcom_on_path() -> Check {
    // execvp's own default when PATH is unset.
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    match std::env::current_exe() {
        Ok(this) => xcom_on_path(&path, &cwd, &this),
        Err(e) => fail(
            "xcom_on_path",
            format!("cannot find this program's own path: {e}"),
            "run xcom by its full path",
        ),
    }
}

/// Whether the `xcom` that PATH gives first is `this` program: MCP hosts
/// start `xcom` by name.
fn xcom_on_path(path: &OsStr, cwd: &Path, this: &Path) -> Check {
    const NAME: &str = "xcom_on_path";
    let this = std::fs::canonicalize(this).unwrap_or_else(|_| this.to_path_buf());
    let dir = this.parent().unwrap_or(Path::new("/"));
    let fix = format!(
        "put {} on PATH ahead of any other xcom; the installer puts xcom in ~/.cargo/bin",
        dir.display()
    );
    match first_on_path(path, cwd, "xcom") {
        // A warning: the Claude plugin's launcher also looks in ~/.cargo/bin.
        None => warn_with_fix(
            NAME,
            "no xcom on PATH; the Claude plugin also finds it in ~/.cargo/bin, but a terminal \
             and `claude mcp add xcom -- xcom mcp` need it on PATH",
            fix,
        ),
        Some(found) if same_file(&found, &this) => pass(NAME, found.display().to_string()),
        Some(found) => fail(
            NAME,
            format!(
                "the first xcom on PATH is {}, not this one ({})",
                found.display(),
                this.display()
            ),
            fix,
        ),
    }
}

/// The file execvp would run for `name`: an empty PATH entry is the
/// current directory, a relative one is taken from it, and a file this
/// user cannot execute is passed over.
fn first_on_path(path: &OsStr, cwd: &Path, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| cwd.join(dir).join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

fn same_file(found: &Path, this: &Path) -> bool {
    std::fs::canonicalize(found).is_ok_and(|found: PathBuf| found == this)
}

#[cfg(target_os = "linux")]
fn platform_checks() -> Vec<Check> {
    vec![check_bwrap(), check_fuse()]
}

/// Informational: a machine that only pairs is not broken, so this warns
/// and the report stays ok.
#[cfg(not(target_os = "linux"))]
fn platform_checks() -> Vec<Check> {
    vec![warn(
        "platform",
        format!(
            "{}: `xcom run` and the MCP run tools need Linux; this machine can pair, trust \
             and discover, and serve the MCP machines and doctor tools",
            std::env::consts::OS
        ),
    )]
}

#[cfg(target_os = "linux")]
fn check_bwrap() -> Check {
    let probe = match (crate::shell::find("bwrap"), std::env::current_exe()) {
        (None, _) => None,
        (Some(_), Err(e)) => Some(Err(format!("cannot find this program's own path: {e}"))),
        (Some(bwrap), Ok(this)) => {
            let mut command = std::process::Command::new(bwrap);
            command.args(bwrap_args(&this));
            Some(run_within(&mut command, PROBE_LIMIT))
        }
    };
    bwrap_verdict(probe)
}

/// A user, pid and network namespace over a read-only view of this
/// machine, running this program's `--version`: nothing comes from PATH and
/// nothing can be written.
#[cfg(target_os = "linux")]
fn bwrap_args(this: &Path) -> Vec<std::ffi::OsString> {
    let flags = [
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--die-with-parent",
        "--ro-bind",
        "/",
        "/",
        "--",
    ];
    let mut args: Vec<std::ffi::OsString> = flags.iter().map(Into::into).collect();
    args.push(this.into());
    args.push("--version".into());
    args
}

/// `probe` is `None` when bwrap is not on PATH, else how it ran.
#[cfg(target_os = "linux")]
fn bwrap_verdict(probe: Option<Result<(), String>>) -> Check {
    const NAME: &str = "bwrap_userns";
    let missing =
        |why: String| warn_with_fix(NAME, format!("{why}; {ONLY_TO_RUN_HERE}"), BWRAP_FIX);
    match probe {
        None => missing("bwrap is not on PATH".into()),
        Some(Err(why)) => missing(why),
        Some(Ok(())) => pass(NAME, "bwrap starts an unprivileged user namespace"),
    }
}

#[cfg(target_os = "linux")]
fn check_fuse() -> Check {
    fuse_verdict(find_fusermount(), open_dev_fuse())
}

/// The fusermount3 a worker's mount would use (`fs::worker::fusermount`).
#[cfg(target_os = "linux")]
fn find_fusermount() -> Result<PathBuf, String> {
    let chosen = crate::fs::worker::fusermount();
    // A name is searched on PATH, then in /sbin as fuser does; a path, relative or
    // absolute, is used as written, as the worker uses it.
    let is_name = chosen.components().count() == 1 && !chosen.is_absolute();
    let found = match is_name {
        false => Some(chosen.clone()).filter(|p| is_executable(p)),
        true => crate::shell::find(&chosen.to_string_lossy())
            .or_else(|| Some(Path::new("/sbin").join(&chosen)).filter(|p| is_executable(p))),
    };
    found.ok_or_else(|| match is_name {
        false => format!("{} is not an executable file", chosen.display()),
        true => format!("{} is not on PATH or in /sbin", chosen.display()),
    })
}

#[cfg(target_os = "linux")]
fn fuse_verdict(fusermount: Result<PathBuf, String>, device: Result<(), String>) -> Check {
    const NAME: &str = "fuse";
    let missing = |why: String| warn_with_fix(NAME, format!("{why}; {ONLY_TO_RUN_HERE}"), FUSE_FIX);
    match (fusermount, device) {
        (Err(why), _) | (Ok(_), Err(why)) => missing(why),
        (Ok(fusermount), Ok(())) => pass(NAME, format!("{} and /dev/fuse", fusermount.display())),
    }
}

/// Opens /dev/fuse for reading and writing and closes it: a mount needs no
/// more of the device.
#[cfg(target_os = "linux")]
fn open_dev_fuse() -> Result<(), String> {
    use std::os::unix::fs::FileTypeExt;
    const DEV: &str = "/dev/fuse";
    let meta = std::fs::metadata(DEV).map_err(|_| format!("{DEV} is missing"))?;
    if !meta.file_type().is_char_device() {
        return Err(format!("{DEV} is not a character device"));
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(DEV)
        .map(drop)
        .map_err(|e| format!("{DEV} is not readable and writable: {e}"))
}

/// Runs `command` with no input and no output, and stops it after `limit`;
/// its stderr on failure.
#[cfg(target_os = "linux")]
fn run_within(
    command: &mut std::process::Command,
    limit: std::time::Duration,
) -> Result<(), String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let program = command.get_program().to_string_lossy().into_owned();
    use std::os::unix::process::CommandExt;
    // Its own process group, so a helper the probe leaves behind is stopped with it
    // and cannot hold the stderr pipe open.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {program}: {e}"))?;
    let group = rustix::process::Pid::from_raw(child.id() as i32).expect("a child's pid is not 0");
    let mut stderr = child.stderr.take();
    let said = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stderr) = stderr.as_mut() {
            let _ = stderr.read_to_string(&mut text);
        }
        text
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                let _ = child.wait();
                let _ = said.join();
                return Err(format!(
                    "{program} did not finish within {} s and was stopped",
                    limit.as_secs_f64()
                ));
            }
            Err(e) => return Err(format!("cannot wait for {program}: {e}")),
        }
    };
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let said = said.join().unwrap_or_default();
    match status.success() {
        true => Ok(()),
        false => Err(format!("{} ({status})", said.trim())),
    }
}

impl Report {
    pub fn of(hosts: Vec<HostReport>) -> Self {
        let ok = hosts
            .iter()
            .flat_map(|h| &h.checks)
            .all(|c| matches!(c.status, Status::Pass | Status::Warn));
        Report { ok, hosts }
    }

    pub fn human(&self) -> String {
        let mut out = String::new();
        for host in &self.hosts {
            out.push_str(&format!("{}\n", host.host));
            host.checks.iter().for_each(|c| out.push_str(&c.human()));
        }
        out
    }
}

impl Check {
    fn human(&self) -> String {
        let status = match self.status {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
            Status::Warn => "WARN",
        };
        let mut line = format!("  {status}  {:<18} {}\n", self.check, self.detail);
        if let Some(fix) = &self.fix {
            let fix = fix.replace('\n', "\n        ");
            line.push_str(&format!("        fix: {fix}\n"));
        }
        line
    }
}

pub fn pass(check: &'static str, detail: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Pass,
        detail: detail.into(),
        fix: None,
    }
}

pub fn fail(check: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Fail,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

pub fn warn(check: &'static str, detail: impl Into<String>) -> Check {
    Check {
        check,
        status: Status::Warn,
        detail: detail.into(),
        fix: None,
    }
}

/// A warning that still says what would fix it.
pub fn warn_with_fix(
    check: &'static str,
    detail: impl Into<String>,
    fix: impl Into<String>,
) -> Check {
    Check {
        fix: Some(fix.into()),
        ..warn(check, detail)
    }
}

pub fn skip(check: &'static str, needs: &str) -> Check {
    Check {
        check,
        status: Status::Skip,
        detail: format!("needs {needs}"),
        fix: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_dir::PrivateDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_skip_fails_the_report() {
        let host = HostReport {
            host: "h".into(),
            checks: vec![pass("a", ""), skip("b", "a")],
        };
        assert!(!Report::of(vec![host]).ok);
        let host = HostReport {
            host: "h".into(),
            checks: vec![pass("a", "")],
        };
        assert!(Report::of(vec![host]).ok);
    }

    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn dirs(root: &Path, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| {
                let dir = root.join(name);
                std::fs::create_dir_all(&dir).unwrap();
                dir
            })
            .collect()
    }

    fn path_of(entries: &[&OsStr]) -> std::ffi::OsString {
        std::env::join_paths(entries).unwrap()
    }

    #[test]
    fn the_first_xcom_on_path_must_be_this_program() {
        let dir = PrivateDir::create("doctor-test").unwrap();
        let [here, other, linked] =
            <[PathBuf; 3]>::try_from(dirs(dir.path(), &["here", "other", "linked"])).unwrap();
        let this = here.join("xcom");
        executable(&this);
        let cwd = dir.path();

        let found = xcom_on_path(here.as_os_str(), cwd, &this);
        assert_eq!(found.status, Status::Pass, "{found:?}");

        std::os::unix::fs::symlink(&this, linked.join("xcom")).unwrap();
        let through_link = xcom_on_path(linked.as_os_str(), cwd, &this);
        assert_eq!(through_link.status, Status::Pass, "{through_link:?}");

        executable(&other.join("xcom"));
        let shadowed = xcom_on_path(&path_of(&[other.as_os_str(), here.as_os_str()]), cwd, &this);
        assert_eq!(shadowed.status, Status::Fail, "{shadowed:?}");
        assert!(shadowed.detail.contains("other"), "{shadowed:?}");

        let absent = xcom_on_path(dir.path().as_os_str(), cwd, &this);
        assert_eq!(absent.status, Status::Warn, "{absent:?}");
        let fix = absent.fix.unwrap();
        assert!(
            fix.contains("~/.cargo/bin") && fix.contains(&here.display().to_string()),
            "{fix}"
        );
    }

    #[test]
    fn path_is_searched_as_execvp_searches_it() {
        let dir = PrivateDir::create("doctor-test").unwrap();
        let [cwd, nonexec, bin] =
            <[PathBuf; 3]>::try_from(dirs(dir.path(), &["cwd", "nonexec", "cwd/bin"])).unwrap();
        executable(&cwd.join("xcom"));
        executable(&bin.join("xcom"));
        let plain = nonexec.join("xcom");
        std::fs::write(&plain, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();

        let empty_entry = path_of(&[OsStr::new("/nowhere"), OsStr::new("")]);
        assert_eq!(
            first_on_path(&empty_entry, &cwd, "xcom"),
            Some(cwd.join("xcom"))
        );
        assert_eq!(
            first_on_path(OsStr::new("bin"), &cwd, "xcom"),
            Some(bin.join("xcom"))
        );
        let skips_plain = path_of(&[nonexec.as_os_str(), bin.as_os_str()]);
        assert_eq!(
            first_on_path(&skips_plain, &cwd, "xcom"),
            Some(bin.join("xcom"))
        );
        assert_eq!(first_on_path(nonexec.as_os_str(), &cwd, "xcom"), None);
    }

    #[test]
    fn a_warning_can_carry_its_fix() {
        let check = warn_with_fix("x", "detail", "do this");
        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.fix.as_deref(), Some("do this"));
        let host = HostReport {
            host: "h".into(),
            checks: vec![check],
        };
        assert!(Report::of(vec![host]).ok);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn here_bwrap_warns_with_the_install_fix_when_missing_or_refused() {
        let missing = bwrap_verdict(None);
        assert_eq!(missing.status, Status::Warn);
        assert!(
            missing.detail.starts_with("bwrap is not on PATH"),
            "{missing:?}"
        );
        assert!(missing.detail.contains(ONLY_TO_RUN_HERE), "{missing:?}");
        assert_eq!(missing.fix.as_deref(), Some(BWRAP_FIX));
        let refused = bwrap_verdict(Some(Err("setting up uid map: Permission denied".into())));
        assert_eq!(refused.status, Status::Warn);
        assert!(refused.detail.contains("uid map"), "{refused:?}");
        assert_eq!(bwrap_verdict(Some(Ok(()))).status, Status::Pass);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_bwrap_probe_runs_this_program_read_only_and_nothing_from_path() {
        let args = bwrap_args(Path::new("/opt/xcom/xcom"));
        let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert!(words.contains(&"--unshare-user"), "{words:?}");
        assert!(
            words.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
            "{words:?}"
        );
        assert!(
            !words
                .iter()
                .any(|w| w.contains("dev-bind") || *w == "--bind"),
            "{words:?}"
        );
        assert_eq!(
            &words[words.len() - 3..],
            ["--", "/opt/xcom/xcom", "--version"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_probe_that_hangs_is_stopped_and_says_it_timed_out() {
        let started = std::time::Instant::now();
        let mut sleep = std::process::Command::new("sleep");
        sleep.arg("30");
        let why = run_within(&mut sleep, std::time::Duration::from_millis(200)).unwrap_err();
        assert!(why.contains("did not finish within 0.2 s"), "{why}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        let mut fails = std::process::Command::new("sh");
        fails.args(["-c", "echo refused >&2; exit 3"]);
        let why = run_within(&mut fails, PROBE_LIMIT).unwrap_err();
        assert!(why.starts_with("refused"), "{why}");
        assert_eq!(
            run_within(&mut std::process::Command::new("true"), PROBE_LIMIT),
            Ok(())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_helper_left_behind_holding_stderr_does_not_hold_the_probe() {
        let started = std::time::Instant::now();
        let mut leaves_helper = std::process::Command::new("sh");
        leaves_helper.args(["-c", "sleep 30 & exit 0"]);
        assert_eq!(run_within(&mut leaves_helper, PROBE_LIMIT), Ok(()));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn here_fuse_warns_without_fusermount3_or_the_device() {
        let missing = fuse_verdict(Err("fusermount3 is not on PATH".into()), Ok(()));
        assert_eq!(missing.status, Status::Warn);
        assert!(
            missing.detail.starts_with("fusermount3 is not on PATH"),
            "{missing:?}"
        );
        assert_eq!(missing.fix.as_deref(), Some(FUSE_FIX));
        let no_device = fuse_verdict(
            Ok("/bin/fusermount3".into()),
            Err("/dev/fuse is missing".into()),
        );
        assert_eq!(no_device.status, Status::Warn);
        assert!(
            no_device.detail.starts_with("/dev/fuse is missing"),
            "{no_device:?}"
        );
        assert_eq!(
            fuse_verdict(Ok("/bin/fusermount3".into()), Ok(())).status,
            Status::Pass
        );
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn off_linux_the_platform_note_does_not_fail_the_report() {
        let checks = platform_checks();
        assert!(checks.iter().all(|c| c.status == Status::Warn));
        assert!(checks[0].detail.contains("need Linux"), "{:?}", checks[0]);
    }
}
