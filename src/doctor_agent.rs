//! `xcom doctor --agent`: hands the report of `xcom doctor` to the person's
//! own coding agent, started in a private directory that holds a guide to
//! fixing xcom (`docs/doctor-agent.md`) and the report. xcom itself sends
//! nothing over the network; what the agent sends is between the person
//! and their agent.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::private_dir::PrivateDir;
use crate::shell;

/// The troubleshooting guide, written as the agent's AGENTS.md.
pub const GUIDE: &str = include_str!("../docs/doctor-agent.md");
/// Claude Code reads CLAUDE.md, not AGENTS.md; this imports the one guide.
const CLAUDE_MD: &str = "@AGENTS.md\n";
const REPORT: &str = "doctor-report.json";

/// No agent CLI is on PATH: the shell's code for a command not found. The
/// agent's own status passes through, so every case where no agent ran
/// also ends with a line that starts `xcom doctor: no agent ran`.
pub const NO_AGENT: i32 = 127;
/// xcom failed before the agent started.
const FAILED: i32 = 125;

/// A coding agent's command line program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum AgentCli {
    /// Claude Code.
    Claude,
    /// OpenAI Codex CLI.
    Codex,
}

impl AgentCli {
    /// Tried in this order when the person names none.
    const ORDER: [AgentCli; 2] = [AgentCli::Claude, AgentCli::Codex];

    fn program(self) -> &'static str {
        match self {
            AgentCli::Claude => "claude",
            AgentCli::Codex => "codex",
        }
    }

    fn install(self) -> &'static str {
        match self {
            AgentCli::Claude => "npm install -g @anthropic-ai/claude-code",
            AgentCli::Codex => "npm install -g @openai/codex",
        }
    }
}

/// An agent CLI found on PATH.
pub struct Agent {
    cli: AgentCli,
    program: PathBuf,
}

/// What the agent is given: the report, and the line that checks again.
pub struct Handoff {
    pub report_json: String,
    pub recheck: Vec<String>,
}

/// The agent `requested`, or the first of `AgentCli::ORDER` on PATH; the
/// error is one line that says how to install one.
pub fn find(requested: Option<AgentCli>) -> Result<Agent, String> {
    let candidates = match requested {
        Some(cli) => vec![cli],
        None => AgentCli::ORDER.to_vec(),
    };
    let found = candidates
        .iter()
        .find_map(|&cli| shell::find(cli.program()).map(|program| Agent { cli, program }));
    found.ok_or_else(|| not_found(requested))
}

fn not_found(requested: Option<AgentCli>) -> String {
    match requested {
        Some(cli) => format!(
            "xcom doctor: no agent ran: {} is not on PATH; install it with `{}`, or leave out the \
             agent's name",
            cli.program(),
            cli.install()
        ),
        None => format!(
            "xcom doctor: no agent ran: --agent needs Claude Code or Codex on PATH; install one \
             with `{}` or `{}`",
            AgentCli::Claude.install(),
            AgentCli::Codex.install()
        ),
    }
}

impl Agent {
    /// Starts the agent in a new private directory, waits for it, and
    /// returns its exit code. The directory goes when the agent ends.
    pub fn start(&self, handoff: &Handoff) -> i32 {
        let dir = match PrivateDir::create("doctor-agent") {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("xcom doctor: no agent ran: cannot create a private directory: {e}; check TMPDIR");
                return FAILED;
            }
        };
        if let Err(e) = write_workspace(dir.path(), &handoff.report_json) {
            eprintln!(
                "xcom doctor: no agent ran: cannot write to {}: {e}",
                dir.path().display()
            );
            return FAILED;
        }
        eprintln!(
            "xcom doctor: starting {} in {}",
            self.cli.program(),
            dir.path().display()
        );
        let status = Command::new(&self.program)
            .arg(first_prompt(&handoff.recheck))
            .current_dir(dir.path())
            .status();
        exit_code(self.cli, status)
    }
}

fn exit_code(cli: AgentCli, status: std::io::Result<std::process::ExitStatus>) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(status) => status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(FAILED),
        Err(e) => {
            eprintln!(
                "xcom doctor: no agent ran: cannot start {}: {e}",
                cli.program()
            );
            FAILED
        }
    }
}

/// AGENTS.md, CLAUDE.md and the report, each readable by this user only.
fn write_workspace(dir: &Path, report_json: &str) -> std::io::Result<()> {
    let files = [
        ("AGENTS.md", GUIDE),
        ("CLAUDE.md", CLAUDE_MD),
        (REPORT, report_json),
    ];
    for (name, text) in files {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(name))?
            .write_all(text.as_bytes())?;
    }
    Ok(())
}

/// The first message to the agent. `recheck` runs the same checks again.
pub fn first_prompt(recheck: &[String]) -> String {
    format!(
        "xcom doctor ran its checks; the results are in {REPORT}. Read AGENTS.md first, then \
         {REPORT}, and help me fix each check that failed. Explain what you find and what you \
         would change before you change anything. To run the same checks again: {}",
        shell::quote(recheck)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_prompt_names_the_guide_the_report_and_the_recheck() {
        let recheck = ["/opt/x com/xcom", "doctor", "tls:192.0.2.4"].map(String::from);
        let prompt = first_prompt(&recheck);
        assert!(
            prompt.contains("AGENTS.md") && prompt.contains(REPORT),
            "{prompt}"
        );
        assert!(
            prompt.ends_with("'/opt/x com/xcom' doctor tls:192.0.2.4"),
            "{prompt}"
        );
    }

    #[test]
    fn the_guide_covers_every_check_doctor_has() {
        let checks = [
            "device_key",
            "trust_store",
            "host",
            "ssh_reachable",
            "host_key_pinned",
            "ssh_login",
            "sudo_agents",
            "bwrap_userns",
            "fuse",
            "rustc",
            "reference_compile",
            "tls_reachable",
            "worker_paired",
            "tls_session",
            "xcom_on_path",
            "platform",
        ];
        for check in checks {
            assert!(
                GUIDE.contains(&format!("`{check}`")),
                "the guide has no `{check}`"
            );
        }
    }
}
