#![cfg(target_os = "linux")]
//! `xcom doctor --agent`: the checks of `xcom doctor`, a private directory
//! with the troubleshooting guide and the report, and the person's own
//! coding agent started in it. The agents here are fakes on PATH that
//! record what they were given.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

use common::Scratch;

/// A fake agent: its argv (NUL-separated), its cwd, the files there with
/// their modes, and a copy of each file, under `$FAKE_OUT/NAME.*`.
const FAKE_AGENT: &str = r#"out="$FAKE_OUT/${0##*/}"
printf '%s\0' "$@" > "$out.argv"
pwd > "$out.cwd"
ls -A > "$out.files"
stat -c '%a %n' . AGENTS.md CLAUDE.md doctor-report.json > "$out.modes"
cat AGENTS.md > "$out.AGENTS.md"
cat CLAUDE.md > "$out.CLAUDE.md"
cat doctor-report.json > "$out.report"
exit "${FAKE_EXIT:-0}"
"#;

struct Setup {
    scratch: Scratch,
    fakes: PathBuf,
    tools: PathBuf,
    out: PathBuf,
    tmp: PathBuf,
}

impl Setup {
    fn with_agents(agents: &[&str]) -> Setup {
        let scratch = Scratch::new("doctor-agent");
        let fakes = scratch.path().join("fakes");
        let (out, tmp) = (scratch.path().join("out"), scratch.path().join("tmp"));
        for dir in [&fakes, &out, &tmp] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for agent in agents {
            scratch.script(&format!("fakes/{agent}"), FAKE_AGENT);
        }
        let tools = scratch.tools("tools", &["ls", "stat", "cat"]);
        Setup {
            scratch,
            fakes,
            tools,
            out,
            tmp,
        }
    }

    fn xcom(&self, args: &[&str]) -> Command {
        let path = std::env::join_paths([&self.fakes, &self.tools]).unwrap();
        let mut command = common::xcom(self.scratch.path());
        command
            .args(args)
            .env("PATH", path)
            .env("TMPDIR", &self.tmp)
            .env("FAKE_OUT", &self.out);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.xcom(args).output().unwrap()
    }

    fn recorded(&self, agent: &str, what: &str) -> Option<String> {
        std::fs::read_to_string(self.out.join(format!("{agent}.{what}"))).ok()
    }

    fn argv(&self, agent: &str) -> Option<Vec<String>> {
        let argv = self.recorded(agent, "argv")?;
        Some(argv.split_terminator('\0').map(String::from).collect())
    }
}

fn guide() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/doctor-agent.md");
    std::fs::read_to_string(path).unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn with_no_choice_it_starts_claude_when_both_are_on_path() {
    let setup = Setup::with_agents(&["claude", "codex"]);
    let out = setup.run(&["doctor", "--agent"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(setup.argv("claude").is_some(), "{}", text(&out.stderr));
    assert!(setup.argv("codex").is_none());
}

#[test]
fn with_no_choice_and_no_claude_it_starts_codex() {
    let setup = Setup::with_agents(&["codex"]);
    let out = setup.run(&["doctor", "--agent"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(setup.argv("codex").is_some(), "{}", text(&out.stderr));
}

#[test]
fn asked_for_codex_it_starts_codex_though_claude_is_on_path() {
    let setup = Setup::with_agents(&["claude", "codex"]);
    let out = setup.run(&["doctor", "--agent", "codex"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(setup.argv("codex").is_some(), "{}", text(&out.stderr));
    assert!(setup.argv("claude").is_none());
}

#[test]
fn asked_for_an_agent_that_is_not_on_path_it_starts_none() {
    let setup = Setup::with_agents(&["claude"]);
    let out = setup.run(&["doctor", "--agent", "codex"]);
    assert!(!out.status.success());
    assert!(setup.argv("claude").is_none());
    assert!(text(&out.stderr).contains("codex"), "{}", text(&out.stderr));
}

#[test]
fn with_neither_on_path_it_says_in_one_line_how_to_install_either() {
    let setup = Setup::with_agents(&[]);
    let out = setup.run(&["doctor", "--agent"]);
    assert!(!out.status.success());
    let stderr = text(&out.stderr);
    assert_eq!(stderr.trim_end().lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with("xcom doctor: no agent ran"), "{stderr}");
    assert!(
        stderr.contains("claude") && stderr.contains("codex"),
        "{stderr}"
    );
    let left: Vec<_> = std::fs::read_dir(&setup.tmp).unwrap().collect();
    assert!(left.is_empty(), "made a directory for no agent: {left:?}");
}

#[test]
fn the_agent_starts_in_a_private_dir_with_the_guide_the_import_and_the_report() {
    let setup = Setup::with_agents(&["claude"]);
    let out = setup.run(&["doctor", "--agent", "claude"]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let cwd = PathBuf::from(setup.recorded("claude", "cwd").unwrap().trim());
    assert!(cwd.starts_with(&setup.tmp), "{}", cwd.display());
    let files = setup.recorded("claude", "files").unwrap();
    let mut files: Vec<&str> = files.lines().collect();
    files.sort();
    assert_eq!(files, ["AGENTS.md", "CLAUDE.md", "doctor-report.json"]);
    assert_eq!(
        setup.recorded("claude", "modes").unwrap(),
        "700 .\n600 AGENTS.md\n600 CLAUDE.md\n600 doctor-report.json\n"
    );
    assert_eq!(setup.recorded("claude", "AGENTS.md").unwrap(), guide());
    assert_eq!(
        setup.recorded("claude", "CLAUDE.md").unwrap(),
        "@AGENTS.md\n"
    );

    let report: serde_json::Value =
        serde_json::from_str(&setup.recorded("claude", "report").unwrap()).unwrap();
    let plain = setup.run(&["doctor", "--json"]);
    let plain: serde_json::Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert_eq!(report, plain);

    let argv = setup.argv("claude").unwrap();
    assert_eq!(argv.len(), 1, "{argv:?}");
    assert!(
        argv[0].contains("AGENTS.md") && argv[0].contains("doctor-report.json"),
        "{argv:?}"
    );
    assert!(!cwd.exists(), "the directory outlived the agent");
}

#[test]
fn the_agents_exit_code_is_passed_through() {
    let setup = Setup::with_agents(&["codex"]);
    let out = setup
        .xcom(&["doctor", "--agent"])
        .env("FAKE_EXIT", "7")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", text(&out.stderr));
}

#[test]
fn plain_doctor_starts_no_agent() {
    let setup = Setup::with_agents(&["claude", "codex"]);
    let out = setup.run(&["doctor"]);
    assert!(text(&out.stdout).contains("device_key"));
    assert!(setup.argv("claude").is_none() && setup.argv("codex").is_none());
}

#[test]
fn agent_and_json_do_not_go_together() {
    let setup = Setup::with_agents(&["claude"]);
    let out = setup.run(&["doctor", "--agent", "--json"]);
    assert!(!out.status.success());
    assert!(setup.argv("claude").is_none());
}

#[test]
fn a_tls_worker_with_nothing_paired_fails_worker_paired_and_skips_the_session() {
    let setup = Setup::with_agents(&[]);
    let out = setup.run(&["doctor", "tls:127.0.0.1:1", "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let checks = report["hosts"][0]["checks"].as_array().unwrap();
    let check = |name: &str| checks.iter().find(|c| c["check"] == name).unwrap().clone();
    let paired = check("worker_paired");
    assert_eq!(paired["status"], "fail", "{paired}");
    assert_eq!(paired["detail"], "no device is paired as a worker");
    assert_eq!(
        paired["fix"],
        "on the worker run `xcom id`, then here `xcom trust add ID --name NAME --role worker`"
    );
    assert_eq!(check("tls_session")["status"], "skip");
}
