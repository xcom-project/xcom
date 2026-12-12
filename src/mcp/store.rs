//! The run directories, read with every path confined. No call names a
//! path: a tool gives a run id, and the files read are a fixed list under
//! `runs/RUN_ID` (`docs/mcp.md`, "Security").

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::ToolError;
use crate::live::event::EVENT_VERSION;
use crate::live::hub::now_ms;
use crate::live::rundir::{self, RunDir};
use crate::live::state::{RunState, Snapshot};

/// A run id with 128 random bits. A program outside xcom is given no other
/// kind, and no prefix of one.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct RunId(String);

impl TryFrom<String> for RunId {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        match rundir::is_unguessable_id(&text) {
            true => Ok(RunId(text)),
            false => Err(format!(
                "{text:?} is not a run id: expected YYYYMMDDTHHMMSS- and 32 lower-case hex digits, \
                 as `run` and `runs` give it"
            )),
        }
    }
}

impl RunId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    fn file(self) -> &'static str {
        match self {
            Stream::Stdout => "stdout.log",
            Stream::Stderr => "stderr.log",
        }
    }
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open() -> Result<Store, ToolError> {
        let root = rundir::runs_root().map_err(|e| {
            ToolError::failed(format!(
                "cannot find xcom's state directory: {e:#}. Set XCOM_STATE_DIR or HOME and start the server again."
            ))
        })?;
        Ok(Store { root })
    }

    /// The directory of a run. A link or a file is not one.
    pub fn run(&self, id: &RunId) -> Result<Run, ToolError> {
        let path = self.root.join(id.as_str());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() => Ok(Run::of(&self.root, id.as_str())),
            Ok(_) => Err(ToolError::failed(format!(
                "{} is not a run directory (it is a link or a file), so it is not read. \
                 List the runs with the `runs` tool.",
                id.as_str()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ToolError::failed(format!(
                "no run {} in this state directory. List the runs with the `runs` tool; a run \
                 older than the newest 50 finished runs is removed.",
                id.as_str()
            ))),
            Err(e) => Err(ToolError::failed(format!(
                "cannot look at run {}: {e}",
                id.as_str()
            ))),
        }
    }

    /// The newest runs with long ids, newest first.
    pub fn recent(&self, limit: usize) -> Vec<Run> {
        let ids = rundir::list(&self.root);
        let long = ids.iter().rev().filter(|id| rundir::is_unguessable_id(id));
        let runs = long.filter_map(|id| RunId::try_from(id.clone()).ok());
        runs.filter_map(|id| self.run(&id).ok())
            .take(limit)
            .collect()
    }
}

pub struct Run {
    dir: RunDir,
}

/// Which events a caller wants.
pub struct EventsAfter {
    pub after: u64,
    pub limit: usize,
}

pub struct EventsPage {
    pub events: Vec<Value>,
    pub next_after: u64,
    pub more: bool,
    pub ended: bool,
}

/// Which bytes of a log a caller wants.
pub struct LogSpan {
    pub stream: Stream,
    pub offset: u64,
    pub limit: usize,
}

pub struct LogChunk {
    pub text: String,
    pub next_offset: u64,
    pub size: u64,
    pub ended: bool,
}

/// Reads a file of a run directory, and never through a link.
fn open_plain(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

impl Run {
    fn of(root: &Path, id: &str) -> Run {
        Run {
            dir: RunDir::open(root, id),
        }
    }

    pub fn id(&self) -> &str {
        self.dir.id()
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn is_ended(&self) -> bool {
        self.dir.has_ended()
    }

    pub fn pid(&self) -> Option<u32> {
        self.dir.pid()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path().join(name)
    }

    pub fn cancel_requested(&self) -> bool {
        std::fs::symlink_metadata(self.file("cancel.json")).is_ok_and(|m| m.is_file())
    }

    /// A JSON file of the run, or None when it is missing, linked or damaged.
    pub fn json(&self, name: &str) -> Option<Value> {
        let mut text = String::new();
        open_plain(&self.file(name))
            .ok()?
            .read_to_string(&mut text)
            .ok()?;
        serde_json::from_str(&text).ok()
    }

    /// The whole events file as text, or nothing before the run writes one.
    fn events_text(&self) -> String {
        let mut text = String::new();
        if let Ok(mut file) = open_plain(&self.dir.events_path()) {
            let _ = file.read_to_string(&mut text);
        }
        text
    }

    pub fn command_started(&self) -> bool {
        RunState::from_events_text(&self.events_text()).has_command_started()
    }

    /// The run as `xcom top --json` shows it.
    pub fn snapshot(&self) -> Snapshot {
        let state = RunState::from_events_text(&self.events_text());
        let mut snap = state.snapshot(now_ms(), self.dir.is_alive());
        if snap.run_id.is_empty() {
            snap.run_id = self.id().to_string();
        }
        snap
    }

    /// Events with a `seq` above `want.after`, up to `want.limit`. Whether
    /// the run ended is read first: `summary.json` follows `run_ended`, so
    /// `ended` means that the events read here are all of them.
    pub fn events_after(&self, want: &EventsAfter) -> EventsPage {
        let ended = self.is_ended();
        let mut page = EventsPage {
            events: Vec::new(),
            next_after: want.after,
            more: false,
            ended,
        };
        let Ok(file) = open_plain(&self.dir.events_path()) else {
            return page;
        };
        let mut lines = BufReader::new(file);
        while let Some(event) = next_event(&mut lines) {
            let seq = event["seq"].as_u64().unwrap_or(0);
            if seq <= want.after {
                continue;
            }
            if page.events.len() == want.limit {
                page.more = true;
                break;
            }
            page.next_after = seq;
            page.events.push(event);
        }
        page
    }

    /// Bytes of a log. The cut moves to the end of a character, so a client
    /// that reads on from `next_offset` never splits one.
    pub fn log(&self, span: &LogSpan) -> Result<LogChunk, ToolError> {
        let ended = self.is_ended();
        let mut file = open_plain(&self.file(span.stream.file())).map_err(|_| {
            ToolError::failed(format!(
                "run {} has no {}: only a detached run, as `run` starts one, keeps its output in \
                 files; this one's went to the terminal that started it. `events` and `status` \
                 still work.",
                self.id(),
                span.stream.file()
            ))
        })?;
        let size = file.metadata().map_or(0, |m| m.len());
        let from = span.offset.min(size);
        let io_error = |e: std::io::Error| ToolError::failed(format!("cannot read the log: {e}"));
        file.seek(SeekFrom::Start(from)).map_err(io_error)?;
        // Three bytes past the limit finish a character the limit cut.
        let mut bytes = Vec::new();
        let want = span.limit as u64 + 3;
        file.take(want).read_to_end(&mut bytes).map_err(io_error)?;
        let (text, used) = cut_at_character(&bytes, span.limit);
        Ok(LogChunk {
            text,
            next_offset: from + used as u64,
            size,
            ended,
        })
    }
}

/// The next complete line of the events file that is an event this reader
/// knows: `v` is 1 and `seq` is a number. A half-written last line is not
/// complete, and waits for the next call.
fn next_event(lines: &mut impl BufRead) -> Option<Value> {
    loop {
        let mut line = Vec::new();
        lines.read_until(b'\n', &mut line).ok()?;
        if line.last() != Some(&b'\n') {
            return None;
        }
        let event: Value = match serde_json::from_slice(&line) {
            Ok(event) => event,
            Err(_) => continue,
        };
        if event["v"] == EVENT_VERSION && event["seq"].is_u64() {
            return Some(event);
        }
    }
}

/// `limit` bytes as text, moved on by up to three bytes when the limit cuts
/// a character, and the number of bytes used.
fn cut_at_character(bytes: &[u8], limit: usize) -> (String, usize) {
    let limit = limit.min(bytes.len());
    for end in limit..=bytes.len().min(limit + 3) {
        if let Ok(text) = std::str::from_utf8(&bytes[..end]) {
            return (text.to_string(), end);
        }
    }
    (String::from_utf8_lossy(&bytes[..limit]).into_owned(), limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_inside_a_character_moves_to_its_end() {
        let bytes = "aéb".as_bytes();
        assert_eq!(cut_at_character(bytes, 2), ("aé".to_string(), 3));
        assert_eq!(cut_at_character(bytes, 1), ("a".to_string(), 1));
        assert_eq!(cut_at_character(bytes, 10), ("aéb".to_string(), 4));
        assert_eq!(
            cut_at_character(&[0xff, b'x'], 1),
            ("\u{fffd}".to_string(), 1)
        );
    }

    #[test]
    fn a_run_id_is_the_long_form_only() {
        let long = "20261117T142530-0123456789abcdef0123456789abcdef";
        assert!(RunId::try_from(long.to_string()).is_ok());
        for bad in [
            "20261117T142530-4f2a",
            "../x",
            "",
            &long[..20],
            &long.to_uppercase(),
        ] {
            assert!(RunId::try_from(bad.to_string()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_half_written_last_line_is_left_for_the_next_read() {
        let text = "{\"v\":1,\"seq\":1}\nnot json\n{\"v\":2,\"seq\":2}\n{\"v\":1,\"seq\":3}\n{\"v\":1,\"se";
        let mut lines = std::io::Cursor::new(text.as_bytes());
        assert_eq!(next_event(&mut lines).unwrap()["seq"], 1);
        assert_eq!(next_event(&mut lines).unwrap()["seq"], 3);
        assert!(next_event(&mut lines).is_none());
    }
}
