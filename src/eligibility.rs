//! Which processes may run on another box. Argv in, verdict out; the one
//! outside fact it needs, where a path really leads, comes through `Filesystem`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// The process as the stub sees it. `argv[0]` is the program.
pub struct ProcessView<'a> {
    pub argv: &'a [OsString],
    pub cwd: &'a Path,
    pub fs: &'a dyn Filesystem,
}

/// What the home filesystem says about a path. The path check needs it
/// because a path inside a root can be a symlink that leads out of it.
pub trait Filesystem {
    /// `path` (absolute) with every symlink followed in the part that
    /// exists, and the rest resolved as written.
    fn resolve(&self, path: &Path) -> PathBuf;
    fn exists(&self, path: &Path) -> bool;
}

/// The real filesystem of this box.
pub struct HostFilesystem;

impl Filesystem for HostFilesystem {
    fn resolve(&self, path: &Path) -> PathBuf {
        let parts: Vec<Component> = path.components().collect();
        let longest_real = (1..=parts.len()).rev().find_map(|n| {
            let prefix: PathBuf = parts[..n].iter().collect();
            Some((n, prefix.canonicalize().ok()?))
        });
        match longest_real {
            Some((n, real)) => normalize(&parts[n..].iter().fold(real, |p, c| p.join(c))),
            None => normalize(path),
        }
    }

    fn exists(&self, path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }
}

/// What a worker offers: the roots it can see at home's paths, the ones of
/// those it may write, and the tools whose fingerprint matches home's.
pub struct WorkerView<'a> {
    pub roots: &'a [PathBuf],
    pub writable: &'a [PathBuf],
    pub matching_tools: &'a BTreeSet<String>,
    /// Programs other than rustc that the run may place: absolute paths,
    /// from `--program` or `XCOM_PLACE`. Empty places rustc only.
    pub programs: &'a [PathBuf],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ineligible {
    NotRustc,
    NoCrateType,
    CrateTypeBin,
    CrateTypeOther(String),
    StdinArg,
    ResponseFile,
    PathNotExported(PathBuf),
    OutputNotWritable(PathBuf),
    FingerprintMismatch(String),
}

impl Ineligible {
    /// The reason as the log writes it.
    pub fn code(&self) -> String {
        match self {
            Ineligible::NotRustc => "not_rustc".into(),
            Ineligible::NoCrateType => "no_crate_type".into(),
            Ineligible::CrateTypeBin => "crate_type_bin".into(),
            Ineligible::CrateTypeOther(t) => format!("crate_type_{}", t.replace('-', "_")),
            Ineligible::StdinArg => "stdin_arg".into(),
            Ineligible::ResponseFile => "response_file".into(),
            Ineligible::PathNotExported(_) => "path_not_exported".into(),
            Ineligible::OutputNotWritable(_) => "output_not_writable".into(),
            Ineligible::FingerprintMismatch(tool) => format!("fingerprint_mismatch_{tool}"),
        }
    }
}

const PLACEABLE_CRATE_TYPES: [&str; 3] = ["lib", "rlib", "proc-macro"];

/// Checks the rules in the design's "A process is eligible" list, in order.
pub fn assess(process: &ProcessView, worker: &WorkerView) -> Result<(), Ineligible> {
    let (program, args) = process.argv.split_first().ok_or(Ineligible::NotRustc)?;
    if Path::new(program).file_name() != Some("rustc".as_ref()) {
        return assess_program(process, worker);
    }
    let crate_types = crate_types(args);
    check_crate_types(&crate_types)?;
    check_plain_args(args)?;
    check_paths(process, worker.roots)?;
    check_outputs(process, worker.writable)?;
    check_tools(needed_tools(args, &crate_types), worker.matching_tools)
}

/// The key a placed program's fingerprint has in the tool maps: the path as
/// the run named it. Home and the worker both hash the file at that path.
pub fn program_key(program: &Path) -> String {
    format!("program:{}", program.display())
}

/// A program the run opted in to place. The rules are rustc's, minus the
/// crate checks: the same arguments and paths, no stdin, outputs only in
/// writable roots, and the same bytes on the worker.
fn assess_program(process: &ProcessView, worker: &WorkerView) -> Result<(), Ineligible> {
    let program = process.fs.resolve(&process.cwd.join(&process.argv[0]));
    let key = worker
        .programs
        .iter()
        .find(|named| process.fs.resolve(named) == program)
        .map(|named| program_key(named))
        .ok_or(Ineligible::NotRustc)?;
    check_plain_args(&process.argv[1..])?;
    check_paths(process, worker.roots)?;
    check_outputs(process, worker.writable)?;
    check_program_bytes(&program, &key, worker)
}

/// Under an exported root the worker runs home's copy, served by xcomfs, so
/// the bytes are home's by construction. Elsewhere it runs its own copy of
/// the path, which must hash the same as home's.
fn check_program_bytes(program: &Path, key: &str, worker: &WorkerView) -> Result<(), Ineligible> {
    if worker.roots.iter().any(|root| program.starts_with(root)) {
        return Ok(());
    }
    match worker.matching_tools.contains(key) {
        true => Ok(()),
        false => Err(Ineligible::FingerprintMismatch(key.to_string())),
    }
}

fn check_crate_types(types: &[String]) -> Result<(), Ineligible> {
    if types.is_empty() {
        return Err(Ineligible::NoCrateType);
    }
    if types.iter().any(|t| t == "bin") {
        return Err(Ineligible::CrateTypeBin);
    }
    match types
        .iter()
        .find(|t| !PLACEABLE_CRATE_TYPES.contains(&t.as_str()))
    {
        Some(other) => Err(Ineligible::CrateTypeOther(other.clone())),
        None => Ok(()),
    }
}

/// Stdin does not cross to a worker, and a response file hides arguments
/// from the path check.
fn check_plain_args(args: &[OsString]) -> Result<(), Ineligible> {
    for arg in args {
        let bytes = arg.as_bytes();
        if bytes == b"-" {
            return Err(Ineligible::StdinArg);
        }
        if bytes.starts_with(b"@") {
            return Err(Ineligible::ResponseFile);
        }
    }
    Ok(())
}

fn check_paths(process: &ProcessView, roots: &[PathBuf]) -> Result<(), Ineligible> {
    let named = process.argv[1..]
        .iter()
        .flat_map(|arg| path_candidates(arg.as_bytes()))
        .filter_map(|c| c.path_under(process.cwd, process.fs));
    let outside = std::iter::once(process.cwd.to_path_buf())
        .chain(named)
        .map(|p| process.fs.resolve(&p))
        .find(|p| !roots.iter().any(|r| p.starts_with(r)));
    match outside {
        Some(path) => Err(Ineligible::PathNotExported(path)),
        None => Ok(()),
    }
}

/// A worker writes only to writable roots; sources are read-only to it.
fn check_outputs(process: &ProcessView, writable: &[PathBuf]) -> Result<(), Ineligible> {
    let outputs = option_values(&process.argv[1..], &["--out-dir", "-o"]);
    let outside = outputs
        .iter()
        .map(|o| process.fs.resolve(&process.cwd.join(o)))
        .find(|p| !writable.iter().any(|w| p.starts_with(w)));
    match outside {
        Some(path) => Err(Ineligible::OutputNotWritable(path)),
        None => Ok(()),
    }
}

/// A part of an argument that may name a file.
#[derive(Debug, PartialEq, Eq)]
enum Candidate<'a> {
    /// Looks like a path: absolute, relative with a `/`, or starting with `.`.
    Path(&'a Path),
    /// A bare word, such as `lib.rs`. It is a path only if it exists.
    Word(&'a Path),
}

impl Candidate<'_> {
    /// The candidate as an absolute path, or `None` for a word that names
    /// nothing in the working directory.
    fn path_under(&self, cwd: &Path, fs: &dyn Filesystem) -> Option<PathBuf> {
        match self {
            Candidate::Path(p) => Some(cwd.join(p)),
            Candidate::Word(w) => Some(cwd.join(w)).filter(|p| fs.exists(p)),
        }
    }
}

/// Every part of an argument that may name a file. Parts are split at `=`,
/// `,` and white space, as in `-L dependency=/x`, `--extern a=/x` and
/// `-C link-args=-L/x -L/y`. An attached `-L` value (`-L/x`) counts, and so
/// does the path an option carries after its name (`-I/x`).
fn path_candidates(arg: &[u8]) -> Vec<Candidate<'_>> {
    arg.split(|b| matches!(b, b'=' | b',' | b' ' | b'\t' | b'\n'))
        .filter_map(candidate)
        .collect()
}

fn candidate(part: &[u8]) -> Option<Candidate<'_>> {
    if let Some(value) = part.strip_prefix(b"-L") {
        return candidate(value);
    }
    if part.starts_with(b"-") {
        let slash = part.iter().position(|b| *b == b'/')?;
        return Some(Candidate::Path(path_of(&part[slash..])));
    }
    if part.is_empty() {
        return None;
    }
    let path_like = part.starts_with(b".") || part.contains(&b'/');
    Some(match path_like {
        true => Candidate::Path(path_of(part)),
        false => Candidate::Word(path_of(part)),
    })
}

fn path_of(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

/// Resolves `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn needed_tools(args: &[OsString], crate_types: &[String]) -> Vec<String> {
    let mut needed = vec!["rustc".to_string()];
    if crate_types.iter().any(|t| t == "proc-macro") {
        needed.extend(linker_tools(args));
    }
    needed
}

fn check_tools(needed: Vec<String>, matching: &BTreeSet<String>) -> Result<(), Ineligible> {
    match needed.into_iter().find(|tool| !matching.contains(tool)) {
        Some(tool) => Err(Ineligible::FingerprintMismatch(tool)),
        None => Ok(()),
    }
}

/// The tools a link step runs: the `-C linker=` program (default `cc`) and
/// the `-fuse-ld=` linker when one is named.
fn linker_tools(args: &[OsString]) -> Vec<String> {
    let codegen = codegen_options(args);
    let linker = codegen
        .iter()
        .find_map(|opt| opt.strip_prefix("linker="))
        .map(file_name_of)
        .unwrap_or_else(|| "cc".into());
    let fuse_ld = codegen
        .iter()
        .find_map(|opt| opt.strip_prefix("link-arg=-fuse-ld="))
        .map(|name| name.to_string());
    std::iter::once(linker).chain(fuse_ld).collect()
}

fn file_name_of(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or(path.into(), |n| n.to_string_lossy().into_owned())
}

/// Values of `-C opt`, `-Copt` and `--codegen opt`.
fn codegen_options(args: &[OsString]) -> Vec<String> {
    option_values(args, &["-C", "--codegen"])
}

/// The `--crate-name` of a rustc argv (program included), for the log.
pub fn crate_name(argv: &[OsString]) -> Option<String> {
    option_values(argv.get(1..)?, &["--crate-name"])
        .into_iter()
        .next()
}

/// A unit's key for the log: crate name, crate types and `-C` flags, as
/// `name;types;flags`. The `-C` flags carry cargo's metadata hash, so two
/// feature sets of one crate are two units. `None` when argv names no crate.
pub fn unit_key(argv: &[OsString]) -> Option<String> {
    let name = crate_name(argv)?;
    let args = argv.get(1..)?;
    let types = crate_types(args).join(",");
    let flags = codegen_options(args).join(" ");
    Some(format!("{name};{types};{flags}"))
}

fn crate_types(args: &[OsString]) -> Vec<String> {
    option_values(args, &["--crate-type"])
        .iter()
        .flat_map(|v| v.split(','))
        .map(str::to_string)
        .collect()
}

/// Values of an option in its three spellings: `-X v`, `-Xv` (short options
/// only) and `--long=v`.
fn option_values(args: &[OsString], names: &[&str]) -> Vec<String> {
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut values = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if names.contains(&arg.as_str()) {
            values.extend(args.get(i + 1).cloned());
            continue;
        }
        values.extend(names.iter().find_map(|name| attached_value(arg, name)));
    }
    values
}

fn attached_value(arg: &str, name: &str) -> Option<String> {
    let rest = arg.strip_prefix(name)?;
    let value = match name.starts_with("--") {
        true => rest.strip_prefix('=')?,
        false => rest,
    };
    Some(value.to_string()).filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUSTC: &str = "/home/u/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc";
    const WS: &str = "/home/u/ws";

    // From `cargo build -v --release` of tests/fixtures/ws on a Linux host, with
    // the work directory renamed to /home/u/ws and the build dir to /home/u/build.
    const ALPHA: &str = "--crate-name alpha --edition=2021 alpha/src/lib.rs --error-format=json --json=diagnostic-rendered-ansi,artifacts,future-incompat --crate-type lib --emit=dep-info,metadata,link -C opt-level=3 -C embed-bitcode=no --check-cfg cfg(docsrs,test) --check-cfg cfg(feature,values()) -C metadata=a5edbe019ca8077b -C extra-filename=-e1a17648553402b9 --out-dir /home/u/build/release/deps -C linker=clang -C strip=debuginfo -L dependency=/home/u/build/release/deps -C link-arg=-fuse-ld=mold";
    const XMACRO: &str = "--crate-name xmacro --edition=2021 xmacro/src/lib.rs --error-format=json --json=diagnostic-rendered-ansi,artifacts,future-incompat --crate-type proc-macro --emit=dep-info,link -C prefer-dynamic -C opt-level=3 -C embed-bitcode=no --check-cfg cfg(docsrs,test) --check-cfg cfg(feature,values()) -C metadata=976cda45f6a82795 -C extra-filename=-75ac5a5a3e0437ba --out-dir /home/u/build/release/deps -C linker=clang -C strip=debuginfo -L dependency=/home/u/build/release/deps --extern proc_macro -C link-arg=-fuse-ld=mold";
    const GAMMA: &str = "--crate-name gamma --edition=2021 gamma/src/lib.rs --error-format=json --json=diagnostic-rendered-ansi,artifacts,future-incompat --crate-type lib --emit=dep-info,metadata,link -C opt-level=3 -C embed-bitcode=no -C metadata=3c9f3bfcd28de55c -C extra-filename=-11630bc49098a22e --out-dir /home/u/build/release/deps -C linker=clang -C strip=debuginfo -L dependency=/home/u/build/release/deps --extern beta=/home/u/build/release/deps/libbeta-2142eaaf59551a8c.rmeta --extern xmacro=/home/u/build/release/deps/libxmacro-9db7a55f7a4c7737.so -C link-arg=-fuse-ld=mold";
    const APP: &str = "--crate-name app --edition=2021 app/src/main.rs --error-format=json --json=diagnostic-rendered-ansi,artifacts,future-incompat --crate-type bin --emit=dep-info,link -C opt-level=3 -C embed-bitcode=no -C metadata=8d44d743bf840d88 -C extra-filename=-dc6977d6e1c9bfef --out-dir /home/u/build/release/deps -C linker=clang -C strip=debuginfo -L dependency=/home/u/build/release/deps --extern gamma=/home/u/build/release/deps/libgamma-11630bc49098a22e.rlib -C link-arg=-fuse-ld=mold";
    // Cargo's target-info probe, which reads source from stdin.
    const PROBE: &str = "- --crate-name ___ --print=file-names --crate-type bin --crate-type rlib --crate-type dylib --crate-type cdylib --crate-type staticlib --crate-type proc-macro -Csplit-debuginfo=packed";

    fn argv(program: &str, args: &str) -> Vec<OsString> {
        std::iter::once(program)
            .chain(args.split(' '))
            .map(OsString::from)
            .collect()
    }

    fn verdict(program: &str, args: &str, tools: &[&str]) -> Result<(), String> {
        let roots = [PathBuf::from(WS), PathBuf::from("/home/u/build")];
        let matching_tools = tools.iter().map(|t| t.to_string()).collect();
        let argv = argv(program, args);
        let process = ProcessView {
            argv: &argv,
            cwd: Path::new(WS),
            fs: &FakeFs::default(),
        };
        let writable = [PathBuf::from("/home/u/build")];
        let worker = WorkerView {
            roots: &roots,
            writable: &writable,
            matching_tools: &matching_tools,
            programs: &[],
        };
        assess(&process, &worker).map_err(|e| e.code())
    }

    const ALL_TOOLS: &[&str] = &["rustc", "clang", "mold"];

    #[test]
    fn real_invocations() {
        let gamma_outside = GAMMA.replace("--extern beta=/home/u/build", "--extern beta=/srv/b");
        let alpha_native = format!("{ALPHA} -L native=/nix/store/abc-zlib/lib");
        let climbs_out = ALPHA.replace("alpha/src/lib.rs", "../../etc/lib.rs");
        type Case<'a> = (
            &'a str,
            &'a str,
            &'a str,
            &'a [&'a str],
            Result<(), &'a str>,
        );
        let cases: &[Case] = &[
            ("lib", RUSTC, ALPHA, ALL_TOOLS, Ok(())),
            ("proc-macro", RUSTC, XMACRO, ALL_TOOLS, Ok(())),
            ("lib with externs", RUSTC, GAMMA, ALL_TOOLS, Ok(())),
            ("bin", RUSTC, APP, ALL_TOOLS, Err("crate_type_bin")),
            (
                "cargo probe",
                RUSTC,
                PROBE,
                ALL_TOOLS,
                Err("crate_type_bin"),
            ),
            (
                "version query",
                RUSTC,
                "-vV",
                ALL_TOOLS,
                Err("no_crate_type"),
            ),
            (
                "not rustc",
                "/usr/bin/clippy-driver",
                ALPHA,
                ALL_TOOLS,
                Err("not_rustc"),
            ),
            (
                "stdin",
                RUSTC,
                "--crate-type lib -",
                ALL_TOOLS,
                Err("stdin_arg"),
            ),
            (
                "response file",
                RUSTC,
                "--crate-type lib @args",
                ALL_TOOLS,
                Err("response_file"),
            ),
            (
                "cdylib",
                RUSTC,
                "--crate-type=cdylib x.rs",
                ALL_TOOLS,
                Err("crate_type_cdylib"),
            ),
            (
                "mixed",
                RUSTC,
                "--crate-type rlib,staticlib x.rs",
                ALL_TOOLS,
                Err("crate_type_staticlib"),
            ),
            (
                "extern outside",
                RUSTC,
                &gamma_outside,
                ALL_TOOLS,
                Err("path_not_exported"),
            ),
            (
                "native lib",
                RUSTC,
                &alpha_native,
                ALL_TOOLS,
                Err("path_not_exported"),
            ),
            (
                "relative climb",
                RUSTC,
                &climbs_out,
                ALL_TOOLS,
                Err("path_not_exported"),
            ),
            (
                "rustc differs",
                RUSTC,
                ALPHA,
                &["clang", "mold"],
                Err("fingerprint_mismatch_rustc"),
            ),
            ("lib ignores linker", RUSTC, ALPHA, &["rustc"], Ok(())),
            (
                "macro linker differs",
                RUSTC,
                XMACRO,
                &["rustc", "mold"],
                Err("fingerprint_mismatch_clang"),
            ),
            (
                "macro mold differs",
                RUSTC,
                XMACRO,
                &["rustc", "clang"],
                Err("fingerprint_mismatch_mold"),
            ),
            (
                "default linker",
                RUSTC,
                "--crate-type proc-macro x.rs",
                &["rustc", "clang"],
                Err("fingerprint_mismatch_cc"),
            ),
        ];
        for (name, program, args, tools, want) in cases {
            let want = want.map_err(str::to_string);
            assert_eq!(verdict(program, args, tools), want, "case {name}");
        }
    }

    #[test]
    fn cwd_outside_roots_is_not_exported() {
        let roots = [PathBuf::from(WS)];
        let tools = ALL_TOOLS.iter().map(|t| t.to_string()).collect();
        let argv = argv(RUSTC, "--crate-type lib x.rs");
        let process = ProcessView {
            argv: &argv,
            cwd: Path::new("/tmp/elsewhere"),
            fs: &FakeFs::default(),
        };
        let worker = WorkerView {
            roots: &roots,
            writable: &roots,
            matching_tools: &tools,
            programs: &[],
        };
        assert_eq!(
            assess(&process, &worker).unwrap_err().code(),
            "path_not_exported"
        );
    }

    #[test]
    fn output_outside_the_writable_roots_stays_home() {
        let into_sources = ALPHA.replace("--out-dir /home/u/build/", "--out-dir /home/u/ws/");
        let into = verdict(RUSTC, &into_sources, ALL_TOOLS);
        assert_eq!(into, Err("output_not_writable".into()));
        let named = verdict(RUSTC, "--crate-type lib x.rs -o out/libx.rlib", ALL_TOOLS);
        assert_eq!(named, Err("output_not_writable".into()));
    }

    #[test]
    fn root_prefix_is_by_component_not_by_string() {
        let verdict = verdict(RUSTC, "--crate-type lib /home/u/wsx/lib.rs", ALL_TOOLS);
        assert_eq!(verdict, Err("path_not_exported".into()));
    }

    const SWEEP_ROOT: &str = "/srv/m10";
    const KERNEL: &str = "/srv/m10/bin/kernel";

    /// `argv` run in `/srv/m10` with `programs` opted in, `/srv/m10` exported
    /// and `/srv/m10/out` writable, and `tools` matching on the worker.
    fn program_verdict(argv_text: &str, programs: &[&str], tools: &[&str]) -> Result<(), String> {
        let roots = [PathBuf::from(SWEEP_ROOT)];
        let writable = [PathBuf::from("/srv/m10/out")];
        let matching_tools = tools.iter().map(|t| t.to_string()).collect();
        let programs: Vec<PathBuf> = programs.iter().map(PathBuf::from).collect();
        let argv: Vec<OsString> = argv_text.split(' ').map(OsString::from).collect();
        let process = ProcessView {
            argv: &argv,
            cwd: Path::new(SWEEP_ROOT),
            fs: &FakeFs::default(),
        };
        let worker = WorkerView {
            roots: &roots,
            writable: &writable,
            matching_tools: &matching_tools,
            programs: &programs,
        };
        assess(&process, &worker).map_err(|e| e.code())
    }

    #[test]
    fn an_opted_in_program_under_a_root_is_placed_without_a_fingerprint() {
        assert_eq!(
            program_verdict("/srv/m10/bin/kernel 17", &[KERNEL], &[]),
            Ok(())
        );
        assert_eq!(program_verdict("./bin/kernel 17", &[KERNEL], &[]), Ok(()));
    }

    #[test]
    fn a_program_that_was_not_opted_in_stays_home() {
        let not_rustc = Err("not_rustc".to_string());
        assert_eq!(
            program_verdict("/srv/m10/bin/kernel 17", &[], &[]),
            not_rustc
        );
        let other = program_verdict("/srv/m10/bin/other 17", &[KERNEL], &[]);
        assert_eq!(other, not_rustc);
    }

    #[test]
    fn a_program_outside_the_roots_must_hash_the_same_on_the_worker() {
        let tool = "/usr/bin/tool";
        let verdict = |tools: &[&str]| program_verdict("/usr/bin/tool 1", &[tool], tools);
        assert_eq!(
            verdict(&[]),
            Err("fingerprint_mismatch_program:/usr/bin/tool".to_string())
        );
        assert!(verdict(&["rustc"]).is_err());
        assert_eq!(verdict(&["program:/usr/bin/tool"]), Ok(()));
    }

    #[test]
    fn a_program_keeps_rustcs_rules_for_paths_stdin_and_outputs() {
        let ok = |args: &str| program_verdict(&format!("{KERNEL} {args}"), &[KERNEL], &[]);
        assert_eq!(ok("17 out/x"), Ok(()));
        assert_eq!(ok("--in=/etc/hosts"), Err("path_not_exported".to_string()));
        assert_eq!(ok("../elsewhere"), Err("path_not_exported".to_string()));
        assert_eq!(ok("/srv/m10x/f"), Err("path_not_exported".to_string()));
        assert_eq!(ok("-"), Err("stdin_arg".to_string()));
        assert_eq!(ok("@list"), Err("response_file".to_string()));
        assert_eq!(
            ok("-o /srv/m10/result"),
            Err("output_not_writable".to_string())
        );
        assert_eq!(ok("-o /srv/m10/out/result"), Ok(()));
    }

    #[test]
    fn rustc_is_still_judged_by_its_own_rules_with_programs_opted_in() {
        let roots = [PathBuf::from(WS), PathBuf::from("/home/u/build")];
        let writable = [PathBuf::from("/home/u/build")];
        let tools = ["rustc".to_string()].into_iter().collect();
        let programs = [PathBuf::from(KERNEL)];
        let argv = argv(RUSTC, APP);
        let process = ProcessView {
            argv: &argv,
            cwd: Path::new(WS),
            fs: &FakeFs::default(),
        };
        let worker = WorkerView {
            roots: &roots,
            writable: &writable,
            matching_tools: &tools,
            programs: &programs,
        };
        let verdict = assess(&process, &worker).unwrap_err().code();
        assert_eq!(verdict, "crate_type_bin");
    }

    /// Paths resolved as written, except for the symlinks in `links`.
    #[derive(Default)]
    struct FakeFs {
        links: Vec<(PathBuf, PathBuf)>,
    }

    impl Filesystem for FakeFs {
        fn resolve(&self, path: &Path) -> PathBuf {
            let path = normalize(path);
            let link = self.links.iter().find(|(from, _)| path.starts_with(from));
            match link {
                Some((from, to)) => to.join(path.strip_prefix(from).unwrap()),
                None => path,
            }
        }

        fn exists(&self, path: &Path) -> bool {
            self.links.iter().any(|(from, _)| from == path)
        }
    }

    fn verdict_with_links(args: &str, links: &[(&str, &str)]) -> Result<(), String> {
        let roots = [PathBuf::from(WS), PathBuf::from("/home/u/build")];
        let tools = ALL_TOOLS.iter().map(|t| t.to_string()).collect();
        let argv = argv(RUSTC, args);
        let fs = FakeFs {
            links: links.iter().map(|(f, t)| (f.into(), t.into())).collect(),
        };
        let process = ProcessView {
            argv: &argv,
            cwd: Path::new(WS),
            fs: &fs,
        };
        let worker = WorkerView {
            roots: &roots,
            writable: &roots,
            matching_tools: &tools,
            programs: &[],
        };
        assess(&process, &worker).map_err(|e| e.code())
    }

    #[test]
    fn paths_the_lexical_check_missed_are_not_exported() {
        let outside = Err("path_not_exported".to_string());
        for args in [
            "--crate-type lib src/../../../x.rs",
            "--crate-type lib x.rs -L/srv/lib",
            "--crate-type lib x.rs -Lnative=/srv/lib",
            "--crate-type lib x.rs -Clink-arg=-L/srv/lib",
            "--crate-type lib x.rs -C link-args=-L/home/u/ws/a -L/srv/b",
        ] {
            assert_eq!(verdict_with_links(args, &[]), outside, "{args}");
        }
        let inside = "--crate-type lib x.rs -L/home/u/build/deps -Clink-arg=-L/home/u/ws/a";
        assert_eq!(verdict_with_links(inside, &[]), Ok(()));
    }

    #[test]
    fn a_symlink_out_of_a_root_is_not_exported() {
        let vendor = [("/home/u/ws/vendor", "/srv/vendor")];
        let via_dir = "--crate-type lib vendor/x/src/lib.rs";
        assert_eq!(
            verdict_with_links(via_dir, &vendor),
            Err("path_not_exported".into())
        );
        let bare = [("/home/u/ws/lib.rs", "/srv/lib.rs")];
        assert_eq!(
            verdict_with_links("--crate-type lib lib.rs", &bare),
            Err("path_not_exported".into())
        );
        let inside = [("/home/u/ws/lib.rs", "/home/u/ws/src/lib.rs")];
        assert_eq!(
            verdict_with_links("--crate-type lib lib.rs", &inside),
            Ok(())
        );
    }

    #[test]
    fn a_unit_key_is_name_types_and_codegen_flags() {
        let key = |a: &str| unit_key(&argv(RUSTC, a));
        let alpha = key(ALPHA).unwrap();
        assert!(
            alpha.starts_with("alpha;lib;opt-level=3 embed-bitcode=no metadata=a5edbe019ca8077b")
        );
        assert_eq!(key(&format!("{ALPHA} -L dependency=/y")), Some(alpha));
        assert_eq!(key("-vV"), None);
    }

    #[test]
    fn host_filesystem_follows_symlinks_and_keeps_a_missing_tail() {
        let dir = std::env::temp_dir().join(format!("xcom-elig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let real = dir.join("real").canonicalize().unwrap();
        let resolved = HostFilesystem.resolve(&dir.join("link/new/../out.rlib"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(resolved, real.join("out.rlib"));
    }
}
