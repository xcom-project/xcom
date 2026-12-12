//! The frames the golden vectors pin, and a language-neutral JSON form of
//! their fields. The vector test and the generator example both include this
//! file; each supplies a `wire` module that names the codec's items.
//!
//! JSON form: byte strings are lowercase hex, text is a JSON string, an
//! absent option is `null`, and an enum is its variant name, or a one-key
//! object `{"Variant": value}` when it carries a value.
//! `docs/spec/vectors.md` defines the format.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde_json::{json, Value};

use super::wire::{
    encode, Attr, Entry, ExitStatus, FileFrame, FileStats, Frame, Hello, Kind, Lease, Listing, Now,
    Place, Root, RunTimes, SetTime, Spawn, Validator, PROTOCOL_VERSION,
};

/// A vector file: one `Frame` variant, or one `FileFrame` variant inside
/// `Frame::File`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Variant {
    pub frame: &'static str,
    pub file: Option<&'static str>,
}

impl Variant {
    /// The directory under the vector directory that holds the file.
    pub fn dir(self) -> &'static str {
        match self.file {
            Some(_) => "file",
            None => "frame",
        }
    }

    /// The file's path under the vector directory.
    pub fn path(self) -> String {
        let name = self.file.unwrap_or(self.frame);
        format!("{}/{name}.json", self.dir())
    }
}

/// Every pinned frame, grouped by the file it lives in, in case order.
pub fn vectors() -> BTreeMap<Variant, Vec<Frame>> {
    let mut out: BTreeMap<Variant, Vec<Frame>> = BTreeMap::new();
    for frame in every_frame() {
        out.entry(describe(&frame).0).or_default().push(frame);
    }
    out
}

/// The whole JSON document for one vector file.
pub fn document(variant: Variant, frames: &[Frame]) -> Value {
    let cases: Vec<Value> = frames
        .iter()
        .map(|f| json!({ "fields": describe(f).1, "hex": to_hex(&encode(f)) }))
        .collect();
    let mut doc = json!({ "frame": variant.frame, "cases": cases });
    if let Some(file) = variant.file {
        doc["file"] = json!(file);
    }
    doc
}

/// Writes every vector file under `dir`, one pretty JSON document each.
pub fn write_all(dir: &Path) -> io::Result<usize> {
    let vectors = vectors();
    for (variant, frames) in &vectors {
        fs::create_dir_all(dir.join(variant.dir()))?;
        let text = serde_json::to_string_pretty(&document(*variant, frames))?;
        fs::write(dir.join(variant.path()), text + "\n")?;
    }
    Ok(vectors.len())
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(format!("not hex: {text:?}"));
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|e| format!("{e} at {i}")))
        .collect()
}

/// A frame's vector file and its fields.
pub fn describe(frame: &Frame) -> (Variant, Value) {
    let (name, fields) = match frame {
        Frame::File(file) => {
            let (file_name, fields) = file_fields(file);
            let variant = Variant {
                frame: "File",
                file: Some(file_name),
            };
            return (variant, fields);
        }
        Frame::Hello(hello) => ("Hello", hello_fields(hello)),
        Frame::Spawn(spawn) => ("Spawn", spawn_fields(spawn)),
        other => process_fields(other).unwrap_or_else(|| control_fields(other)),
    };
    (
        Variant {
            frame: name,
            file: None,
        },
        fields,
    )
}

/// Frames about one placed process's run. `None` for any other frame.
fn process_fields(frame: &Frame) -> Option<(&'static str, Value)> {
    let described = match frame {
        Frame::Started {
            id,
            queued_us,
            start_us,
        } => (
            "Started",
            json!({ "id": id, "queued_us": queued_us, "start_us": start_us }),
        ),
        Frame::Stdout { id, bytes } => ("Stdout", json!({ "id": id, "bytes": to_hex(bytes) })),
        Frame::Stderr { id, bytes } => ("Stderr", json!({ "id": id, "bytes": to_hex(bytes) })),
        Frame::Exit { id, status } => ("Exit", json!({ "id": id, "status": exit_status(status) })),
        Frame::Signal { id, signo } => ("Signal", json!({ "id": id, "signo": signo })),
        Frame::Error { id, message } => ("Error", json!({ "id": id, "message": message })),
        Frame::Stats { id, stats, times } => (
            "Stats",
            json!({ "id": id, "stats": stats_fields(stats), "times": times_fields(times) }),
        ),
        _ => return None,
    };
    Some(described)
}

fn control_fields(frame: &Frame) -> (&'static str, Value) {
    match frame {
        Frame::Heartbeat {
            capacity_milli,
            running,
            speed_milli,
        } => (
            "Heartbeat",
            json!({
                "capacity_milli": capacity_milli,
                "running": running,
                "speed_milli": speed_milli,
            }),
        ),
        Frame::Probe { nice } => ("Probe", json!({ "nice": nice })),
        Frame::Placement {
            id,
            place,
            reason,
            jobserver,
        } => (
            "Placement",
            json!({ "id": id, "place": place_name(*place), "reason": reason, "jobserver": jobserver }),
        ),
        Frame::Rerun {
            id,
            reason,
            jobserver,
        } => (
            "Rerun",
            json!({ "id": id, "reason": reason, "jobserver": jobserver }),
        ),
        other => unreachable!("every frame has a description: {other:?}"),
    }
}

fn hello_fields(hello: &Hello) -> Value {
    json!({
        "version": hello.version,
        "fingerprints": hello.fingerprints,
        "threads": hello.threads,
    })
}

fn spawn_fields(spawn: &Spawn) -> Value {
    let argv: Vec<String> = spawn.argv.iter().map(|a| to_hex(a)).collect();
    let env: Vec<[String; 2]> = spawn
        .env
        .iter()
        .map(|(k, v)| [to_hex(k), to_hex(v)])
        .collect();
    json!({
        "id": spawn.id,
        "argv": argv,
        "cwd": to_hex(&spawn.cwd),
        "env": env,
        "nice": spawn.nice,
    })
}

fn exit_status(status: &ExitStatus) -> Value {
    match status {
        ExitStatus::Code(c) => json!({ "Code": c }),
        ExitStatus::Signal(s) => json!({ "Signal": s }),
    }
}

fn place_name(place: Place) -> &'static str {
    match place {
        Place::Home => "Home",
        Place::Remote => "Remote",
    }
}

fn stats_fields(stats: &FileStats) -> Value {
    json!({
        "put_bytes": stats.put_bytes,
        "put_us": stats.put_us,
        "home_requests": stats.home_requests,
        "home_wait_us": stats.home_wait_us,
        "cold_misses": stats.cold_misses,
        "cold_miss_us": stats.cold_miss_us,
    })
}

fn times_fields(times: &RunTimes) -> Value {
    json!({ "run_us": times.run_us, "flush_us": times.flush_us })
}

fn file_fields(frame: &FileFrame) -> (&'static str, Value) {
    path_request_fields(frame)
        .or_else(|| change_fields(frame))
        .unwrap_or_else(|| reply_fields(frame))
}

/// Requests that carry only a request id and maybe one path.
fn path_request_fields(frame: &FileFrame) -> Option<(&'static str, Value)> {
    let path_request = |name, req, path: &[u8]| (name, json!({ "req": req, "path": to_hex(path) }));
    let described = match frame {
        FileFrame::Dir { req, path } => path_request("Dir", req, path),
        FileFrame::Get { req, path } => path_request("Get", req, path),
        FileFrame::Stat { req, path } => path_request("Stat", req, path),
        FileFrame::Unlink { req, path } => path_request("Unlink", req, path),
        FileFrame::Rmdir { req, path } => path_request("Rmdir", req, path),
        FileFrame::Roots { req } => ("Roots", json!({ "req": req })),
        _ => return None,
    };
    Some(described)
}

/// Requests that change home's tree. `None` for any other frame.
fn change_fields(frame: &FileFrame) -> Option<(&'static str, Value)> {
    let described = match frame {
        FileFrame::Rename {
            req,
            from,
            to,
            noreplace,
        } => (
            "Rename",
            json!({ "req": req, "from": to_hex(from), "to": to_hex(to), "noreplace": noreplace }),
        ),
        FileFrame::SetAttr {
            req,
            path,
            mode,
            atime,
            mtime,
        } => (
            "SetAttr",
            json!({
                "req": req,
                "path": to_hex(path),
                "mode": mode,
                "atime": set_time(atime),
                "mtime": set_time(mtime),
            }),
        ),
        other => return make_fields(other),
    };
    Some(described)
}

/// Requests that make an entry or its content. `None` for any other frame.
fn make_fields(frame: &FileFrame) -> Option<(&'static str, Value)> {
    let described = match frame {
        FileFrame::Create {
            req,
            path,
            mode,
            exclusive,
            writer,
        } => (
            "Create",
            json!({ "req": req, "path": to_hex(path), "mode": mode, "exclusive": exclusive, "writer": writer }),
        ),
        FileFrame::Mkdir {
            req,
            path,
            mode,
            writer,
        } => (
            "Mkdir",
            json!({ "req": req, "path": to_hex(path), "mode": mode, "writer": writer }),
        ),
        FileFrame::Put {
            req,
            path,
            mode,
            len,
            writer,
        } => (
            "Put",
            json!({ "req": req, "path": to_hex(path), "mode": mode, "len": len, "writer": writer }),
        ),
        _ => return None,
    };
    Some(described)
}

fn reply_fields(frame: &FileFrame) -> (&'static str, Value) {
    match frame {
        FileFrame::Listing { req, listing } => ("Listing", listing_fields(*req, listing)),
        FileFrame::Content { req, attr, racy } => (
            "Content",
            json!({ "req": req, "attr": attr_fields(attr), "racy": racy }),
        ),
        FileFrame::Chunk { req, bytes } => ("Chunk", json!({ "req": req, "bytes": to_hex(bytes) })),
        FileFrame::Failed { req, errno } => ("Failed", json!({ "req": req, "errno": errno })),
        FileFrame::Attrs { req, attr, lease } => (
            "Attrs",
            json!({ "req": req, "attr": attr_fields(attr), "lease": lease_name(*lease) }),
        ),
        FileFrame::Done { req } => ("Done", json!({ "req": req })),
        FileFrame::RootList { req, roots } => ("RootList", root_list_fields(*req, roots)),
        other => notice_fields(other),
    }
}

fn notice_fields(frame: &FileFrame) -> (&'static str, Value) {
    match frame {
        FileFrame::Invalidate { dir, name, now } => (
            "Invalidate",
            json!({ "dir": to_hex(dir), "name": to_hex(name), "now": now_fields(now) }),
        ),
        FileFrame::PutFailed { path, errno } => {
            ("PutFailed", json!({ "path": to_hex(path), "errno": errno }))
        }
        other => unreachable!("every file frame has a description: {other:?}"),
    }
}

fn listing_fields(req: u64, listing: &Listing) -> Value {
    let entries: Vec<Value> = listing
        .entries
        .iter()
        .map(|e: &Entry| json!({ "name": to_hex(&e.name), "attr": attr_fields(&e.attr) }))
        .collect();
    json!({ "req": req, "lease": lease_name(listing.lease), "entries": entries })
}

fn root_list_fields(req: u64, roots: &[Root]) -> Value {
    let roots: Vec<Value> = roots
        .iter()
        .map(|r| json!({ "path": to_hex(&r.path), "writable": r.writable }))
        .collect();
    json!({ "req": req, "roots": roots })
}

fn attr_fields(attr: &Attr) -> Value {
    let kind = match attr.kind {
        Kind::File => "File",
        Kind::Dir => "Dir",
    };
    let Validator {
        ino,
        size,
        mtime_ns,
        ctime_ns,
    } = attr.validator;
    json!({
        "kind": kind,
        "mode": attr.mode,
        "nlink": attr.nlink,
        "validator": { "ino": ino, "size": size, "mtime_ns": mtime_ns, "ctime_ns": ctime_ns },
    })
}

fn lease_name(lease: Lease) -> &'static str {
    match lease {
        Lease::None => "None",
        Lease::Watched => "Watched",
        Lease::Static => "Static",
    }
}

fn now_fields(now: &Now) -> Value {
    match now {
        Now::Unknown => json!("Unknown"),
        Now::Gone => json!("Gone"),
        Now::Is(attr) => json!({ "Is": attr_fields(attr) }),
    }
}

fn set_time(time: &SetTime) -> Value {
    match time {
        SetTime::Keep => json!("Keep"),
        SetTime::Now => json!("Now"),
        SetTime::At(ns) => json!({ "At": ns }),
    }
}

fn every_frame() -> Vec<Frame> {
    let files = [
        file_read_frames(),
        file_content_frames(),
        invalidate_frames(),
    ]
    .into_iter()
    .chain([
        file_request_frames(),
        file_change_frames(),
        file_reply_frames(),
    ])
    .flatten();
    [setup_frames(), output_frames(), control_frames()]
        .into_iter()
        .flatten()
        .chain(files.map(Frame::File))
        .collect()
}

fn setup_frames() -> Vec<Frame> {
    vec![
        Frame::Hello(Hello {
            version: PROTOCOL_VERSION,
            fingerprints: BTreeMap::from([
                ("rustc".into(), "rustc 1.99.1\nhost: x".into()),
                ("cc".into(), "clang 23".into()),
            ]),
            threads: 12,
        }),
        Frame::Spawn(Spawn {
            id: 7,
            argv: vec![b"/bin/rustc".to_vec(), vec![0xff, 0x00, b'-']],
            cwd: b"/home/u/p".to_vec(),
            env: vec![(b"K".to_vec(), b"v=1".to_vec()), (vec![], vec![])],
            nice: -5,
        }),
        Frame::Started {
            id: 7,
            queued_us: 12,
            start_us: u64::MAX,
        },
        Frame::Hello(Hello {
            version: PROTOCOL_VERSION,
            fingerprints: BTreeMap::new(),
            threads: 1,
        }),
        Frame::Hello(Hello {
            version: PROTOCOL_VERSION,
            fingerprints: BTreeMap::from([(MULTIBYTE_KEY.into(), MULTIBYTE_TEXT.into())]),
            threads: 2,
        }),
        Frame::Hello(Hello {
            version: PROTOCOL_VERSION,
            fingerprints: BTreeMap::from([
                (CRAB_KEY.into(), "b".into()),
                (FULLWIDTH_TILDE_KEY.into(), "a".into()),
                ("a".into(), "c".into()),
            ]),
            threads: 3,
        }),
        Frame::Spawn(Spawn {
            id: 8,
            argv: vec![],
            cwd: vec![],
            env: vec![],
            nice: 0,
        }),
    ]
}

/// One character of each UTF-8 length: `e` (1 byte), `é` (2), `✓` (3), `🦀` (4).
const MULTIBYTE_TEXT: &str = "caf\u{e9} \u{2713} \u{1f980}";
/// U+FF5E and U+1F980 sort one way by UTF-8 bytes (EF before F0) and the other
/// by UTF-16 code units (D83E before FF5E). A map sorted by anything but bytes
/// writes them in the wrong order.
const FULLWIDTH_TILDE_KEY: &str = "\u{ff5e}";
const CRAB_KEY: &str = "\u{1f980}";
const MULTIBYTE_KEY: &str = "\u{30b3}\u{30f3}\u{30d1}\u{30a4}\u{30e9}";

fn output_frames() -> Vec<Frame> {
    vec![
        Frame::Stdout {
            id: 7,
            bytes: (0..=255).collect(),
        },
        Frame::Stderr {
            id: u64::MAX,
            bytes: vec![],
        },
        Frame::Exit {
            id: 7,
            status: ExitStatus::Code(-1),
        },
        Frame::Exit {
            id: 7,
            status: ExitStatus::Signal(15),
        },
        Frame::Signal { id: 7, signo: 2 },
        Frame::Error {
            id: 0,
            message: "no such file".into(),
        },
        Frame::Error {
            id: 1,
            message: MULTIBYTE_TEXT.into(),
        },
        Frame::Error {
            id: 2,
            message: "a\0b".into(),
        },
        Frame::Stats {
            id: 3,
            stats: FileStats {
                put_bytes: 1,
                put_us: 2,
                home_requests: 3,
                home_wait_us: 4,
                cold_misses: 5,
                cold_miss_us: u64::MAX,
            },
            times: RunTimes {
                run_us: 7,
                flush_us: u64::MAX,
            },
        },
    ]
}

fn control_frames() -> Vec<Frame> {
    vec![
        Frame::Heartbeat {
            capacity_milli: 4_800,
            running: 3,
            speed_milli: 612_500,
        },
        Frame::Probe { nice: 10 },
        Frame::Placement {
            id: 3,
            place: Place::Remote,
            reason: "eligible".into(),
            jobserver: String::new(),
        },
        Frame::Placement {
            id: 3,
            place: Place::Home,
            reason: "crate_type_bin".into(),
            jobserver: "-j --jobserver-auth=fifo:/run/x".into(),
        },
        Frame::Rerun {
            id: 3,
            reason: "heartbeat_timeout".into(),
            jobserver: "-j --jobserver-auth=fifo:/run/x".into(),
        },
    ]
}

fn file_attr(size: u64) -> Attr {
    Attr {
        kind: Kind::File,
        mode: 0o644,
        nlink: 1,
        validator: Validator {
            ino: 42,
            size,
            mtime_ns: 1_700_000_000_123_456_789,
            ctime_ns: -5,
        },
    }
}

fn path(p: &str) -> Vec<u8> {
    p.as_bytes().to_vec()
}

fn file_read_frames() -> Vec<FileFrame> {
    let listing = Listing {
        lease: Lease::Watched,
        entries: vec![
            Entry {
                name: path("a.rs"),
                attr: file_attr(10),
            },
            Entry {
                name: path("src"),
                attr: Attr {
                    kind: Kind::Dir,
                    ..file_attr(4096)
                },
            },
        ],
    };
    let empty = Listing {
        lease: Lease::Static,
        entries: vec![],
    };
    vec![
        FileFrame::Dir {
            req: 1,
            path: path("/home/u/p"),
        },
        FileFrame::Get {
            req: 2,
            path: vec![b'/', 0xff, 0x80],
        },
        FileFrame::Listing { req: 3, listing },
        FileFrame::Listing {
            req: 4,
            listing: empty,
        },
        FileFrame::Listing {
            req: 20,
            listing: Listing {
                lease: Lease::None,
                entries: vec![Entry {
                    name: path("a.rs"),
                    attr: file_attr(10),
                }],
            },
        },
    ]
}

fn file_content_frames() -> Vec<FileFrame> {
    vec![
        FileFrame::Content {
            req: 5,
            attr: file_attr(3),
            racy: true,
        },
        FileFrame::Chunk {
            req: 5,
            bytes: path("abc"),
        },
        FileFrame::Content {
            req: 21,
            attr: file_attr(0),
            racy: false,
        },
        // Linux ENOENT, written out so the pinned bytes are the same on every host.
        FileFrame::Failed { req: 6, errno: 2 },
    ]
}

fn invalidate_frames() -> Vec<FileFrame> {
    let invalidate = |name: &str, now| FileFrame::Invalidate {
        dir: path("/home/u/p"),
        name: path(name),
        now,
    };
    vec![
        invalidate("", Now::Unknown),
        invalidate("a", Now::Is(file_attr(9))),
        invalidate("b", Now::Gone),
    ]
}

fn file_request_frames() -> Vec<FileFrame> {
    vec![
        FileFrame::Stat {
            req: 7,
            path: path("/p/a"),
        },
        FileFrame::Roots { req: 8 },
        FileFrame::Create {
            req: 9,
            path: path("/p/new"),
            mode: 0o644,
            exclusive: true,
            writer: Some(3),
        },
        FileFrame::Mkdir {
            req: 10,
            path: path("/p/d"),
            mode: 0o755,
            writer: None,
        },
        FileFrame::Rename {
            req: 11,
            from: path("/p/a"),
            to: path("/p/b"),
            noreplace: true,
        },
        FileFrame::Create {
            req: 22,
            path: path("/p/new"),
            mode: 0o600,
            exclusive: false,
            writer: None,
        },
        FileFrame::Rename {
            req: 23,
            from: path("/p/a"),
            to: path("/p/b"),
            noreplace: false,
        },
    ]
}

fn file_change_frames() -> Vec<FileFrame> {
    let set_attr = |req, mode, atime, mtime| FileFrame::SetAttr {
        req,
        path: path("/p/a"),
        mode,
        atime,
        mtime,
    };
    vec![
        FileFrame::Unlink {
            req: 12,
            path: path("/p/a"),
        },
        FileFrame::Rmdir {
            req: 13,
            path: path("/p/d"),
        },
        set_attr(14, Some(0o755), SetTime::Now, SetTime::At(-3)),
        set_attr(15, None, SetTime::Keep, SetTime::Keep),
        FileFrame::Put {
            req: 16,
            path: path("/p/out"),
            mode: 0o600,
            len: 1 << 40,
            writer: Some(u64::MAX),
        },
    ]
}

fn file_reply_frames() -> Vec<FileFrame> {
    vec![
        FileFrame::Attrs {
            req: 17,
            attr: file_attr(1),
            lease: Lease::Watched,
        },
        FileFrame::Done { req: 18 },
        FileFrame::RootList {
            req: 19,
            roots: vec![Root {
                path: path("/p"),
                writable: true,
            }],
        },
        FileFrame::RootList {
            req: 24,
            roots: vec![Root {
                path: path("/ro"),
                writable: false,
            }],
        },
        FileFrame::RootList {
            req: 25,
            roots: vec![],
        },
        FileFrame::Attrs {
            req: 26,
            attr: file_attr(1),
            lease: Lease::None,
        },
        // Linux ENOSPC, as above.
        FileFrame::PutFailed {
            path: path("/p/out"),
            errno: 28,
        },
    ]
}
