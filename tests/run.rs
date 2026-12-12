#![cfg(target_os = "linux")]
//! `xcom run` end to end over a loopback worker, with a fake rustc whose
//! behaviour the test picks through `FAKE_RUSTC`.

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{xcom, Scratch, XCOM};

const FAKE_RUSTC: &str = r#"
on_worker() { tr '\0' ' ' </proc/$PPID/cmdline | grep -q ' worker --stdio'; }
printf 'to-stdout\n'
printf 'to-stderr\n' >&2
case "$FAKE_RUSTC" in
  lose) on_worker && { sleep 0.5; kill -KILL $PPID; while :; do sleep 0.1; done; } ;;
  stop) on_worker && { sleep 0.5; kill -STOP $PPID; while :; do sleep 0.1; done; } ;;
  diverge) on_worker && { echo remote-only; sleep 0.5; kill -KILL $PPID; while :; do sleep 0.1; done; } ;;
  exit7) exit 7 ;;
  die) kill -TERM $$ ;;
  trap) trap 'echo got-term >&2; exit 9' TERM; while :; do sleep 0.1; done ;;
  sockets) ls -l /proc/$$/fd | grep -c 'socket:' ;;
  slow) sleep 0.6 ;;
  env) printf '%s\0' "$@"; env -0 | sort -z ;;
esac
exit 0
"#;

struct Fixture {
    dir: Scratch,
    rustc: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = Scratch::new(name);
        let rustc = dir.script("rustc", FAKE_RUSTC);
        let log = dir.path().join("xcom.jsonl");
        Fixture { dir, rustc, log }
    }

    /// `xcom run --workers loopback --place MODE --log LOG -- COMMAND...`
    fn run(&self, place: &str, command: &[&str]) -> Command {
        let mut cmd = xcom(self.dir.path());
        cmd.current_dir(self.dir.path())
            .args(["run", "--workers", "loopback", "--place", place, "--log"])
            .arg(&self.log)
            .arg("--")
            .args(command);
        cmd
    }

    fn rustc(&self) -> &str {
        self.rustc.to_str().unwrap()
    }

    fn log_lines(&self) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(&self.log).unwrap();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn remote_process_output_and_exit_code_pass_through() {
    let fx = Fixture::new("pass");
    let out = fx
        .run(
            "remote",
            &[
                XCOM,
                "exec",
                "--",
                fx.rustc(),
                "--crate-name",
                "fake",
                "--crate-type",
                "lib",
            ],
        )
        .env("FAKE_RUSTC", "exit7")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr_of(&out));
    assert_eq!(out.stdout, b"to-stdout\n");
    assert_eq!(stderr_of(&out), "to-stderr\n");
    let log = fx.log_lines();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["placement"], "remote");
    assert_eq!(log[0]["worker"], "loopback");
    assert_eq!(log[0]["crate"], "fake");
    assert_eq!(log[0]["reason"], "forced_remote");
    assert_eq!(log[0]["exit"], 7);
    assert_eq!(log[0]["rerun"], false);
}

const UNIT: &str = "printf 'unit %s\\n' \"$1\"\n";

#[test]
fn a_program_named_by_xcom_place_is_placed_and_one_not_named_stays_home() {
    let fx = Fixture::new("program");
    let unit = fx.dir.script("unit", UNIT);
    let unit = unit.to_str().unwrap();
    let placed = fx
        .run("remote", &[XCOM, "exec", "--", unit, "17"])
        .env("XCOM_PLACE", unit)
        .output()
        .unwrap();
    assert_eq!(
        placed.status.code(),
        Some(0),
        "stderr: {}",
        stderr_of(&placed)
    );
    assert_eq!(placed.stdout, b"unit 17\n");
    let log = fx.log_lines();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["placement"], "remote", "{log:?}");
    assert_eq!(log[0]["worker"], "loopback");

    let home = fx
        .run("remote", &[XCOM, "exec", "--", unit, "18"])
        .output()
        .unwrap();
    assert_eq!(home.stdout, b"unit 18\n");
    let log = fx.log_lines();
    assert_eq!(log[0]["placement"], "home", "{log:?}");
    assert_eq!(log[0]["reason"], "not_rustc");
}

#[test]
fn xcom_place_refuses_a_relative_program() {
    let fx = Fixture::new("program-relative");
    let out = fx
        .run("remote", &["true"])
        .env("XCOM_PLACE", "unit")
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
    assert!(
        stderr_of(&out).contains("not an absolute path"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn a_home_placement_logs_every_live_workers_capacity_count_and_speed() {
    let fx = Fixture::new("home-log");
    let out = fx
        .run(
            "home",
            &[XCOM, "exec", "--", fx.rustc(), "--crate-type", "lib"],
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let log = fx.log_lines();
    assert_eq!(log[0]["placement"], "home", "{log:?}");
    assert_eq!(log[0]["worker_capacity"], serde_json::Value::Null);
    let workers = log[0]["workers"].as_array().expect("a workers array");
    assert_eq!(workers.len(), 1, "{workers:?}");
    assert_eq!(workers[0]["name"], "loopback");
    assert!(
        workers[0]["capacity"].as_f64().unwrap() > 0.0,
        "{workers:?}"
    );
    assert_eq!(workers[0]["running"], 0);
    assert!(workers[0]["speed"].as_f64().unwrap() > 0.0, "{workers:?}");
}

#[test]
fn wrapper_form_is_the_stub() {
    let fx = Fixture::new("wrapper");
    let out = fx
        .run("remote", &[XCOM, fx.rustc(), "--crate-type", "rlib"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    assert_eq!(out.stdout, b"to-stdout\n");
    assert_eq!(fx.log_lines()[0]["placement"], "remote");
}

#[test]
fn death_by_signal_is_raised_again() {
    let fx = Fixture::new("die");
    let out = fx
        .run(
            "remote",
            &[XCOM, "exec", "--", fx.rustc(), "--crate-type", "lib"],
        )
        .env("FAKE_RUSTC", "die")
        .output()
        .unwrap();
    assert_eq!(out.status.signal(), Some(15), "status {:?}", out.status);
    assert_eq!(fx.log_lines()[0]["signal"], 15);
}

#[test]
fn stub_forwards_sigterm_to_the_remote_process() {
    let fx = Fixture::new("sigterm");
    let script = r#""$1" exec -- "$2" --crate-type lib & p=$!; sleep 2; kill -TERM $p; wait $p; echo "code=$?""#;
    let out = fx
        .run("remote", &["sh", "-c", script, "sh", XCOM, fx.rustc()])
        .env("FAKE_RUSTC", "trap")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.ends_with("code=9\n"),
        "stdout {stdout:?} stderr {}",
        stderr_of(&out)
    );
    assert!(stderr_of(&out).contains("got-term"));
}

#[test]
fn ineligible_process_runs_at_home_with_its_reason() {
    let fx = Fixture::new("home");
    let out = fx
        .run(
            "auto",
            &[XCOM, "exec", "--", fx.rustc(), "--crate-type", "bin"],
        )
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    assert_eq!(out.stdout, b"to-stdout\n");
    let log = fx.log_lines();
    assert_eq!(log[0]["placement"], "home");
    assert_eq!(log[0]["reason"], "crate_type_bin");
    assert!(log[0]["exit"].is_null());
}

#[test]
fn run_sets_wrapper_socket_and_jobs() {
    let fx = Fixture::new("env");
    let script = r#"printf '%s|%s|%s' "$RUSTC_WRAPPER" "${XCOM_SOCK:+set}" "$CARGO_BUILD_JOBS""#;
    let out = fx
        .run("auto", &["sh", "-c", script])
        .env_remove("CARGO_BUILD_JOBS")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let fields: Vec<&str> = stdout.split('|').collect();
    let wrapper = std::fs::canonicalize(fields[0]).unwrap();
    assert_eq!(wrapper, std::fs::canonicalize(XCOM).unwrap());
    assert_eq!(fields[1], "set");
    // Home has one slot fewer than its threads; the loopback worker has all of them.
    let threads = std::thread::available_parallelism().unwrap().get();
    let jobs: usize = fields[2].parse().unwrap();
    assert!(
        (threads + 1..=2 * threads).contains(&jobs),
        "home's slots plus the loopback worker's: {jobs} jobs for {threads} threads"
    );
}

#[test]
fn without_workers_everything_runs_home_after_one_warning() {
    let fx = Fixture::new("noworker");
    // A state directory of its own: a box whose own xcom has paired a worker
    // would otherwise search for it and warn twice.
    let out = xcom(fx.dir.path())
        .current_dir(fx.dir.path())
        .env_remove("XCOM_WORKER_SOURCE")
        .args(["run", "--", "sh", "-c", "exit 4"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(4));
    let stderr = stderr_of(&out);
    assert_eq!(stderr.matches("xcom:").count(), 1, "{stderr}");
    assert!(stderr.contains("no reachable worker"), "{stderr}");
}

#[test]
fn xcom_failure_before_the_command_is_125() {
    let scratch = Scratch::new("unknown-worker");
    let out = xcom(scratch.path())
        .args(["run", "--workers", "no such box", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(
        stderr_of(&out).starts_with("xcom: unknown worker: 'no such box'"),
        "{}",
        stderr_of(&out)
    );
}

/// A placed lib whose fake rustc does `mode` to its worker, with `extra`
/// options for `xcom run`.
fn run_losing(fx: &Fixture, mode: &str, extra: &[&str]) -> Output {
    xcom(fx.dir.path())
        .current_dir(fx.dir.path())
        .args(["run", "--workers", "loopback", "--place", "remote", "--log"])
        .arg(&fx.log)
        .args(extra)
        .args(["--", XCOM, "exec", "--", fx.rustc(), "--crate-type", "lib"])
        .env("FAKE_RUSTC", mode)
        .output()
        .unwrap()
}

fn assert_rerun_once(fx: &Fixture, out: &Output, reason: &str) {
    let stderr = stderr_of(out);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert_eq!(out.stdout, b"to-stdout\n", "stdout was not deduplicated");
    assert_eq!(stderr.matches("to-stderr").count(), 1, "{stderr}");
    assert!(stderr.contains(&format!("lost ({reason})")), "{stderr}");
    let log = fx.log_lines();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["placement"], "remote");
    assert_eq!(log[0]["rerun"], true);
    assert_eq!(log[0]["rerun_reason"], reason);
}

#[test]
fn a_killed_agent_reruns_at_home_and_cargo_reads_each_byte_once() {
    let fx = Fixture::new("lose");
    let out = run_losing(&fx, "lose", &[]);
    assert_rerun_once(&fx, &out, "agent_exit");
}

#[test]
fn a_stopped_agent_times_out_and_reruns_at_home() {
    let fx = Fixture::new("stop");
    let out = run_losing(&fx, "stop", &[]);
    assert_rerun_once(&fx, &out, "heartbeat_timeout");
}

#[test]
fn a_rerun_that_differs_from_what_cargo_read_fails_with_125() {
    let fx = Fixture::new("diverge");
    let out = run_losing(&fx, "diverge", &[]);
    assert_eq!(out.status.code(), Some(125));
    assert!(
        stderr_of(&out).contains("wrote other stdout"),
        "{}",
        stderr_of(&out)
    );
}

#[test]
fn without_rerun_a_lost_worker_fails_the_process() {
    let fx = Fixture::new("norerun");
    let out = run_losing(&fx, "lose", &["--fault", "no-rerun"]);
    assert_eq!(out.status.code(), Some(125), "stderr: {}", stderr_of(&out));
    assert_eq!(fx.log_lines()[0]["rerun"], false);
}

fn run_home_bin(fx: &Fixture, mode: &str) -> Output {
    fx.run(
        "auto",
        &[XCOM, "exec", "--", fx.rustc(), "--crate-type", "bin"],
    )
    .env("FAKE_RUSTC", mode)
    .output()
    .unwrap()
}

#[test]
fn a_home_process_does_not_inherit_the_broker_connection() {
    let fx = Fixture::new("cloexec");
    let out = run_home_bin(&fx, "sockets");
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    assert_eq!(out.stdout, b"to-stdout\n0\n");
}

#[test]
fn a_home_process_is_counted_until_it_exits() {
    let fx = Fixture::new("lifetime");
    let out = run_home_bin(&fx, "slow");
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let wall = fx.log_lines()[0]["wall_ms"].as_u64().unwrap();
    assert!(
        wall >= 500,
        "wall_ms {wall}: the broker stopped waiting at exec"
    );
}

#[test]
fn wrapper_form_without_a_session_runs_at_home() {
    let fx = Fixture::new("nosock");
    let out = xcom(fx.dir.path())
        .arg(fx.rustc())
        .args(["--crate-type", "lib"])
        .env_remove("XCOM_SOCK")
        .env("FAKE_RUSTC", "exit7")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "stderr: {}", stderr_of(&out));
    assert_eq!(out.stdout, b"to-stdout\n");
}

#[test]
fn missing_command_is_127() {
    let scratch = Scratch::new("missing-command");
    let out = xcom(scratch.path())
        .args(["run", "--", "/nonexistent/cmd"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
}

#[test]
fn exec_probe_closes_its_fd_in_the_exec() {
    let script = r#"exec 9>/dev/null; exec "$1" exec-probe --fd 9 -- sh -c '[ -e /proc/self/fd/9 ] && echo open || echo closed'"#;
    let out = Command::new("sh")
        .args(["-c", script, "sh", XCOM])
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"closed\n", "stderr: {}", stderr_of(&out));
}

/// What the fake rustc prints in mode `env` under `xcom run --place PLACE`,
/// with home's own session socket left out: it names each run's directory.
fn argv_and_env(fx: &Fixture, (place, extra): (&str, &[&str])) -> Vec<String> {
    let out = xcom(fx.dir.path())
        .current_dir(fx.dir.path())
        .args(["run", "--workers", "loopback", "--place", place, "--log"])
        .arg(&fx.log)
        .args(extra)
        .args(["--", XCOM, "exec", "--", fx.rustc(), "--crate-type", "lib"])
        .args(["--crate-name", "two words", "--", "-x"])
        .env("FAKE_RUSTC", "env")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let fields = out.stdout.split(|b| *b == 0);
    let fields = fields.map(|f| String::from_utf8_lossy(f).into_owned());
    let fields = fields.filter(|f| !f.starts_with("XCOM_SOCK="));
    fields.map(|f| without_run_dir(&f)).collect()
}

/// A jobserver variable names a file in this run's directory, which differs
/// between runs; keep the file's name.
fn without_run_dir(field: &str) -> String {
    match field.split_once('=') {
        Some((key, value)) if key.ends_with("MAKEFLAGS") => {
            let name = value.rsplit('/').next().unwrap_or(value);
            format!("{key}=...{name}")
        }
        _ => field.to_string(),
    }
}

#[test]
fn a_rerun_sees_the_argv_and_environment_a_home_placement_sees() {
    let fx = Fixture::new("argv-env");
    let home = argv_and_env(&fx, ("home", &[]));
    let rerun = argv_and_env(&fx, ("remote", &["--fault", "rerun-placed"]));
    assert!(home.iter().any(|f| f == "two words"), "{home:?}");
    assert!(home.iter().any(|f| f.starts_with("PATH=")), "{home:?}");
    let only_home: Vec<_> = home.iter().filter(|f| !rerun.contains(f)).collect();
    let only_rerun: Vec<_> = rerun.iter().filter(|f| !home.contains(f)).collect();
    assert_eq!((&only_home, &only_rerun), (&vec![], &vec![]));
    assert_eq!(rerun, home);
}

/// Every file under `dir`, relative, with its bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(at) = todo.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_path_buf();
                files.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// Builds the fixture workspace under `xcom run` into `ws/target`, then
/// moves the result to `ws/<name>`, so both builds use the same paths.
fn build_ws(ws: &Path, (name, xcom_args): (&str, &[&str])) -> PathBuf {
    let out = xcom(ws.parent().unwrap())
        .current_dir(ws)
        .arg("run")
        .args(xcom_args)
        .args(["--", "cargo", "build", "--release", "--offline", "-q"])
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", ws.join("target"))
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_MAKEFLAGS")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_INCREMENTAL")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let kept = ws.join(name);
    std::fs::rename(ws.join("target"), &kept).unwrap();
    kept
}

/// Hypothesis (b) for the M5 `.so` that came out 64 bytes larger: the
/// rerun path itself links differently from a home placement.
#[test]
fn a_rerun_builds_what_a_home_placement_builds_proc_macro_included() {
    let dir = Scratch::new("rerun-ws");
    let ws = dir.path().join("ws");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ws");
    let copied = Command::new("cp")
        .arg("-R")
        .arg(&fixture)
        .arg(&ws)
        .status()
        .unwrap();
    assert!(copied.success());
    let log = dir.path().join("rerun.jsonl");
    let home = build_ws(&ws, ("home", &["--workers", "loopback", "--place", "home"]));
    let mut rerun_args = vec!["--workers", "loopback", "--place", "remote"];
    rerun_args.extend(["--fault", "rerun-placed", "--log", log.to_str().unwrap()]);
    let rerun = build_ws(&ws, ("rerun", &rerun_args));
    let text = std::fs::read_to_string(&log).unwrap();
    let macro_reruns = text.lines().filter(|l| {
        l.contains("\"crate\":\"xmacro\"") && l.contains("\"rerun_reason\":\"forced\"")
    });
    assert!(macro_reruns.count() >= 1, "{text}");
    let (home, rerun) = (tree(&home.join("release")), tree(&rerun.join("release")));
    assert_eq!(
        home.keys().collect::<Vec<_>>(),
        rerun.keys().collect::<Vec<_>>()
    );
    let differ: Vec<_> = home.keys().filter(|k| home[*k] != rerun[*k]).collect();
    assert!(differ.is_empty(), "differ: {differ:?}");
    assert!(home.keys().any(|k| k.to_string_lossy().ends_with(".so")));
}

/// The value of `name` in the NUL-separated `KEY=VALUE` entries `FAKE_RUSTC=env` prints.
fn env_entry(stdout: &[u8], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let text = String::from_utf8_lossy(stdout);
    text.split('\0')
        .find_map(|entry| entry.strip_prefix(&prefix).map(str::to_string))
}

#[test]
fn cargo_gets_the_shared_jobserver_and_a_home_process_its_own() {
    let fx = Fixture::new("jobservers");
    let script = r#"printf '%s\n' "$CARGO_MAKEFLAGS"; "$1" exec -- "$2" --crate-type bin"#;
    let out = fx
        .run("auto", &["sh", "-c", script, "sh", XCOM, fx.rustc()])
        .env("FAKE_RUSTC", "env")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let newline = out.stdout.iter().position(|b| *b == b'\n').unwrap();
    let shared = String::from_utf8_lossy(&out.stdout[..newline]).into_owned();
    assert!(
        shared.contains("--jobserver-fds=") && shared.contains("shared.fifo"),
        "{shared}"
    );
    let rest = &out.stdout[newline + 1..];
    let own = env_entry(rest, "CARGO_MAKEFLAGS").unwrap();
    assert!(
        own.ends_with("/jobserver.fifo") && !own.contains("--jobserver-fds"),
        "{own}"
    );
    assert_eq!(env_entry(rest, "MAKEFLAGS").unwrap(), own);
    assert_eq!(env_entry(rest, "MFLAGS"), None);
}

/// The first CPU this process may run on, for `taskset -c`: a box or a
/// container can leave CPU 0 out of the allowed set, and pinning to it then fails.
fn first_allowed_cpu() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let list = status
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
        .unwrap()
        .trim();
    list.split([',', '-']).next().unwrap().to_string()
}

/// Home and one loopback worker, one thread each: two slots in all.
fn run_on_one_thread_boxes(fx: &Fixture, script: &str) -> Output {
    let mut taskset = Command::new("taskset");
    common::isolate(&mut taskset, fx.dir.path())
        .args(["-c", &first_allowed_cpu(), XCOM])
        .current_dir(fx.dir.path())
        .args(["run", "--workers", "loopback", "--log"])
        .arg(&fx.log)
        .args(["--", "sh", "-c", script, "sh", XCOM, fx.rustc()])
        .env("FAKE_RUSTC", "slow")
        .output()
        .unwrap()
}

#[test]
fn a_process_waits_for_a_slot_only_when_no_box_has_one() {
    let fx = Fixture::new("slots");
    let one = r#""$1" exec -- "$2" --crate-type lib"#;
    let script = format!("{one} & {one} & {one} & wait");
    let out = run_on_one_thread_boxes(&fx, &script);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_of(&out));
    let log = fx.log_lines();
    assert_eq!(log.len(), 3, "{log:?}");
    // Each box takes one process at once, so the third waits for a 0.6 s
    // process to end; the first two do not wait for it.
    let mut waits: Vec<u64> = log
        .iter()
        .map(|l| l["queue_ms"].as_u64().unwrap())
        .collect();
    waits.sort_unstable();
    assert!(waits[2] >= 400, "the third did not wait: {waits:?}");
    assert!(waits[1] < 400, "the second waited: {waits:?}");
    let places: Vec<&str> = log
        .iter()
        .map(|l| l["placement"].as_str().unwrap())
        .collect();
    assert!(
        places.contains(&"home") && places.contains(&"remote"),
        "{places:?}"
    );
}
