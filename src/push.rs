//! xcom's own binary on a worker reached over ssh: pushed into a cache keyed
//! by its sha256, and run there as the worker user. Shared by the ssh worker
//! path (`remote`) and `xcom pair --via-ssh --install`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::process::Stdio;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::ssh::{output_text, Master, WorkerUser};

/// Runs `script` with `sh -c` as the worker user.
pub(crate) fn run_script(master: &Master, user: WorkerUser, script: &str) -> Result<String> {
    let mut argv: Vec<&OsStr> = user.prefix().iter().map(OsString::as_os_str).collect();
    argv.extend(["sh", "-c", script].map(OsStr::new));
    master.run(&argv)
}

/// The sha256 of this binary, which names it in a worker's cache and
/// voids an admission when it changes.
pub fn own_binary_hash() -> Result<String> {
    let (_, sha) = read_own_binary()?;
    Ok(sha)
}

fn read_own_binary() -> Result<(Vec<u8>, String)> {
    let exe = std::env::current_exe().context("cannot find xcom's own executable")?;
    let bytes = std::fs::read(&exe).with_context(|| format!("cannot read {}", exe.display()))?;
    let sha = hex(&Sha256::digest(&bytes));
    Ok((bytes, sha))
}

/// The worker-side path of this binary, pushed if the cache lacks it.
pub(crate) fn push_binary(master: &Master, user: WorkerUser) -> Result<String> {
    let (bytes, sha) = read_own_binary()?;
    let cached = run_script(master, user, &cached_binary_script(&sha))?;
    if !cached.is_empty() {
        return Ok(cached);
    }
    let mut argv: Vec<&OsStr> = user.prefix().iter().map(OsString::as_os_str).collect();
    let script = store_binary_script(&sha);
    argv.extend(["sh", "-c", &script].map(OsStr::new));
    let mut child = master
        .command(&argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run ssh")?;
    let mut stdin = child.stdin.take().context("ssh has no stdin")?;
    stdin
        .write_all(&bytes)
        .context("cannot send xcom's binary to the worker")?;
    drop(stdin);
    let path = output_text(child.wait_with_output()?).context("cannot store xcom's binary")?;
    if path.is_empty() {
        bail!("the worker stored xcom's binary but did not report its path");
    }
    Ok(path)
}

pub(crate) const CACHE: &str = "$HOME/.cache/xcom";

fn cached_binary_script(sha: &str) -> String {
    format!("p=\"{CACHE}/bin/{sha}/xcom\"; if [ -x \"$p\" ]; then printf %s \"$p\"; fi")
}

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Stores stdin as the binary, checked against its sha256 before it can run.
///
/// macOS's `sha256sum` rejects `-c` on stdin with a usage error, which a
/// failed check cannot be told from, so the script probes it with the hash of
/// an empty file and falls back to `shasum -a 256`.
fn store_binary_script(sha: &str) -> String {
    format!(
        "set -e; umask 077; d=\"{CACHE}/bin/{sha}\"; mkdir -p \"$d\"; t=\"$d/xcom.$$\"; \
         cat >\"$t\"; line=\"{sha}  $t\"; \
         if echo \"{EMPTY_SHA256}  /dev/null\" | sha256sum -c --status >/dev/null 2>&1; \
         then echo \"$line\" | sha256sum -c --status; \
         else echo \"$line\" | shasum -a 256 -c --status; fi; chmod 700 \"$t\"; \
         mv -f \"$t\" \"$d/xcom\"; printf %s \"$d/xcom\""
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Output, Stdio};

    use super::*;
    use crate::private_dir::PrivateDir;

    const PAYLOAD: &[u8] = b"payload";

    fn write_tool(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs the store script for `sha` with `PAYLOAD` on stdin, the tools in
    /// `tools` ahead of the system ones, and a scratch `$HOME`. The inherited
    /// PATH stays behind them: NixOS has no coreutils in /usr/bin or /bin.
    fn store(tools: &Path, home: &Path, sha: &str) -> Output {
        let system = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
        let path = format!("{}:{system}", tools.display());
        let mut child = Command::new("sh")
            .args(["-c", &store_binary_script(sha)])
            .env("PATH", path)
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(PAYLOAD).unwrap();
        child.wait_with_output().unwrap()
    }

    fn stored(home: &Path, sha: &str) -> bool {
        home.join(".cache/xcom/bin").join(sha).join("xcom").exists()
    }

    #[test]
    fn a_sha256sum_that_rejects_check_mode_falls_back_to_shasum() {
        let dir = PrivateDir::create("push-mac").unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        write_tool(
            &tools,
            "sha256sum",
            "echo 'usage: sha256sum [file ...]' >&2; exit 1",
        );
        write_tool(
            &tools,
            "shasum",
            &format!("echo \"$@\" >{}/shasum.args", dir.path().display()),
        );
        let out = store(&tools, dir.path(), "abc");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stored(dir.path(), "abc"));
        let args = std::fs::read_to_string(dir.path().join("shasum.args")).unwrap();
        assert_eq!(args.trim(), "-a 256 -c --status");
    }

    #[test]
    fn a_failed_shasum_check_stores_nothing() {
        let dir = PrivateDir::create("push-mac-bad").unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        write_tool(&tools, "sha256sum", "exit 1");
        write_tool(&tools, "shasum", "exit 1");
        let out = store(&tools, dir.path(), "abc");
        assert!(!out.status.success());
        assert!(!stored(dir.path(), "abc"));
    }

    // It needs a sha256sum that takes a checklist on stdin: GNU coreutils.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_sha256sum_that_accepts_check_mode_is_the_one_used() {
        let dir = PrivateDir::create("push-gnu").unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        write_tool(&tools, "shasum", "exit 1");
        let sha = hex(&Sha256::digest(PAYLOAD));
        let out = store(&tools, dir.path(), &sha);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stored(dir.path(), &sha));
    }

    #[test]
    fn a_wrong_checksum_stores_nothing() {
        let dir = PrivateDir::create("push-wrong").unwrap();
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        let wrong = hex(&Sha256::digest(b"another payload"));
        let out = store(&tools, dir.path(), &wrong);
        assert!(!out.status.success());
        assert!(!stored(dir.path(), &wrong));
    }
}
