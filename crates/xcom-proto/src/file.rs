//! File frames: the requests a worker's file daemon sends home, home's
//! replies, and home's invalidations. They travel inside `Frame::File` on the
//! same ordered stream as spawn and output frames.

use std::io;

use crate::frame::{Decoder, Encoder, ProcId};

pub type ReqId = u64;

/// Content chunk size on the wire.
pub const CHUNK: usize = 256 * 1024;

/// What home's own stat says about a file. Content cached under one
/// validator is served only while home reports the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Validator {
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

/// Attributes of one entry. `mode` holds permission bits only: home masks
/// setuid, setgid and sticky (rule 7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub kind: Kind,
    pub mode: u32,
    pub nlink: u32,
    pub validator: Validator,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub attr: Attr,
}

/// What a listing promises. `Watched`: home sends `Invalidate` for every
/// later change. `Static`: the directory never changes. `None`: ask again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lease {
    None,
    Watched,
    Static,
}

/// A directory's entries and what home promises about them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub lease: Lease,
    pub entries: Vec<Entry>,
}

/// What an `Invalidate` knows about the name now, from home's stat taken
/// after the change. `Unknown`: ask again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    Unknown,
    Gone,
    Is(Attr),
}

/// A time a worker sets on a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetTime {
    Keep,
    Now,
    At(i64),
}

/// An export root as the worker sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    pub path: Vec<u8>,
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileFrame {
    /// Worker to home: list the directory at this absolute path.
    Dir { req: ReqId, path: Vec<u8> },
    /// Worker to home: send the whole content of the file at this path.
    Get { req: ReqId, path: Vec<u8> },
    /// Worker to home: the attributes of one name. Replies `Attrs` or `Failed`.
    Stat { req: ReqId, path: Vec<u8> },
    /// Worker to home: the export roots. Replies `RootList`.
    Roots { req: ReqId },
    /// Worker to home: create a regular file. Replies `Attrs`. `writer`
    /// is the placed process that asked, for home's journal (rule 6).
    Create {
        req: ReqId,
        path: Vec<u8>,
        mode: u32,
        exclusive: bool,
        writer: Option<ProcId>,
    },
    /// Worker to home: replies `Attrs`, with a lease on the new directory.
    Mkdir {
        req: ReqId,
        path: Vec<u8>,
        mode: u32,
        writer: Option<ProcId>,
    },
    /// Worker to home: replies `Attrs` of the moved entry at `to`.
    Rename {
        req: ReqId,
        from: Vec<u8>,
        to: Vec<u8>,
        noreplace: bool,
    },
    /// Worker to home: replies `Done`.
    Unlink { req: ReqId, path: Vec<u8> },
    /// Worker to home: replies `Done`.
    Rmdir { req: ReqId, path: Vec<u8> },
    /// Worker to home: change mode or times. Replies `Attrs`.
    SetAttr {
        req: ReqId,
        path: Vec<u8>,
        mode: Option<u32>,
        atime: SetTime,
        mtime: SetTime,
    },
    /// Worker to home: the content of a closed file, `len` bytes in `Chunk`
    /// frames with the same `req`. No reply unless it fails (`PutFailed`).
    Put {
        req: ReqId,
        path: Vec<u8>,
        mode: u32,
        len: u64,
        writer: Option<ProcId>,
    },
    /// Home to worker: the reply to `Dir`.
    Listing { req: ReqId, listing: Listing },
    /// Home to worker: the first reply to `Get`. `attr.validator.size`
    /// bytes follow in `Chunk` frames. `racy` marks content whose ctime is
    /// too recent for the validator to tell a later write apart.
    Content { req: ReqId, attr: Attr, racy: bool },
    /// Content bytes: home to worker after `Content`, worker to home after `Put`.
    Chunk { req: ReqId, bytes: Vec<u8> },
    /// Home to worker: the request failed with this errno. After a
    /// `Content`, it aborts the transfer.
    Failed { req: ReqId, errno: i32 },
    /// Home to worker: the reply to `Stat`, `Create`, `Mkdir`, `Rename` and
    /// `SetAttr`. `lease` is what home promises about a new directory.
    Attrs {
        req: ReqId,
        attr: Attr,
        lease: Lease,
    },
    /// Home to worker: the reply to `Unlink` and `Rmdir`.
    Done { req: ReqId },
    /// Home to worker: the reply to `Roots`.
    RootList { req: ReqId, roots: Vec<Root> },
    /// Home to worker: `name` in `dir` changed and is `now`. An empty name
    /// means the directory itself, and every entry in it.
    Invalidate {
        dir: Vec<u8>,
        name: Vec<u8>,
        now: Now,
    },
    /// Home to worker: home could not apply a put. The session is lost (rule 6).
    PutFailed { path: Vec<u8>, errno: i32 },
}

impl FileFrame {
    /// The request a reply belongs to; `None` for requests and notices.
    /// `Chunk` counts as a reply: a worker receives only content chunks.
    pub fn reply_to(&self) -> Option<ReqId> {
        match self {
            FileFrame::Listing { req, .. }
            | FileFrame::Content { req, .. }
            | FileFrame::Chunk { req, .. }
            | FileFrame::Failed { req, .. }
            | FileFrame::Attrs { req, .. }
            | FileFrame::Done { req }
            | FileFrame::RootList { req, .. } => Some(*req),
            _ => None,
        }
    }
}

mod tag {
    pub const DIR: u8 = 1;
    pub const GET: u8 = 2;
    pub const LISTING: u8 = 3;
    pub const CONTENT: u8 = 4;
    pub const CHUNK: u8 = 5;
    pub const FAILED: u8 = 6;
    pub const INVALIDATE: u8 = 7;
    pub const STAT: u8 = 8;
    pub const ROOTS: u8 = 9;
    pub const CREATE: u8 = 10;
    pub const MKDIR: u8 = 11;
    pub const RENAME: u8 = 12;
    pub const UNLINK: u8 = 13;
    pub const RMDIR: u8 = 14;
    pub const SETATTR: u8 = 15;
    pub const PUT: u8 = 16;
    pub const ATTRS: u8 = 17;
    pub const DONE: u8 = 18;
    pub const ROOT_LIST: u8 = 19;
    pub const PUT_FAILED: u8 = 20;
}

pub(crate) fn encode(enc: &mut Encoder, frame: &FileFrame) {
    if !encode_simple(enc, frame) && !encode_change(enc, frame) {
        encode_reply(enc, frame);
    }
}

/// Requests and replies that are a tag, a request id and maybe one byte
/// string. Returns false for any other frame.
fn encode_simple(enc: &mut Encoder, frame: &FileFrame) -> bool {
    match frame {
        FileFrame::Dir { req, path } => enc.tag_req_bytes(tag::DIR, (*req, path)),
        FileFrame::Get { req, path } => enc.tag_req_bytes(tag::GET, (*req, path)),
        FileFrame::Stat { req, path } => enc.tag_req_bytes(tag::STAT, (*req, path)),
        FileFrame::Unlink { req, path } => enc.tag_req_bytes(tag::UNLINK, (*req, path)),
        FileFrame::Rmdir { req, path } => enc.tag_req_bytes(tag::RMDIR, (*req, path)),
        FileFrame::Chunk { req, bytes } => enc.tag_req_bytes(tag::CHUNK, (*req, bytes)),
        FileFrame::Roots { req } => enc.tag_req(tag::ROOTS, *req),
        FileFrame::Done { req } => enc.tag_req(tag::DONE, *req),
        _ => return false,
    }
    true
}

/// Requests that change home's tree. Returns false for any other frame.
fn encode_change(enc: &mut Encoder, frame: &FileFrame) -> bool {
    match frame {
        FileFrame::Create {
            req,
            path,
            mode,
            exclusive,
            writer,
        } => {
            enc.tag_req_bytes(tag::CREATE, (*req, path));
            enc.u32(*mode);
            enc.u8(u8::from(*exclusive));
            enc.writer(*writer);
        }
        FileFrame::Mkdir {
            req,
            path,
            mode,
            writer,
        } => {
            enc.tag_req_bytes(tag::MKDIR, (*req, path));
            enc.u32(*mode);
            enc.writer(*writer);
        }
        FileFrame::Rename {
            req,
            from,
            to,
            noreplace,
        } => {
            enc.tag_req_bytes(tag::RENAME, (*req, from));
            enc.bytes(to);
            enc.u8(u8::from(*noreplace));
        }
        FileFrame::SetAttr {
            req,
            path,
            mode,
            atime,
            mtime,
        } => {
            enc.tag_req_bytes(tag::SETATTR, (*req, path));
            enc.u8(u8::from(mode.is_some()));
            enc.u32(mode.unwrap_or(0));
            encode_time(enc, atime);
            encode_time(enc, mtime);
        }
        FileFrame::Put {
            req,
            path,
            mode,
            len,
            writer,
        } => {
            enc.tag_req_bytes(tag::PUT, (*req, path));
            enc.u32(*mode);
            enc.u64(*len);
            enc.writer(*writer);
        }
        _ => return false,
    }
    true
}

fn encode_reply(enc: &mut Encoder, frame: &FileFrame) {
    match frame {
        FileFrame::Listing { req, listing } => {
            enc.tag_req(tag::LISTING, *req);
            enc.u8(lease_code(listing.lease));
            enc.u32(listing.entries.len() as u32);
            for entry in &listing.entries {
                enc.bytes(&entry.name);
                encode_attr(enc, &entry.attr);
            }
        }
        FileFrame::Content { req, attr, racy } => {
            enc.tag_req(tag::CONTENT, *req);
            encode_attr(enc, attr);
            enc.u8(u8::from(*racy));
        }
        FileFrame::Failed { req, errno } => {
            enc.tag_req(tag::FAILED, *req);
            enc.i32(*errno);
        }
        FileFrame::Attrs { req, attr, lease } => {
            enc.tag_req(tag::ATTRS, *req);
            encode_attr(enc, attr);
            enc.u8(lease_code(*lease));
        }
        FileFrame::RootList { req, roots } => encode_roots(enc, (*req, roots)),
        other => encode_notice(enc, other),
    }
}

fn encode_notice(enc: &mut Encoder, frame: &FileFrame) {
    match frame {
        FileFrame::Invalidate { dir, name, now } => {
            enc.u8(tag::INVALIDATE);
            enc.bytes(dir);
            enc.bytes(name);
            encode_now(enc, now);
        }
        FileFrame::PutFailed { path, errno } => {
            enc.u8(tag::PUT_FAILED);
            enc.bytes(path);
            enc.i32(*errno);
        }
        other => unreachable!("every file frame has an encoder: {other:?}"),
    }
}

fn encode_roots(enc: &mut Encoder, (req, roots): (ReqId, &[Root])) {
    enc.tag_req(tag::ROOT_LIST, req);
    enc.u32(roots.len() as u32);
    for root in roots {
        enc.bytes(&root.path);
        enc.u8(u8::from(root.writable));
    }
}

impl Encoder {
    fn tag_req(&mut self, tag: u8, req: ReqId) {
        self.u8(tag);
        self.u64(req);
    }

    fn tag_req_bytes(&mut self, tag: u8, (req, bytes): (ReqId, &[u8])) {
        self.tag_req(tag, req);
        self.bytes(bytes);
    }

    /// Process ids start at 1, so 0 is an unknown writer.
    fn writer(&mut self, writer: Option<ProcId>) {
        self.u64(writer.unwrap_or(0));
    }
}

impl Decoder<'_> {
    fn writer(&mut self) -> io::Result<Option<ProcId>> {
        Ok(Some(self.u64()?).filter(|id| *id != 0))
    }
}

fn encode_attr(enc: &mut Encoder, attr: &Attr) {
    enc.u8(match attr.kind {
        Kind::File => 0,
        Kind::Dir => 1,
    });
    enc.u32(attr.mode);
    enc.u32(attr.nlink);
    let v = &attr.validator;
    enc.u64(v.ino);
    enc.u64(v.size);
    enc.u64(v.mtime_ns as u64);
    enc.u64(v.ctime_ns as u64);
}

fn encode_now(enc: &mut Encoder, now: &Now) {
    match now {
        Now::Unknown => enc.u8(0),
        Now::Gone => enc.u8(1),
        Now::Is(attr) => {
            enc.u8(2);
            encode_attr(enc, attr);
        }
    }
}

fn encode_time(enc: &mut Encoder, time: &SetTime) {
    let (code, ns) = match time {
        SetTime::Keep => (0, 0),
        SetTime::Now => (1, 0),
        SetTime::At(ns) => (2, *ns),
    };
    enc.u8(code);
    enc.u64(ns as u64);
}

fn lease_code(lease: Lease) -> u8 {
    match lease {
        Lease::None => 0,
        Lease::Watched => 1,
        Lease::Static => 2,
    }
}

/// The tag and request id every request and reply starts with.
#[derive(Clone, Copy)]
struct Head {
    tag: u8,
    req: ReqId,
}

pub(crate) fn decode(dec: &mut Decoder) -> io::Result<FileFrame> {
    let frame = match dec.u8()? {
        tag::INVALIDATE => FileFrame::Invalidate {
            dir: dec.bytes()?,
            name: dec.bytes()?,
            now: decode_now(dec)?,
        },
        tag::PUT_FAILED => FileFrame::PutFailed {
            path: dec.bytes()?,
            errno: dec.i32()?,
        },
        tag => {
            let head = Head {
                tag,
                req: dec.u64()?,
            };
            match decode_simple(head, dec)? {
                Some(frame) => frame,
                None => decode_change(head, dec)?,
            }
        }
    };
    Ok(frame)
}

/// Frames that `encode_simple` writes; `None` for any other tag.
fn decode_simple(Head { tag, req }: Head, dec: &mut Decoder) -> io::Result<Option<FileFrame>> {
    let frame = match tag {
        tag::DIR => FileFrame::Dir {
            req,
            path: dec.bytes()?,
        },
        tag::GET => FileFrame::Get {
            req,
            path: dec.bytes()?,
        },
        tag::STAT => FileFrame::Stat {
            req,
            path: dec.bytes()?,
        },
        tag::UNLINK => FileFrame::Unlink {
            req,
            path: dec.bytes()?,
        },
        tag::RMDIR => FileFrame::Rmdir {
            req,
            path: dec.bytes()?,
        },
        tag::CHUNK => FileFrame::Chunk {
            req,
            bytes: dec.bytes()?,
        },
        tag::ROOTS => FileFrame::Roots { req },
        tag::DONE => FileFrame::Done { req },
        _ => return Ok(None),
    };
    Ok(Some(frame))
}

fn decode_change(head: Head, dec: &mut Decoder) -> io::Result<FileFrame> {
    let req = head.req;
    let frame = match head.tag {
        tag::CREATE => FileFrame::Create {
            req,
            path: dec.bytes()?,
            mode: dec.u32()?,
            exclusive: dec.u8()? != 0,
            writer: dec.writer()?,
        },
        tag::MKDIR => FileFrame::Mkdir {
            req,
            path: dec.bytes()?,
            mode: dec.u32()?,
            writer: dec.writer()?,
        },
        tag::RENAME => FileFrame::Rename {
            req,
            from: dec.bytes()?,
            to: dec.bytes()?,
            noreplace: dec.u8()? != 0,
        },
        tag::SETATTR => decode_set_attr(req, dec)?,
        tag::PUT => FileFrame::Put {
            req,
            path: dec.bytes()?,
            mode: dec.u32()?,
            len: dec.u64()?,
            writer: dec.writer()?,
        },
        _ => decode_reply(head, dec)?,
    };
    Ok(frame)
}

fn decode_set_attr(req: ReqId, dec: &mut Decoder) -> io::Result<FileFrame> {
    let path = dec.bytes()?;
    let has_mode = dec.u8()? != 0;
    let mode = dec.u32()?;
    Ok(FileFrame::SetAttr {
        req,
        path,
        mode: has_mode.then_some(mode),
        atime: decode_time(dec)?,
        mtime: decode_time(dec)?,
    })
}

fn decode_reply(Head { tag, req }: Head, dec: &mut Decoder) -> io::Result<FileFrame> {
    let frame = match tag {
        tag::LISTING => FileFrame::Listing {
            req,
            listing: Listing {
                lease: decode_lease(dec)?,
                entries: decode_entries(dec)?,
            },
        },
        tag::CONTENT => FileFrame::Content {
            req,
            attr: decode_attr(dec)?,
            racy: dec.u8()? != 0,
        },
        tag::FAILED => FileFrame::Failed {
            req,
            errno: dec.i32()?,
        },
        tag::ATTRS => FileFrame::Attrs {
            req,
            attr: decode_attr(dec)?,
            lease: decode_lease(dec)?,
        },
        tag::ROOT_LIST => FileFrame::RootList {
            req,
            roots: decode_roots(dec)?,
        },
        other => return Err(invalid(format!("unknown file frame tag {other}"))),
    };
    Ok(frame)
}

fn decode_entries(dec: &mut Decoder) -> io::Result<Vec<Entry>> {
    let n = dec.u32()?;
    (0..n)
        .map(|_| {
            Ok(Entry {
                name: dec.bytes()?,
                attr: decode_attr(dec)?,
            })
        })
        .collect()
}

fn decode_roots(dec: &mut Decoder) -> io::Result<Vec<Root>> {
    let n = dec.u32()?;
    (0..n)
        .map(|_| {
            Ok(Root {
                path: dec.bytes()?,
                writable: dec.u8()? != 0,
            })
        })
        .collect()
}

fn decode_attr(dec: &mut Decoder) -> io::Result<Attr> {
    let kind = match dec.u8()? {
        0 => Kind::File,
        1 => Kind::Dir,
        k => return Err(invalid(format!("unknown file kind {k}"))),
    };
    Ok(Attr {
        kind,
        mode: dec.u32()?,
        nlink: dec.u32()?,
        validator: Validator {
            ino: dec.u64()?,
            size: dec.u64()?,
            mtime_ns: dec.u64()? as i64,
            ctime_ns: dec.u64()? as i64,
        },
    })
}

fn decode_now(dec: &mut Decoder) -> io::Result<Now> {
    match dec.u8()? {
        0 => Ok(Now::Unknown),
        1 => Ok(Now::Gone),
        2 => Ok(Now::Is(decode_attr(dec)?)),
        n => Err(invalid(format!("unknown invalidation state {n}"))),
    }
}

fn decode_time(dec: &mut Decoder) -> io::Result<SetTime> {
    let code = dec.u8()?;
    let ns = dec.u64()? as i64;
    match code {
        0 => Ok(SetTime::Keep),
        1 => Ok(SetTime::Now),
        2 => Ok(SetTime::At(ns)),
        t => Err(invalid(format!("unknown time code {t}"))),
    }
}

fn decode_lease(dec: &mut Decoder) -> io::Result<Lease> {
    match dec.u8()? {
        0 => Ok(Lease::None),
        1 => Ok(Lease::Watched),
        2 => Ok(Lease::Static),
        l => Err(invalid(format!("unknown lease {l}"))),
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{read_frame, write_frame, Frame};

    pub(crate) fn file_attr(size: u64) -> Attr {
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

    fn listing() -> FileFrame {
        let listing = Listing {
            lease: Lease::Watched,
            entries: vec![
                Entry {
                    name: b"a.rs".to_vec(),
                    attr: file_attr(10),
                },
                Entry {
                    name: b"src".to_vec(),
                    attr: Attr {
                        kind: Kind::Dir,
                        ..file_attr(4096)
                    },
                },
            ],
        };
        FileFrame::Listing { req: 3, listing }
    }

    fn path(p: &str) -> Vec<u8> {
        p.as_bytes().to_vec()
    }

    fn read_frames() -> Vec<FileFrame> {
        vec![
            FileFrame::Dir {
                req: 1,
                path: path("/home/u/p"),
            },
            FileFrame::Get {
                req: 2,
                path: vec![b'/', 0xff, 0x80],
            },
            listing(),
            FileFrame::Listing {
                req: 4,
                listing: Listing {
                    lease: Lease::Static,
                    entries: vec![],
                },
            },
            FileFrame::Content {
                req: 5,
                attr: file_attr(3),
                racy: true,
            },
            FileFrame::Chunk {
                req: 5,
                bytes: b"abc".to_vec(),
            },
            FileFrame::Failed {
                req: 6,
                errno: libc::ENOENT,
            },
            FileFrame::Invalidate {
                dir: path("/home/u/p"),
                name: vec![],
                now: Now::Unknown,
            },
            FileFrame::Invalidate {
                dir: path("/home/u/p"),
                name: path("a"),
                now: Now::Is(file_attr(9)),
            },
            FileFrame::Invalidate {
                dir: path("/home/u/p"),
                name: path("b"),
                now: Now::Gone,
            },
        ]
    }

    fn write_frames() -> Vec<FileFrame> {
        let set_attr = |req, mode, atime, mtime| FileFrame::SetAttr {
            req,
            path: path("/p/a"),
            mode,
            atime,
            mtime,
        };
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
            FileFrame::PutFailed {
                path: path("/p/out"),
                errno: libc::ENOSPC,
            },
        ]
    }

    #[test]
    fn every_file_frame_round_trips_inside_a_frame() {
        for file in read_frames().into_iter().chain(write_frames()) {
            let mut stream = Vec::new();
            write_frame(&mut stream, &Frame::File(file.clone())).unwrap();
            let got = read_frame(&mut stream.as_slice()).unwrap();
            assert_eq!(got, Some(Frame::File(file)));
        }
    }

    #[test]
    fn replies_name_their_request() {
        let frames = read_frames().into_iter().chain(write_frames());
        let replies: Vec<_> = frames.filter_map(|f| f.reply_to()).collect();
        assert_eq!(replies, [3, 4, 5, 5, 6, 17, 18, 19]);
    }
}
