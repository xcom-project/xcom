#![cfg(target_os = "linux")]
//! Drives `xcom worker --stdio` directly with frames.

mod common;

use std::path::PathBuf;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use common::{xcom, Scratch};
use xcom::protocol::{read_frame, write_frame, ExitStatus, Frame, ProcId, Spawn, PROTOCOL_VERSION};

const WAIT: Duration = Duration::from_secs(30);

struct AgentUnderTest {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Frame>,
    _state: Scratch,
}

impl AgentUnderTest {
    fn start() -> Self {
        Self::start_reading_after(Duration::ZERO)
    }

    /// As `start`, but home reads nothing from the agent for `stall`, so the
    /// agent's stdout pipe fills and its sends block.
    fn start_reading_after(stall: Duration) -> Self {
        let state = Scratch::new("agent-state");
        let mut child = xcom(state.path())
            .args(["worker", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, frames) = mpsc::channel();
        std::thread::spawn(move || {
            std::thread::sleep(stall);
            while let Ok(Some(frame)) = read_frame(&mut stdout) {
                if tx.send(frame).is_err() {
                    return;
                }
            }
        });
        AgentUnderTest {
            child,
            stdin,
            frames,
            _state: state,
        }
    }

    fn send(&mut self, frame: Frame) {
        write_frame(&mut self.stdin, &frame).unwrap();
    }

    fn spawn_sh(&mut self, id: ProcId, script: &str) {
        self.spawn_sh_at(id, script, 0);
    }

    fn spawn_sh_at(&mut self, id: ProcId, script: &str, nice: i32) {
        self.send(Frame::Spawn(Spawn {
            id,
            argv: vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                script.as_bytes().to_vec(),
            ],
            cwd: b"/".to_vec(),
            env: vec![
                (
                    b"PATH".to_vec(),
                    std::env::var("PATH").unwrap().into_bytes(),
                ),
                (
                    b"CARGO_MAKEFLAGS".to_vec(),
                    b"-j --jobserver-fds=3,4 --jobserver-auth=3,4".to_vec(),
                ),
            ],
            nice,
        }));
    }

    fn next(&self) -> Frame {
        self.frames
            .recv_timeout(WAIT)
            .expect("agent sent no frame in time")
    }

    /// Frames for `id` up to and including its Exit, skipping heartbeats.
    fn run_to_exit(&self, id: ProcId) -> ProcessResult {
        self.run_to_exit_within(id, WAIT)
            .expect("agent sent no Exit in time")
    }

    /// As `run_to_exit`, or `None` when no Exit comes within `limit`.
    fn run_to_exit_within(&self, id: ProcId, limit: Duration) -> Option<ProcessResult> {
        let until = std::time::Instant::now() + limit;
        let mut result = ProcessResult::default();
        loop {
            let left = until.saturating_duration_since(std::time::Instant::now());
            match self.frames.recv_timeout(left).ok()? {
                Frame::Started { id: i, .. } if i == id => result.started = true,
                Frame::Stdout { id: i, bytes } if i == id => result.stdout.extend(bytes),
                Frame::Stderr { id: i, bytes } if i == id => result.stderr.extend(bytes),
                Frame::Exit { id: i, status } if i == id => {
                    result.status = Some(status);
                    return Some(result);
                }
                Frame::Error { id: i, message } if i == id => panic!("agent error: {message}"),
                _ => {}
            }
        }
    }
}

impl Drop for AgentUnderTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default, Debug)]
struct ProcessResult {
    started: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    status: Option<ExitStatus>,
}

fn started_agent() -> AgentUnderTest {
    let agent = AgentUnderTest::start();
    match agent.next() {
        Frame::Hello(hello) => {
            assert_eq!(hello.version, PROTOCOL_VERSION);
            assert!(hello.threads >= 1);
        }
        other => panic!("expected hello, got {other:?}"),
    }
    agent
}

#[test]
fn streams_output_and_reports_exit_code() {
    let mut agent = started_agent();
    agent.spawn_sh(1, "printf out; printf err >&2; printf '\\000\\377'; exit 3");
    let result = agent.run_to_exit(1);
    assert!(result.started);
    assert_eq!(result.stdout, b"out\x00\xff");
    assert_eq!(result.stderr, b"err");
    assert_eq!(result.status, Some(ExitStatus::Code(3)));
}

#[test]
fn forwards_signals_and_reports_the_killing_signal() {
    let mut agent = started_agent();
    agent.spawn_sh(2, "exec sleep 60");
    loop {
        if let Frame::Started { id: 2, .. } = agent.next() {
            break;
        }
    }
    agent.send(Frame::Signal { id: 2, signo: 15 });
    assert_eq!(agent.run_to_exit(2).status, Some(ExitStatus::Signal(15)));
}

/// Field 19 of /proc/self/stat, after the command name in parentheses.
const PRINT_NICE: &str = "s=$(cat /proc/self/stat); set -- ${s##*) }; shift 16; printf %s \"$1\"";

#[test]
fn the_child_runs_at_the_stubs_niceness_not_the_agents() {
    // The agent inherits this test's niceness; the build host runs the suite at 10.
    let base = rustix::process::getpriority_process(None).unwrap();
    let mut agent = started_agent();
    agent.spawn_sh_at(6, PRINT_NICE, base + 3);
    assert_eq!(
        agent.run_to_exit(6).stdout,
        (base + 3).to_string().as_bytes()
    );
    // Without privilege a process cannot be made nicer than the agent; it
    // keeps the agent's niceness and still runs.
    agent.spawn_sh_at(7, PRINT_NICE, base - 1);
    assert_eq!(agent.run_to_exit(7).stdout, base.to_string().as_bytes());
}

#[test]
fn gives_the_child_this_boxs_jobserver() {
    let mut agent = started_agent();
    agent.spawn_sh(3, "printf '%s|%s' \"$CARGO_MAKEFLAGS\" \"$MAKEFLAGS\"");
    let out = String::from_utf8(agent.run_to_exit(3).stdout).unwrap();
    let (cargo, make) = out.split_once('|').unwrap();
    assert_eq!(cargo, make);
    assert!(cargo.starts_with("-j --jobserver-fds="), "{cargo}");
    let fifo = cargo.rsplit_once("--jobserver-auth=fifo:").unwrap().1;
    assert!(
        std::path::Path::new(fifo).exists(),
        "fifo {fifo} missing while the agent runs"
    );
    assert!(
        !cargo.contains("--jobserver-auth=3,4"),
        "home's jobserver leaked: {cargo}"
    );
}

#[test]
fn a_child_can_take_and_return_a_token() {
    let mut agent = started_agent();
    let script = "f=${CARGO_MAKEFLAGS##*fifo:}; exec 5<>\"$f\"; \
                  t=$(dd bs=1 count=1 <&5 2>/dev/null); printf %s \"$t\" >&5; printf 'took %s' \"$t\"";
    agent.spawn_sh(4, script);
    assert_eq!(agent.run_to_exit(4).stdout, b"took +");
}

#[test]
fn sends_heartbeats() {
    let agent = started_agent();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if let Frame::Heartbeat { capacity_milli, .. } = agent.next() {
            // Nothing runs and nothing has probed: O is max(0, no probe).
            assert_eq!(capacity_milli, 0);
            return;
        }
    }
    panic!("no heartbeat in 10 s");
}

#[test]
fn a_missing_program_is_an_error_frame() {
    let mut agent = started_agent();
    agent.send(Frame::Spawn(Spawn {
        id: 5,
        argv: vec![b"/nonexistent/rustc".to_vec()],
        cwd: b"/".to_vec(),
        env: vec![],
        nice: 0,
    }));
    loop {
        match agent.next() {
            Frame::Error { id: 5, message } => {
                assert!(message.contains("/nonexistent/rustc"), "{message}");
                return;
            }
            Frame::Exit { id: 5, .. } => panic!("exit instead of error"),
            _ => {}
        }
    }
}

/// Whether `pid` is gone or only a zombie that nothing has reaped yet.
fn is_gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

/// Kills the process whose pid a script wrote to a file, so a failed test
/// leaves no sleeper behind.
struct KillOnDrop(PathBuf);

impl KillOnDrop {
    fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(&self.0).ok()?.trim().parse().ok()
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            let _ = xcom::signals::send(pid, libc::SIGKILL);
        }
    }
}

#[test]
fn a_program_that_leaves_a_child_holding_its_output_still_gets_its_exit() {
    let dir = Scratch::new("holder");
    let pid_file = KillOnDrop(dir.path().join("pid"));
    let mut agent = started_agent();
    // The sleep keeps the pipes open long after the shell has exited.
    let script = format!(
        "printf hi; sleep 300 & echo $! > {}; exit 0",
        pid_file.0.display()
    );
    agent.spawn_sh(10, &script);
    let result = agent
        .run_to_exit_within(10, Duration::from_secs(10))
        .expect("no Exit within 10 s of a program that left a child holding its output");
    assert_eq!(result.status, Some(ExitStatus::Code(0)));
    assert_eq!(result.stdout, b"hi");
    let pid = pid_file.pid().expect("the script wrote the sleeper's pid");
    let until = std::time::Instant::now() + Duration::from_secs(3);
    while !is_gone(pid) {
        assert!(
            std::time::Instant::now() < until,
            "the child {pid} is still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_holder_that_left_the_group_cannot_send_output_after_the_exit() {
    let dir = Scratch::new("setsid-holder");
    let pid_file = KillOnDrop(dir.path().join("pid"));
    let mut agent = started_agent();
    // The holder is in a session of its own, so the group kill misses it. It
    // writes after the exit has gone.
    let script = format!(
        "printf hi; setsid sh -c 'echo $$ > {}; sleep 6; echo late' & exit 0",
        pid_file.0.display()
    );
    agent.spawn_sh(11, &script);
    let result = agent
        .run_to_exit_within(11, Duration::from_secs(10))
        .expect("no Exit within 10 s");
    assert_eq!(result.status, Some(ExitStatus::Code(0)));
    let until = std::time::Instant::now() + Duration::from_secs(8);
    while let Ok(frame) = agent
        .frames
        .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
    {
        assert!(
            !matches!(
                &frame,
                Frame::Stdout { id: 11, .. } | Frame::Stderr { id: 11, .. }
            ),
            "output for process 11 after its Exit: {frame:?}"
        );
    }
}

/// An agent runs `script`, which exits at once and leaves a holder that
/// writes every 0.3 s, and the Exit must still arrive.
fn exit_despite_a_chatty_holder(id: ProcId, script: &str) {
    let mut agent = started_agent();
    agent.spawn_sh(id, script);
    let result = agent
        .run_to_exit_within(id, Duration::from_secs(10))
        .expect("blocked Exit: no Exit within 10 s of a holder that keeps writing");
    assert_eq!(result.status, Some(ExitStatus::Code(0)));
    assert!(result.stdout.starts_with(b"hi"));
}

#[test]
fn a_holder_that_keeps_writing_cannot_block_the_exit() {
    exit_despite_a_chatty_holder(
        13,
        "printf hi; (while true; do echo tick; sleep 0.3; done) & exit 0",
    );
}

#[test]
fn a_holder_that_left_the_group_and_keeps_writing_cannot_block_the_exit() {
    exit_despite_a_chatty_holder(
        14,
        "printf hi; setsid sh -c 'while true; do echo tick; sleep 0.3; done' & exit 0",
    );
}

/// One agent whose home reads nothing for 8 s, longer than both pump graces,
/// while a process exits with output left in its pipes.
fn slow_home_run() -> ProcessResult {
    // Fills the pipe to home, the pump's chunk and the pipe from the process,
    // so the process exits while its pumps are blocked in `send`.
    let mut agent = AgentUnderTest::start_reading_after(Duration::from_secs(8));
    agent.spawn_sh(12, "head -c 150000 /dev/zero; echo END >&2; exit 0");
    agent.run_to_exit(12)
}

#[test]
fn output_a_slow_home_has_not_read_is_delivered_before_the_exit() {
    // Whether the output survives depends on which thread wins a lock when
    // home starts reading, so one run proves little. Twelve at once cost 8 s.
    let runs: Vec<_> = (0..12).map(|_| std::thread::spawn(slow_home_run)).collect();
    for run in runs {
        let result = run.join().unwrap();
        assert_eq!(result.status, Some(ExitStatus::Code(0)));
        assert_eq!(result.stdout.len(), 150_000);
        assert_eq!(result.stderr, b"END\n");
    }
}
