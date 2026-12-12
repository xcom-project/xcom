//! The run directory: where a run keeps its events and its end, and where
//! anything that wants to know about a run reads them (`docs/spec/events.md`).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::event::{Body, Event, EVENT_VERSION};
use super::state::RunState;

/// The names of the files of a run directory that the spec lists.
pub const FILES: &[&str] = &[
    "start.json",
    "pid",
    "events.ndjson",
    "summary.json",
    "stdout.log",
    "stderr.log",
    "cancel.json",
];

/// Finished runs kept when a new run starts.
const KEEP_FINISHED: usize = 50;

/// `start.json`.
#[derive(Debug, Serialize, Deserialize)]
pub struct StartRecord {
    pub v: u32,
    pub run_id: String,
    pub pid: u32,
    /// Field 22 of `/proc/PID/stat`: when the process started, in clock
    /// ticks after boot. A pid is reused; the pid with this start time is
    /// not. `None` for a run that xcom made before it recorded this, or
    /// where `/proc` has no such file.
    #[serde(default)]
    pub pid_start_ticks: Option<u64>,
    pub started_unix_ms: u64,
    pub cwd: String,
    pub argv: Vec<String>,
    pub detached: bool,
}

/// When process `pid` started, in clock ticks after boot (field 22 of
/// `/proc/PID/stat`); `None` when it is gone or `/proc` cannot say.
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    start_ticks_in(&stat)
}

/// The start time from a `/proc/PID/stat` line. The command name may hold
/// spaces and parentheses, so fields are counted from the last `)`: the
/// field after it is the third, so the 22nd is the 20th after it.
fn start_ticks_in(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// The directory that holds every run.
pub fn runs_root() -> Result<PathBuf> {
    Ok(crate::ssh::state_dir()?.join("runs"))
}

#[derive(Debug)]
pub struct RunDir {
    id: String,
    path: PathBuf,
}

impl RunDir {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn events_path(&self) -> PathBuf {
        self.file("events.ndjson")
    }

    pub fn summary_path(&self) -> PathBuf {
        self.file("summary.json")
    }

    /// Makes the directory of a new run, and removes the oldest finished
    /// runs beyond `KEEP_FINISHED`.
    pub fn create(root: &Path, now_ms: u64) -> Result<RunDir> {
        make_private_dir(root)?;
        loop {
            let id = make_id(now_ms, random_tail()?);
            let path = root.join(&id);
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    prune(root, KEEP_FINISHED);
                    return Ok(RunDir { id, path });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("cannot make {}", path.display())),
            }
        }
    }

    /// The directory of a run that `--detach` made before it started the run.
    pub fn reserved(root: &Path, id: &str) -> Result<RunDir> {
        if !is_run_id(id) {
            bail!("'{id}' is not a run id");
        }
        let path = root.join(id);
        if !path.is_dir() {
            bail!("no run directory {}", path.display());
        }
        Ok(RunDir {
            id: id.to_string(),
            path,
        })
    }

    pub fn open(root: &Path, id: &str) -> RunDir {
        RunDir {
            id: id.to_string(),
            path: root.join(id),
        }
    }

    pub fn write_start(&self, record: &StartRecord) -> Result<()> {
        let text = serde_json::to_string(record)? + "\n";
        write_private(&self.file("start.json"), text.as_bytes())?;
        write_private(&self.file("pid"), format!("{}\n", record.pid).as_bytes())
    }

    /// The events file, to be appended to a line at a time.
    pub fn open_events(&self) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.events_path())
    }

    /// The last word on a run: the keys of `run_ended` and the id, made in
    /// one rename so a reader never sees half of it.
    pub fn write_summary(&self, ended: &Event) -> Result<()> {
        let Body::RunEnded { .. } = &ended.body else {
            bail!("the summary is made from run_ended");
        };
        let mut value = serde_json::to_value(ended)?;
        let object = value.as_object_mut().context("an event is an object")?;
        for key in ["seq", "ts_ms", "event"] {
            object.remove(key);
        }
        let mut out = serde_json::Map::new();
        out.insert("v".into(), EVENT_VERSION.into());
        out.insert("run_id".into(), self.id.clone().into());
        out.extend(object.clone().into_iter().filter(|(k, _)| k != "v"));
        let text = serde_json::to_string(&out)? + "\n";
        let temp = self.file("summary.json.tmp");
        write_private(&temp, text.as_bytes())?;
        std::fs::rename(&temp, self.summary_path()).context("cannot finish summary.json")
    }

    pub fn has_ended(&self) -> bool {
        self.summary_path().exists()
    }

    pub fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.file("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// True while the process of the run exists.
    pub fn is_alive(&self) -> bool {
        self.pid().is_some_and(pid_exists)
    }

    /// The run as its events say now.
    pub fn fold(&self) -> RunState {
        let text = std::fs::read_to_string(self.events_path()).unwrap_or_default();
        RunState::from_events_text(&text)
    }
}

fn pid_exists(pid: u32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid as i32) else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    }
}

fn make_private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot make {}", dir.display()))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Hex digits after the dash of an id made today.
const TAIL_DIGITS: usize = 32;

/// Hex digits after the dash of an id made before ids carried 128 bits. They
/// stay readable by `xcom top`; a server that hands ids to other programs
/// takes only the long form (`is_unguessable_id`).
const LEGACY_TAIL_DIGITS: usize = 4;

/// `YYYYMMDDTHHMMSS-` and 32 lower-case hex digits: the start in UTC, then
/// 128 random bits. Ids sort by start time. The tail was four digits from the
/// pid and the clock, which left under 16 bits to guess.
pub fn make_id(now_ms: u64, tail: u128) -> String {
    let (y, mo, d, h, mi, s) = utc(now_ms / 1000);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}-{tail:032x}")
}

fn random_tail() -> Result<u128> {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("the system random source failed"))?;
    Ok(u128::from_be_bytes(bytes))
}

/// An id of today's form or of the old one.
pub fn is_run_id(text: &str) -> bool {
    matches!(tail_of(text), Some(tail) if [TAIL_DIGITS, LEGACY_TAIL_DIGITS].contains(&tail.len()))
}

/// An id with 128 random bits: the only kind a program outside xcom is given.
pub fn is_unguessable_id(text: &str) -> bool {
    matches!(tail_of(text), Some(tail) if tail.len() == TAIL_DIGITS)
}

/// The hex tail of `text` when its first 16 bytes are `YYYYMMDDTHHMMSS-` and
/// the tail is lower-case hex.
fn tail_of(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let stamp_ok = bytes.len() > 16
        && bytes[..8].iter().all(u8::is_ascii_digit)
        && bytes[8] == b'T'
        && bytes[9..15].iter().all(u8::is_ascii_digit)
        && bytes[15] == b'-';
    let tail = text.get(16..).filter(|_| stamp_ok)?;
    let hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
    tail.bytes().all(|b| hex(&b)).then_some(tail)
}

/// Civil time in UTC from Unix seconds (Howard Hinnant's `civil_from_days`).
fn utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rest = (secs % 86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, rest / 3600, rest % 3600 / 60, rest % 60)
}

/// The ids in `root`, oldest first.
pub fn list(root: &Path) -> Vec<String> {
    let mut ids: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_run_id(name))
        .collect();
    ids.sort();
    ids
}

/// Removes the oldest finished runs beyond `keep`. A run with no summary is
/// never removed: it may be live.
fn prune(root: &Path, keep: usize) {
    let finished: Vec<String> = list(root)
        .into_iter()
        .filter(|id| RunDir::open(root, id).has_ended())
        .collect();
    let excess = finished.len().saturating_sub(keep);
    for id in finished.into_iter().take(excess) {
        let _ = std::fs::remove_dir_all(root.join(id));
    }
}

/// Which run a command named: its id or a prefix of one, or the newest.
pub fn find(root: &Path, query: Option<&str>) -> Result<RunDir> {
    let ids = list(root);
    if ids.is_empty() {
        bail!(
            "no run found in {}. Start one with: xcom run -- COMMAND",
            root.display()
        );
    }
    let Some(query) = query else {
        let newest_live = ids
            .iter()
            .rev()
            .map(|id| RunDir::open(root, id))
            .find(|run| !run.has_ended() && run.is_alive());
        let run = newest_live.unwrap_or_else(|| RunDir::open(root, ids.last().unwrap()));
        return Ok(run);
    };
    let matches: Vec<&String> = ids.iter().filter(|id| id.starts_with(query)).collect();
    match matches.as_slice() {
        [one] => Ok(RunDir::open(root, one)),
        [] => bail!("'{query}' names no run. Runs: {}", recent(&ids).join(", ")),
        many => bail!(
            "'{query}' names {} runs ({}). Give more of the id",
            many.len(),
            recent(&many.iter().map(|s| (*s).clone()).collect::<Vec<_>>()).join(", ")
        ),
    }
}

fn recent(ids: &[String]) -> Vec<String> {
    ids.iter().rev().take(5).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::event::Summary;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xcom-rundir-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_start_time_is_field_22_even_when_the_command_name_has_parentheses() {
        let tail = "S 1 4242 4242 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 2";
        assert_eq!(
            start_ticks_in(&format!("4242 (xcom) {tail}")),
            Some(987_654)
        );
        let odd = format!("4242 (a) b (c 1 2 3) {tail}");
        assert_eq!(start_ticks_in(&odd), Some(987_654));
        assert_eq!(start_ticks_in("4242 (xcom) S 1"), None);
        assert_eq!(start_ticks_in("no parenthesis"), None);
    }

    #[test]
    fn this_process_has_a_start_time_and_a_missing_one_has_none() {
        assert!(process_start_ticks(std::process::id()).is_some());
        assert_eq!(process_start_ticks(u32::MAX), None);
    }

    #[test]
    fn an_id_is_the_utc_start_and_sorts_by_it() {
        // 2026-11-17 14:25:30 UTC.
        let ms = 1_794_925_530_000;
        assert_eq!(
            make_id(ms, 0x4f2a),
            "20261117T142530-00000000000000000000000000004f2a"
        );
        assert_eq!(make_id(0, 0), format!("19700101T000000-{:032}", 0));
        assert!(make_id(ms, 1) < make_id(ms + 1000, 0));
        assert!(is_run_id(&make_id(ms, u128::MAX)));
        assert!(is_unguessable_id(&make_id(ms, 7)));
        assert!(is_run_id("20261117T142530-4f2a"), "an old id still reads");
        assert!(!is_unguessable_id("20261117T142530-4f2a"));
        for bad in [
            "",
            "20261117T142530-4F2A",
            "20261117T142530",
            "20261117T142530-",
            "20261117T142530-4f2",
            "x0261117T142530-4f2a",
            "20261117T142530-../../..",
            "20261117T142530-é",
        ] {
            assert!(!is_run_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_new_run_gets_a_private_directory_and_ids_do_not_collide() {
        let root = tmp("create");
        let a = RunDir::create(&root, 1_794_925_530_000).unwrap();
        let b = RunDir::create(&root, 1_794_925_530_000).unwrap();
        assert_ne!(a.id(), b.id());
        assert!(is_unguessable_id(a.id()), "{}", a.id());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(a.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(list(&root).len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_newest_live_run_is_found_before_a_newer_finished_one() {
        let root = tmp("find");
        let live = RunDir::create(&root, 1_794_925_530_000).unwrap();
        let done = RunDir::create(&root, 1_794_925_540_000).unwrap();
        std::fs::write(live.path().join("pid"), format!("{}\n", std::process::id())).unwrap();
        std::fs::write(done.summary_path(), "{}").unwrap();
        assert_eq!(find(&root, None).unwrap().id(), live.id());
        std::fs::remove_file(live.path().join("pid")).unwrap();
        assert_eq!(find(&root, None).unwrap().id(), done.id());
        let prefix = &live.id()[..16];
        assert_eq!(find(&root, Some(prefix)).unwrap().id(), live.id());
        assert!(find(&root, Some("2026"))
            .unwrap_err()
            .to_string()
            .contains("2 runs"));
        assert!(find(&root, Some("1999")).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_root_says_how_to_start_a_run() {
        let err = find(Path::new("/nonexistent/xcom/runs"), None).unwrap_err();
        assert!(err.to_string().contains("xcom run -- COMMAND"), "{err}");
    }

    #[test]
    fn pruning_keeps_the_newest_finished_runs_and_every_unfinished_one() {
        let root = tmp("prune");
        for n in 0..5u64 {
            let run = RunDir::create(&root, 1_794_925_530_000 + n * 1000).unwrap();
            if n != 1 {
                std::fs::write(run.summary_path(), "{}").unwrap();
            }
        }
        prune(&root, 2);
        let left = list(&root);
        assert_eq!(left.len(), 3, "{left:?}");
        assert!(
            left[0].contains("142531"),
            "the unfinished run stays: {left:?}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_summary_is_the_end_event_without_its_line_keys() {
        let root = tmp("summary");
        let run = RunDir::create(&root, 1_794_925_530_000).unwrap();
        let ended = Event {
            v: EVENT_VERSION,
            seq: 9,
            ts_ms: 10,
            body: Body::RunEnded {
                ran: true,
                exit: Some(0),
                signal: None,
                xcom_exit: 0,
                elapsed_ms: 5,
                problems: 0,
                summary: Summary { machines: vec![] },
            },
        };
        run.write_summary(&ended).unwrap();
        let text = std::fs::read_to_string(run.summary_path()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["v"], 1);
        assert_eq!(value["run_id"], run.id());
        assert_eq!(value["xcom_exit"], 0);
        assert!(value.get("seq").is_none() && value.get("event").is_none());
        assert!(!run.path().join("summary.json.tmp").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
