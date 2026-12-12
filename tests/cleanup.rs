#![cfg(target_os = "linux")]
//! Signals at the terminal or from a kill leave no temporary directories.

mod common;

use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{xcom, Scratch};
use xcom::protocol::{read_frame, Frame};

/// Names in `dir` that xcom created.
fn xcom_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("xcom-"))
        .collect();
    names.sort();
    names
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_killed_agent_removes_its_directory() {
    let tmp = Scratch::new("agent-kill");
    let mut agent = xcom(tmp.path())
        .args(["worker", "--stdio"])
        .env("TMPDIR", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open: a closed stdin is the agent's other, orderly way to end.
    let stdin = agent.stdin.take();
    let mut frames = agent.stdout.take().unwrap();
    assert!(matches!(read_frame(&mut frames), Ok(Some(Frame::Hello(_)))));
    assert_eq!(
        xcom_entries(tmp.path()).len(),
        1,
        "{:?}",
        xcom_entries(tmp.path())
    );
    xcom::signals::send(agent.id(), libc::SIGTERM).unwrap();
    let status = agent.wait().unwrap();
    drop(stdin);
    assert_eq!(status.signal(), Some(libc::SIGTERM), "{status:?}");
    assert_eq!(xcom_entries(tmp.path()), Vec::<String>::new());
}

#[test]
fn ctrl_c_at_the_terminal_leaves_no_directories() {
    let tmp = Scratch::new("ctrl-c");
    let mut run = xcom(tmp.path())
        .args(["run", "--workers", "loopback", "--", "sleep", "30"])
        .env("TMPDIR", tmp.path())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    wait_for("the run and agent directories", || {
        let names = xcom_entries(tmp.path());
        names.iter().any(|n| n.starts_with("xcom-run-"))
            && names.iter().any(|n| n.starts_with("xcom-agent-"))
    });
    // What a terminal does on Ctrl-C: the signal goes to the whole group.
    xcom::signals::send_group(run.id(), libc::SIGINT).unwrap();
    let status = run.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    wait_for("the directories to go", || {
        xcom_entries(tmp.path()).is_empty()
    });
}
