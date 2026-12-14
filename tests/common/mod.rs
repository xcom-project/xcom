#![allow(dead_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

pub const XCOM: &str = env!("CARGO_BIN_EXE_xcom");

/// Points the state and cache directories of `command` under `root`.
///
/// xcom prunes its run directory to the newest 50 finished runs, so a test that
/// runs it against the caller's own state directory can evict that user's runs.
/// The directories are created by xcom on first use.
pub fn isolate<'a>(command: &'a mut Command, root: &Path) -> &'a mut Command {
    command
        .env("XCOM_STATE_DIR", root.join("state"))
        .env("XDG_CACHE_HOME", root.join("cache"))
}

/// The `xcom` binary, with its state and cache directories under `root`.
pub fn xcom(root: &Path) -> Command {
    let mut command = Command::new(XCOM);
    isolate(&mut command, root);
    command
}

/// A scratch directory under the system temp dir, removed on drop.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("xcom-it-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A HOME for a process run against this scratch. It sits beside the
    /// scratch, not inside it, because xcom does not export a directory that
    /// holds HOME, and the units of a run live in the scratch.
    pub fn home_beside(root: &Path) -> PathBuf {
        let name = root.file_name().unwrap().to_string_lossy();
        root.with_file_name(format!("{name}-home"))
    }

    pub fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A directory `name` under the scratch holding links to the real
    /// `tools`, found on this process's PATH. A PATH of fakes plus this
    /// directory holds nothing else, so a program missing from the fakes is
    /// missing, whatever the box has installed.
    pub fn tools(&self, name: &str, tools: &[&str]) -> PathBuf {
        let dir = self.0.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        for tool in tools {
            let real = std::env::split_paths(&path)
                .map(|d| d.join(tool))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("{tool} is not on PATH"));
            std::os::unix::fs::symlink(real, dir.join(tool)).unwrap();
        }
        dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(Scratch::home_beside(&self.0));
    }
}
