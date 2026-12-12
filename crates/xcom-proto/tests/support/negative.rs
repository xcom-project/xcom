//! Vectors for input a receiver must reject, and for odd input it must accept.
//! Format: `docs/spec/vectors.md`. The vector test and the generator example
//! both include this file next to `cases.rs`.
#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{json, Value};

use super::cases::{describe, to_hex, Variant};
use super::wire::{encode, FileFrame, Frame, Hello, Root, SetTime, PROTOCOL_VERSION};

/// The frame limit of the spec, `len <= 64 MiB`.
pub const LIMIT: usize = 64 << 20;

/// One piece of a vector's input.
#[derive(Debug, Clone)]
pub enum Segment {
    Hex(Vec<u8>),
    Repeat { byte: u8, count: usize },
}

#[derive(Debug, Clone)]
pub enum Expect {
    /// The receiver ends the stream with an error of this category.
    Reject(&'static str),
    /// The receiver reads this frame and nothing remains. `fields` is the
    /// vector's JSON form of it.
    Accept {
        frame: Frame,
        variant: Variant,
        fields: Value,
    },
}

#[derive(Debug, Clone)]
pub struct Negative {
    pub name: &'static str,
    pub why: &'static str,
    pub segments: Vec<Segment>,
    pub expect: Expect,
}

impl Negative {
    /// Input too large to commit is written as segments, under `generated/`.
    pub fn is_generated(&self) -> bool {
        self.segments
            .iter()
            .any(|s| matches!(s, Segment::Repeat { .. }))
    }

    pub fn dir(&self) -> &'static str {
        if self.is_generated() {
            "generated"
        } else {
            "negative"
        }
    }

    pub fn path(&self) -> String {
        format!("{}/{}.json", self.dir(), self.name)
    }

    /// The whole input, expanded.
    pub fn input(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for segment in &self.segments {
            match segment {
                Segment::Hex(bytes) => out.extend_from_slice(bytes),
                Segment::Repeat { byte, count } => out.resize(out.len() + count, *byte),
            }
        }
        out
    }

    pub fn document(&self) -> Value {
        let mut doc = json!({ "name": self.name, "why": self.why });
        match &self.expect {
            Expect::Reject(reason) => {
                doc["outcome"] = json!("reject");
                doc["reason"] = json!(reason);
            }
            Expect::Accept {
                variant, fields, ..
            } => {
                doc["outcome"] = json!("accept");
                doc["frame"] = json!(variant.frame);
                if let Some(file) = variant.file {
                    doc["file"] = json!(file);
                }
                doc["fields"] = fields.clone();
            }
        }
        match self.segments.as_slice() {
            [Segment::Hex(bytes)] => doc["hex"] = json!(to_hex(bytes)),
            segments => {
                doc["segments"] = json!(segments.iter().map(segment_json).collect::<Vec<_>>())
            }
        }
        doc
    }
}

fn segment_json(segment: &Segment) -> Value {
    match segment {
        Segment::Hex(bytes) => json!({ "hex": to_hex(bytes) }),
        Segment::Repeat { byte, count } => {
            json!({ "repeat": { "byte": to_hex(&[*byte]), "count": count } })
        }
    }
}

/// Writes every negative and generated vector under `dir`.
pub fn write_all(dir: &Path) -> io::Result<usize> {
    let cases = all();
    for case in &cases {
        fs::create_dir_all(dir.join(case.dir()))?;
        let text = serde_json::to_string_pretty(&case.document())?;
        fs::write(dir.join(case.path()), text + "\n")?;
    }
    Ok(cases.len())
}

fn le32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

fn le64(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// A frame from its tag and body: the length prefix and the payload.
fn raw_frame(payload: &[u8]) -> Vec<u8> {
    [&le32(payload.len() as u32)[..], payload].concat()
}

fn hex_of(bytes: Vec<u8>) -> Vec<Segment> {
    vec![Segment::Hex(bytes)]
}

/// The name and the reason of a vector, before its input and outcome.
struct Case {
    name: &'static str,
    why: &'static str,
}

fn case(name: &'static str, why: &'static str) -> Case {
    Case { name, why }
}

impl Case {
    fn rejects(self, reason: &'static str, input: Vec<u8>) -> Negative {
        Negative {
            name: self.name,
            why: self.why,
            segments: hex_of(input),
            expect: Expect::Reject(reason),
        }
    }

    fn accepts(self, input: Vec<u8>, frame: Frame) -> Negative {
        let (variant, fields) = describe(&frame);
        Negative {
            name: self.name,
            why: self.why,
            segments: hex_of(input),
            expect: Expect::Accept {
                frame,
                variant,
                fields,
            },
        }
    }
}

/// An `Error` frame whose message bytes are `message`, which need not be UTF-8.
fn error_with_message(message: &[u8]) -> Vec<u8> {
    let payload = [&[9u8][..], &le64(1), &le32(message.len() as u32), message].concat();
    raw_frame(&payload)
}

/// A `Hello` with the given raw fingerprint entries, in the given order.
fn hello_with_entries(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut payload = [
        &[1u8][..],
        &le32(PROTOCOL_VERSION),
        &le32(entries.len() as u32),
    ]
    .concat();
    for (k, v) in entries {
        payload.extend_from_slice(&le32(k.len() as u32));
        payload.extend_from_slice(k.as_bytes());
        payload.extend_from_slice(&le32(v.len() as u32));
        payload.extend_from_slice(v.as_bytes());
    }
    payload.extend_from_slice(&le32(1));
    raw_frame(&payload)
}

fn hello_expected(entries: &[(&str, &str)]) -> Frame {
    Frame::Hello(Hello {
        version: PROTOCOL_VERSION,
        fingerprints: entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        threads: 1,
    })
}

pub fn all() -> Vec<Negative> {
    [
        stream_rejects(),
        length_rejects(),
        tag_rejects(),
        field_rejects(),
        file_enum_rejects(),
        string_rejects(),
        tolerated_input(),
        limit_vectors(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn stream_rejects() -> Vec<Negative> {
    let mut cut = encode(&Frame::Stdout {
        id: 1,
        bytes: b"hello".to_vec(),
    });
    cut.pop();
    vec![
        case(
            "truncated_frame",
            "The stream ends one byte before the end of the body that `len` promises.",
        )
        .rejects("end_of_stream_in_frame", cut),
        case(
            "truncated_length_prefix",
            "The stream ends after two of the four `len` bytes.",
        )
        .rejects("end_of_stream_in_frame", vec![0x0a, 0x00]),
    ]
}

fn length_rejects() -> Vec<Negative> {
    let over = ((LIMIT + 1) as u32).to_le_bytes().to_vec();
    vec![
        case("length_over_limit", "`len` is 67108865, one above the limit. The receiver rejects at the length, before any body byte.").rejects("length_out_of_range", over),
        case("length_max_u32", "`len` is 4294967295. A receiver that allocated the body first would fail on memory.").rejects("length_out_of_range", vec![0xff; 4]),
        case("length_zero", "`len` is 0, so the frame has no tag.").rejects("length_out_of_range", vec![0; 4]),
    ]
}

fn tag_rejects() -> Vec<Negative> {
    vec![
        case("unknown_frame_tag", "Frame tag 15 is not assigned.").rejects("unknown_frame_tag", raw_frame(&[&[15u8][..], &[0; 8]].concat())),
        case("unknown_frame_tag_zero", "Frame tag 0 is not in use.").rejects("unknown_frame_tag", raw_frame(&[&[0u8][..], &[0; 8]].concat())),
        case("unknown_file_tag", "File frame tag 21 is not assigned. The request id is present, so the tag is the only fault.").rejects("unknown_file_tag", raw_frame(&[&[11u8, 21][..], &le64(1)].concat())),
        case("file_frame_without_file_tag", "A `File` frame whose `len` is 1: the tag is there and the file tag is not.").rejects("truncated_field", raw_frame(&[11])),
    ]
}

fn field_rejects() -> Vec<Negative> {
    vec![
        case("list_count_larger_than_body", "`Spawn.argv` claims 4294967295 items and the body ends there. A receiver must not size memory from the count.").rejects("truncated_field", raw_frame(&[&[2u8][..], &le64(0), &le32(u32::MAX)].concat())),
        case("map_count_larger_than_body", "`Hello.fingerprints` claims 1000 entries and the body holds none.").rejects("truncated_field", raw_frame(&[&[1u8][..], &le32(PROTOCOL_VERSION), &le32(1000)].concat())),
        case("bytes_length_past_body", "`Stdout.bytes` claims 5 bytes and 4 follow.").rejects("truncated_field", raw_frame(&[&[4u8][..], &le64(1), &le32(5), b"abcd"].concat())),
        case("trailing_bytes", "A `Probe` frame with one byte after its last field.").rejects("trailing_bytes", raw_frame(&[&[14u8][..], &le32(10), &[0]].concat())),
        case("unknown_place", "`Placement.place` is 2. Only 0 and 1 are assigned.").rejects("unknown_enum_code", raw_frame(&[&[10u8][..], &le64(1), &[2], &le32(0), &le32(0)].concat())),
        case("unknown_exit_kind", "`Exit.status` kind is 2. Only 0 and 1 are assigned.").rejects("unknown_enum_code", raw_frame(&[&[6u8][..], &le64(1), &[2], &le32(0)].concat())),
        case("trailing_bytes_in_file_frame", "A `Roots` file frame with one byte after its last field. The check holds inside a `File` frame too.").rejects("trailing_bytes", raw_frame(&[&[11u8, 9][..], &le64(8), &[0]].concat())),
    ]
}

/// A file frame body: the `File` tag, the file tag, then the fields.
fn file_frame(file_tag: u8, fields: &[&[u8]]) -> Vec<u8> {
    raw_frame(&[&[11u8, file_tag][..], &fields.concat()].concat())
}

/// The file-frame enumerations that `field_rejects` leaves out, each with
/// one code that the table does not list and no other fault.
fn file_enum_rejects() -> Vec<Negative> {
    let attr_of_kind_2 = [&[2u8][..], &le32(0o644), &le32(1), &[0; 32]].concat();
    let unlisted = "unknown_enum_code";
    vec![
        case("unknown_file_kind", "`Attr.kind` is 2 inside a `Content` frame. Only 0 and 1 are assigned.").rejects(unlisted, file_frame(4, &[&le64(1), &attr_of_kind_2, &[0]])),
        case("unknown_lease", "`Listing.lease` is 3. Only 0, 1 and 2 are assigned.").rejects(unlisted, file_frame(3, &[&le64(1), &[3], &le32(0)])),
        case("unknown_invalidation_state", "`Invalidate.now` is 3. Only 0, 1 and 2 are assigned.").rejects(unlisted, file_frame(7, &[&le32(0), &le32(0), &[3]])),
        case("unknown_time_code", "`SetAttr.atime` has code 3. Only 0, 1 and 2 are assigned. The `u64` after it is present, so the code is the only fault.").rejects(unlisted, file_frame(15, &[&le64(1), &le32(0), &[0], &le32(0), &[3], &le64(0), &[0], &le64(0)])),
    ]
}

fn string_rejects() -> Vec<Negative> {
    let cases: [(&'static str, &'static str, &[u8]); 4] = [
        (
            "not_utf8_invalid_byte",
            "The message bytes `ff fe` are not UTF-8.",
            &[0xff, 0xfe],
        ),
        (
            "not_utf8_surrogate",
            "The message is the three bytes `ed a0 80`, which encode the surrogate U+D800. RFC 3629 forbids it.",
            &[0xed, 0xa0, 0x80],
        ),
        (
            "not_utf8_overlong",
            "The message is `c0 af`, an overlong form of `/`. RFC 3629 forbids it.",
            &[0xc0, 0xaf],
        ),
        (
            "not_utf8_cut_sequence",
            "The message is `e2 82`, the start of a three-byte sequence with its last byte missing.",
            &[0xe2, 0x82],
        ),
    ];
    cases
        .into_iter()
        .map(|(name, why, message)| {
            case(name, why).rejects("not_utf8", error_with_message(message))
        })
        .collect()
}

fn tolerated_input() -> Vec<Negative> {
    let mut tolerated = bool_vectors();
    tolerated.extend(set_attr_vectors());
    tolerated.extend(map_vectors());
    tolerated
}

fn bool_vectors() -> Vec<Negative> {
    let roots = FileFrame::RootList {
        req: 19,
        roots: vec![Root {
            path: b"/w".to_vec(),
            writable: true,
        }],
    };
    let mut roots_bytes = encode(&Frame::File(roots.clone()));
    *roots_bytes.last_mut().expect("a frame is never empty") = 2;
    let rename = FileFrame::Rename {
        req: 11,
        from: b"/a".to_vec(),
        to: b"/b".to_vec(),
        noreplace: true,
    };
    let mut rename_bytes = encode(&Frame::File(rename.clone()));
    *rename_bytes.last_mut().expect("a frame is never empty") = 0x80;
    vec![
        case("bool_of_2", "A `bool` byte of 2 is true. A receiver reads any non-zero value as true, so this is not a stream error.").accepts(roots_bytes, Frame::File(roots)),
        case("bool_of_128", "A `bool` byte of 0x80 is true.").accepts(rename_bytes, Frame::File(rename)),
    ]
}

fn set_attr_vectors() -> Vec<Negative> {
    let set_attr = |mode, atime, mtime| {
        Frame::File(FileFrame::SetAttr {
            req: 14,
            path: b"/a".to_vec(),
            mode,
            atime,
            mtime,
        })
    };
    // Tail of the body: mode u32, atime (u8 + u64), mtime (u8 + u64) = 4 + 9 + 9.
    let tail = |bytes: &Vec<u8>| bytes.len() - 22;
    let mut mode_set = encode(&set_attr(None, SetTime::Keep, SetTime::Keep));
    let at = tail(&mode_set);
    mode_set[at..at + 4].copy_from_slice(&le32(0o644));
    let mut time_set = encode(&set_attr(None, SetTime::Keep, SetTime::Now));
    let at = tail(&time_set);
    time_set[at + 5..at + 13].copy_from_slice(&le64(77));
    time_set[at + 14..at + 22].copy_from_slice(&le64(88));
    let mut has_mode_2 = encode(&set_attr(Some(0o644), SetTime::Keep, SetTime::Keep));
    let at = tail(&has_mode_2) - 1;
    has_mode_2[at] = 2;
    vec![
        case("has_mode_of_2", "`has_mode` is 2. A receiver reads any non-zero `bool` as true, so this is a mode change to 0o644, not a stream error.").accepts(has_mode_2, set_attr(Some(0o644), SetTime::Keep, SetTime::Keep)),
        case("set_attr_mode_without_has_mode", "`has_mode` is 0 and `mode` is 0o644. The receiver ignores `mode` and reads no mode change. A sender writes 0.").accepts(mode_set, set_attr(None, SetTime::Keep, SetTime::Keep)),
        case("set_attr_value_with_keep_or_now", "`atime` is `Keep` with value 77 and `mtime` is `Now` with value 88. The receiver ignores both values. A sender writes 0.").accepts(time_set, set_attr(None, SetTime::Keep, SetTime::Now)),
    ]
}

fn map_vectors() -> Vec<Negative> {
    let unsorted = [("b", "2"), ("a", "1")];
    let duplicate = [("a", "1"), ("a", "2")];
    vec![
        case("map_unsorted_keys", "The keys arrive as `b`, `a`. The receiver accepts any order.").accepts(hello_with_entries(&unsorted), hello_expected(&unsorted)),
        case("map_duplicate_key", "The key `a` appears twice. The reference receiver keeps the last value, so the map is `a` to `2`. A sender MUST NOT write this.").accepts(hello_with_entries(&duplicate), hello_expected(&duplicate)),
    ]
}

/// A `Stdout` frame of `len` bytes after the length prefix, as segments.
fn stdout_of_len(len: usize) -> Vec<Segment> {
    // len = tag (1) + id (8) + bytes length (4) + payload.
    let payload = len - 13;
    let head = [
        &le32(len as u32)[..],
        &[4u8],
        &le64(1),
        &le32(payload as u32),
    ]
    .concat();
    vec![
        Segment::Hex(head),
        Segment::Repeat {
            byte: 0,
            count: payload,
        },
    ]
}

/// The two frames at the limit. They are too large to commit as hex.
fn limit_vectors() -> Vec<Negative> {
    let payload = LIMIT - 13;
    let at_limit = Negative {
        name: "frame_at_limit",
        why: "A `Stdout` frame whose `len` is exactly 67108864. The receiver reads all of it.",
        segments: stdout_of_len(LIMIT),
        expect: Expect::Accept {
            frame: Frame::Stdout {
                id: 1,
                bytes: vec![0; payload],
            },
            variant: Variant {
                frame: "Stdout",
                file: None,
            },
            fields: json!({
                "id": 1,
                "bytes": { "repeat": { "byte": "00", "count": payload } },
            }),
        },
    };
    let over_limit = Negative {
        name: "frame_over_limit",
        why: "A `Stdout` frame whose `len` is 67108865, with its whole body present. The receiver rejects at the length and does not read the body.",
        segments: stdout_of_len(LIMIT + 1),
        expect: Expect::Reject("length_out_of_range"),
    };
    vec![at_limit, over_limit]
}

/// The error kind and message start a Rust receiver gives for each reason.
pub fn rust_error_for(reason: &str) -> (io::ErrorKind, &'static str) {
    match reason {
        "end_of_stream_in_frame" => (io::ErrorKind::UnexpectedEof, ""),
        "length_out_of_range" => (io::ErrorKind::InvalidData, "frame length "),
        "unknown_frame_tag" => (io::ErrorKind::InvalidData, "unknown frame tag "),
        "unknown_file_tag" => (io::ErrorKind::InvalidData, "unknown file frame tag "),
        "truncated_field" => (io::ErrorKind::InvalidData, "frame body truncated"),
        "trailing_bytes" => (io::ErrorKind::InvalidData, "trailing bytes after frame"),
        "not_utf8" => (io::ErrorKind::InvalidData, "string is not UTF-8"),
        "unknown_enum_code" => (io::ErrorKind::InvalidData, "unknown "),
        other => panic!("no reason named {other}"),
    }
}
