//! How the agent turns a spawn request into a command. `PlainLauncher` runs
//! it on this box as it is; `NamespaceLauncher` runs it in a closed namespace
//! that shows home's paths. The agent does not change between them.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::eligibility::Filesystem;

/// A process to start on this box, after the agent rewrote its jobserver
/// variables. `env` is the complete environment: nothing is inherited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    /// Directories of the agent's own that the process must see at the same
    /// path: the jobserver FIFO's.
    pub shared: Vec<PathBuf>,
}

/// Builds the command for a spec. The agent sets stdio and spawns it.
/// `spec.argv` is never empty.
pub trait Launcher: Send + Sync {
    fn command(&self, spec: &SpawnSpec) -> Command;

    /// The fd the command closes at the moment it execs the program, which
    /// the agent watches to time the start. `None`: the command is the
    /// program, so the spawn returning is the exec.
    fn exec_probe_fd(&self) -> Option<i32> {
        None
    }
}

/// Runs the process directly on this box, at the paths it names.
pub struct PlainLauncher;

impl Launcher for PlainLauncher {
    fn command(&self, spec: &SpawnSpec) -> Command {
        let mut cmd = Command::new(&spec.argv[0]);
        cmd.args(&spec.argv[1..])
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k, v)));
        cmd
    }
}

/// Where home's identity and files come from inside the namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceLauncher {
    pub view: View,
    pub home_uid: u32,
    pub home_gid: u32,
    pub home_hostname: String,
    pub toolchain: Toolchain,
    /// Absolute path of bwrap, found once when the agent starts.
    pub bwrap: PathBuf,
    /// This box's system paths to show read-only, found when the agent starts.
    pub system: SystemRoots,
    /// xcom's own static binary, shown read-only at the same path. It
    /// execs the program with `exec-probe`, closing the probe fd in that exec.
    pub trampoline: PathBuf,
}

/// A directory that holds home's files at home's absolute paths below it,
/// and the roots of it to show: `dir/<root>` appears at `<root>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub dir: PathBuf,
    /// Resolved paths: no symlink on the way to any of them.
    pub roots: Vec<PathBuf>,
    /// `(link, target)`: a root home reaches through a symlink appears as
    /// a symlink to its resolved root, as it does at home.
    pub aliases: Vec<(PathBuf, PathBuf)>,
}

impl View {
    /// Home's roots as the view holds them: each resolved path once, and
    /// each root whose written form differs as an alias of it.
    pub fn of_roots(dir: PathBuf, roots: &[PathBuf], fs: &dyn Filesystem) -> View {
        let resolved: Vec<(PathBuf, PathBuf)> =
            roots.iter().map(|r| (r.clone(), fs.resolve(r))).collect();
        let targets: Vec<PathBuf> = resolved.iter().map(|(_, t)| t.clone()).collect();
        let kept: Vec<PathBuf> = outermost(&targets)
            .into_iter()
            .map(Path::to_path_buf)
            .collect();
        let mut aliases: Vec<(PathBuf, PathBuf)> = resolved
            .into_iter()
            .filter(|(link, target)| link != target)
            .filter(|(link, _)| !kept.iter().any(|k| link.starts_with(k)))
            .collect();
        aliases.sort();
        aliases.dedup();
        View {
            dir,
            roots: kept,
            aliases,
        }
    }
}

/// The worker user's rustup directory, shown at home's `RUSTUP_HOME`, so
/// the toolchain paths cargo passes from home resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    pub worker_rustup: PathBuf,
    pub home_rustup: PathBuf,
}

/// Read-only system paths and the symlinks that NixOS needs at the root.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemRoots {
    pub dirs: Vec<PathBuf>,
    /// `(target, link)`: `link` is created inside pointing at `target`.
    pub symlinks: Vec<(PathBuf, PathBuf)>,
}

/// System paths shown read-only when they exist on the worker.
const SYSTEM_PATHS: [&str; 10] = [
    "/nix",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/passwd",
    "/etc/group",
    "/etc/ld.so.cache",
    "/etc/alternatives",
];

/// NixOS reaches every tool through this link, so it is recreated inside.
const SYSTEM_LINKS: [&str; 1] = ["/run/current-system"];

impl SystemRoots {
    /// Reads this box's system layout.
    pub fn of_this_box() -> Self {
        let exists = |p: &&&str| Path::new(**p).symlink_metadata().is_ok();
        let dirs = SYSTEM_PATHS
            .iter()
            .filter(exists)
            .map(PathBuf::from)
            .collect();
        let symlinks = SYSTEM_LINKS
            .iter()
            .filter_map(|link| Some((std::fs::read_link(link).ok()?, PathBuf::from(link))))
            .collect();
        SystemRoots { dirs, symlinks }
    }
}

/// This user's rustup directory: `RUSTUP_HOME`, or `~/.rustup`.
pub fn own_rustup() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("RUSTUP_HOME").filter(|v| !v.is_empty()) {
        return Ok(dir.into());
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("neither RUSTUP_HOME nor HOME is set"))?;
    Ok(Path::new(&home).join(".rustup"))
}

/// The first executable `name` on this process's PATH.
pub fn find_on_path(name: &str) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| anyhow::anyhow!("{name} is not on PATH; install it on this worker"))
}

/// `xcom exec-probe`: marks `fd` close-on-exec and becomes `argv`, so the
/// exec itself closes the probe. Returns only if the exec fails.
pub fn exec_probed(fd: i32, argv: &[OsString]) -> i32 {
    use std::os::unix::process::CommandExt;
    // SAFETY: `fd` is the probe the agent placed for this process; nothing
    // else in this process uses it.
    let probe = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    if let Err(e) = rustix::io::fcntl_setfd(probe, rustix::io::FdFlags::CLOEXEC) {
        eprintln!("xcom: exec-probe: fd {fd}: {e}");
    }
    let err = Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("xcom: cannot run {:?}: {err}", argv[0]);
    match err.kind() {
        std::io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

/// The fd the namespace's trampoline closes as it execs the program.
const EXEC_PROBE_FD: i32 = 9;

impl Launcher for NamespaceLauncher {
    fn command(&self, spec: &SpawnSpec) -> Command {
        let mut cmd = Command::new(&self.bwrap);
        cmd.args(self.bwrap_args(spec))
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            // Home's temporary directory is not in the view.
            .env("TMPDIR", "/tmp");
        cmd
    }

    fn exec_probe_fd(&self) -> Option<i32> {
        Some(EXEC_PROBE_FD)
    }
}

impl NamespaceLauncher {
    /// The bwrap line from bench/m2_namespace.sh: a tmpfs root, home's
    /// identity, no network, and only the paths listed here.
    pub fn bwrap_args(&self, spec: &SpawnSpec) -> Vec<OsString> {
        let mut args = Args::default();
        args.identity(self);
        args.system(&self.system);
        args.bind_ro(&self.toolchain.worker_rustup, &self.toolchain.home_rustup);
        for root in outermost(&self.view.roots) {
            args.bind_rw(&self.view.dir.join(relative(root)), root);
        }
        for (link, target) in &self.view.aliases {
            args.flag("--symlink").path(target).path(link);
        }
        for dir in &spec.shared {
            args.bind_rw(dir, dir);
        }
        args.bind_ro(&self.trampoline, &self.trampoline);
        args.flag("--chdir").path(&spec.cwd);
        // A static exec costs a few ms where `sh -c 'exec "$@" 9>&-'` cost
        // 16 ms on a 12-thread host at load 64 (30 runs, 2026-11-13).
        args.flag("--").path(&self.trampoline);
        args.flag("exec-probe")
            .flag("--fd")
            .flag(&EXEC_PROBE_FD.to_string());
        args.flag("--");
        args.0.extend(spec.argv.iter().cloned());
        args.0
    }
}

#[derive(Default)]
struct Args(Vec<OsString>);

impl Args {
    fn flag(&mut self, flag: &str) -> &mut Self {
        self.0.push(flag.into());
        self
    }

    fn path(&mut self, path: &Path) -> &mut Self {
        self.0.push(path.into());
        self
    }

    fn bind_ro(&mut self, from: &Path, to: &Path) {
        self.flag("--ro-bind").path(from).path(to);
    }

    fn bind_rw(&mut self, from: &Path, to: &Path) {
        self.flag("--bind").path(from).path(to);
    }

    fn identity(&mut self, ns: &NamespaceLauncher) {
        let uid = ns.home_uid.to_string();
        let gid = ns.home_gid.to_string();
        self.flag("--unshare-user").flag("--uid").flag(&uid);
        self.flag("--gid").flag(&gid);
        for unshare in ["--unshare-pid", "--unshare-net", "--unshare-uts"] {
            self.flag(unshare);
        }
        self.flag("--unshare-ipc").flag("--unshare-cgroup-try");
        self.flag("--hostname").flag(&ns.home_hostname);
        self.flag("--die-with-parent");
        self.flag("--dev").flag("/dev").flag("--proc").flag("/proc");
        self.flag("--tmpfs").flag("/tmp");
    }

    fn system(&mut self, system: &SystemRoots) {
        for dir in &system.dirs {
            self.bind_ro(dir, dir);
        }
        for (target, link) in &system.symlinks {
            self.flag("--symlink").path(target).path(link);
        }
    }
}

/// Roots that no other root contains, parents first. A nested root is
/// already visible through its parent's bind.
pub fn outermost(roots: &[PathBuf]) -> Vec<&Path> {
    let mut sorted: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    sorted.sort();
    sorted.dedup();
    let mut kept: Vec<&Path> = Vec::new();
    for root in sorted {
        if !kept.iter().any(|k| root.starts_with(k)) {
            kept.push(root);
        }
    }
    kept
}

/// `/a/b` as `a/b`, to place it below a view directory.
fn relative(path: &Path) -> &Path {
    path.strip_prefix("/").unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launcher() -> NamespaceLauncher {
        NamespaceLauncher {
            view: View {
                dir: "/v".into(),
                roots: vec![
                    "/h/u/ws/target".into(),
                    "/h/u/ws".into(),
                    "/srv/registry".into(),
                ],
                aliases: vec![("/h/u/.cargo/registry".into(), "/srv/registry".into())],
            },
            home_uid: 1000,
            home_gid: 100,
            home_hostname: "worker".into(),
            toolchain: Toolchain {
                worker_rustup: "/home/agents/.rustup".into(),
                home_rustup: "/h/u/.rustup".into(),
            },
            bwrap: "/bin/bwrap".into(),
            system: SystemRoots {
                dirs: vec!["/nix".into()],
                symlinks: vec![("/nix/store/s".into(), "/run/current-system".into())],
            },
            trampoline: "/x/xcom".into(),
        }
    }

    fn spec() -> SpawnSpec {
        SpawnSpec {
            argv: vec!["rustc".into(), "--crate-type".into(), "lib".into()],
            cwd: "/h/u/ws".into(),
            env: vec![],
            shared: vec!["/tmp/xcom-agent-1".into()],
        }
    }

    #[test]
    fn bwrap_line_binds_home_paths_from_the_view() {
        let args: Vec<String> = launcher()
            .bwrap_args(&spec())
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let line = args.join(" ");
        let want = "--unshare-user --uid 1000 --gid 100 --unshare-pid --unshare-net \
            --unshare-uts --unshare-ipc --unshare-cgroup-try --hostname worker --die-with-parent \
            --dev /dev --proc /proc --tmpfs /tmp --ro-bind /nix /nix \
            --symlink /nix/store/s /run/current-system \
            --ro-bind /home/agents/.rustup /h/u/.rustup \
            --bind /v/h/u/ws /h/u/ws --bind /v/srv/registry /srv/registry \
            --symlink /srv/registry /h/u/.cargo/registry \
            --bind /tmp/xcom-agent-1 /tmp/xcom-agent-1 --ro-bind /x/xcom /x/xcom --chdir /h/u/ws \
            -- /x/xcom exec-probe --fd 9 -- rustc --crate-type lib";
        assert_eq!(line, want);
    }

    /// Resolves `/h/u/.cargo` to `/srv/cargo`; everything else as written.
    struct LinkedCargo;

    impl Filesystem for LinkedCargo {
        fn resolve(&self, path: &Path) -> PathBuf {
            match path.strip_prefix("/h/u/.cargo") {
                Ok(rest) => Path::new("/srv/cargo").join(rest),
                Err(_) => path.to_path_buf(),
            }
        }
        fn exists(&self, _: &Path) -> bool {
            true
        }
    }

    #[test]
    fn a_symlinked_root_is_held_once_and_linked() {
        let roots: Vec<PathBuf> = [
            "/h/u/ws",
            "/h/u/ws/target",
            "/h/u/.cargo/registry",
            "/srv/cargo/registry",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let view = View::of_roots("/v".into(), &roots, &LinkedCargo);
        assert_eq!(
            view.roots,
            [PathBuf::from("/h/u/ws"), "/srv/cargo/registry".into()]
        );
        assert_eq!(
            view.aliases,
            [("/h/u/.cargo/registry".into(), "/srv/cargo/registry".into())]
        );
    }

    #[test]
    fn a_nested_root_is_not_bound_twice() {
        let roots: Vec<PathBuf> = ["/a/b", "/a", "/ab", "/a"]
            .iter()
            .map(PathBuf::from)
            .collect();
        assert_eq!(outermost(&roots), [Path::new("/a"), Path::new("/ab")]);
    }
}
