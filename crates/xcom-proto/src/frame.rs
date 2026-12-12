//! Framed messages over any byte stream, multiplexed by a process id.
//!
//! Wire format: `len: u32 LE | tag: u8 | body`, where `len` counts the tag
//! and the body. Body fields are little-endian integers, and byte strings
//! as `u32 length | raw bytes`. Output stays raw bytes, never text.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

pub const PROTOCOL_VERSION: u32 = 5;

/// A frame larger than this is a corrupt stream, not a real message.
const MAX_FRAME_LEN: u32 = 64 << 20;

pub type ProcId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    Code(i32),
    Signal(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Home,
    Remote,
}

/// The agent's first frame: what it is and how much it can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub version: u32,
    /// Tool name to version text, e.g. `rustc` to the output of `rustc -vV`.
    pub fingerprints: BTreeMap<String, String>,
    /// The box's threads, which are its slots.
    pub threads: u32,
}

/// A process to start. Paths and arguments are raw bytes, as the OS has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn {
    pub id: ProcId,
    pub argv: Vec<Vec<u8>>,
    pub cwd: Vec<u8>,
    pub env: Vec<(Vec<u8>, Vec<u8>)>,
    /// The stub's niceness at home; the worker runs the process at it
    /// (rule 5), so the services can stay at 0.
    pub nice: i32,
}

/// How a placed process's time on the worker went, on the worker's clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunTimes {
    /// From the exec to the process's exit.
    pub run_us: u64,
    /// From the exit to the exit frame leaving: the last puts and output.
    pub flush_us: u64,
}

/// What serving one placed process's files cost, as the worker counted it.
/// Times are microseconds of waiting, summed over the process's threads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct FileStats {
    /// Bytes of the process's files put home, and the time the puts took.
    pub put_bytes: u64,
    pub put_us: u64,
    /// Requests that went home for the process, and the wait for replies.
    pub home_requests: u64,
    pub home_wait_us: u64,
    /// Of those, content fetches the cache could not serve (cold misses).
    pub cold_misses: u64,
    pub cold_miss_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Hello(Hello),
    Spawn(Spawn),
    /// The program was exec'd. `queued_us` is the wait for a jobserver token;
    /// `start_us` runs from the token to the exec, both on the worker's clock.
    Started {
        id: ProcId,
        queued_us: u64,
        start_us: u64,
    },
    Stdout {
        id: ProcId,
        bytes: Vec<u8>,
    },
    Stderr {
        id: ProcId,
        bytes: Vec<u8>,
    },
    Exit {
        id: ProcId,
        status: ExitStatus,
    },
    Signal {
        id: ProcId,
        signo: i32,
    },
    /// The agent is alive. `capacity_milli` is its capacity O in thousandths
    /// of a thread and `running` the processes it runs now (rule 5);
    /// `speed_milli` is the speed score of one thread, in thousandths of
    /// millions of spin iterations per CPU second. Zero speed means the
    /// agent has not probed yet.
    Heartbeat {
        capacity_milli: u32,
        running: u32,
        speed_milli: u32,
    },
    /// Broker to agent: run a probe now at niceness `nice` and report it.
    Probe {
        nice: i32,
    },
    Error {
        id: ProcId,
        message: String,
    },
    /// Broker to stub only: where the requested process runs.
    Placement {
        id: ProcId,
        place: Place,
        reason: String,
        /// For a process at home: the `MAKEFLAGS` of home's own jobserver,
        /// which the stub sets before it execs. Empty for a remote one.
        jobserver: String,
    },
    /// File requests, replies and invalidations (`crate::file`).
    File(crate::file::FileFrame),
    /// Broker to stub only: the worker was lost, so run the process at home
    /// and drop the output cargo already has (design rule 6). `jobserver` is
    /// as in `Placement`: the rerun runs as a home placement does.
    Rerun {
        id: ProcId,
        reason: String,
        jobserver: String,
    },
    /// Worker to broker, just before a placed process's exit or error.
    Stats {
        id: ProcId,
        stats: FileStats,
        times: RunTimes,
    },
}

mod tag {
    pub const HELLO: u8 = 1;
    pub const SPAWN: u8 = 2;
    pub const STARTED: u8 = 3;
    pub const STDOUT: u8 = 4;
    pub const STDERR: u8 = 5;
    pub const EXIT: u8 = 6;
    pub const SIGNAL: u8 = 7;
    pub const HEARTBEAT: u8 = 8;
    pub const ERROR: u8 = 9;
    pub const PLACEMENT: u8 = 10;
    pub const FILE: u8 = 11;
    pub const RERUN: u8 = 12;
    pub const STATS: u8 = 13;
    pub const PROBE: u8 = 14;
}

/// Writes one frame with a single `write_all`, so a caller that holds a
/// lock around the writer never interleaves two frames.
pub fn write_frame(w: &mut impl Write, frame: &Frame) -> io::Result<()> {
    w.write_all(&encode(frame))?;
    w.flush()
}

/// Reads one frame. `Ok(None)` is a clean end of stream at a frame boundary;
/// an end of stream inside a frame is `UnexpectedEof`.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut len_buf = [0u8; 4];
    if !read_exact_or_eof(r, &mut len_buf)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(len_buf);
    if len == 0 || len > MAX_FRAME_LEN {
        return Err(invalid(format!("frame length {len} out of range")));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    decode(&body).map(Some)
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

pub fn encode(frame: &Frame) -> Vec<u8> {
    let mut enc = Encoder { buf: vec![0; 4] };
    encode_body(&mut enc, frame);
    let len = (enc.buf.len() - 4) as u32;
    enc.buf[..4].copy_from_slice(&len.to_le_bytes());
    enc.buf
}

fn encode_body(enc: &mut Encoder, frame: &Frame) {
    match frame {
        Frame::Hello(hello) => encode_hello(enc, hello),
        Frame::Spawn(spawn) => encode_spawn(enc, spawn),
        Frame::Started {
            id,
            queued_us,
            start_us,
        } => {
            enc.tag_id(tag::STARTED, *id);
            enc.u64(*queued_us);
            enc.u64(*start_us);
        }
        Frame::Stdout { id, bytes } => {
            enc.tag_id(tag::STDOUT, *id);
            enc.bytes(bytes);
        }
        Frame::Stderr { id, bytes } => {
            enc.tag_id(tag::STDERR, *id);
            enc.bytes(bytes);
        }
        Frame::Exit { id, status } => {
            enc.tag_id(tag::EXIT, *id);
            encode_exit_status(enc, status);
        }
        Frame::Signal { id, signo } => {
            enc.tag_id(tag::SIGNAL, *id);
            enc.i32(*signo);
        }
        Frame::Heartbeat {
            capacity_milli,
            running,
            speed_milli,
        } => {
            enc.u8(tag::HEARTBEAT);
            enc.u32(*capacity_milli);
            enc.u32(*running);
            enc.u32(*speed_milli);
        }
        Frame::Probe { nice } => {
            enc.u8(tag::PROBE);
            enc.i32(*nice);
        }
        Frame::Error { id, message } => {
            enc.tag_id(tag::ERROR, *id);
            enc.bytes(message.as_bytes());
        }
        Frame::Placement {
            id,
            place,
            reason,
            jobserver,
        } => {
            enc.tag_id(tag::PLACEMENT, *id);
            enc.u8(match place {
                Place::Home => 0,
                Place::Remote => 1,
            });
            enc.bytes(reason.as_bytes());
            enc.bytes(jobserver.as_bytes());
        }
        Frame::File(file) => {
            enc.u8(tag::FILE);
            crate::file::encode(enc, file);
        }
        Frame::Rerun {
            id,
            reason,
            jobserver,
        } => {
            enc.tag_id(tag::RERUN, *id);
            enc.bytes(reason.as_bytes());
            enc.bytes(jobserver.as_bytes());
        }
        Frame::Stats { id, stats, times } => {
            enc.tag_id(tag::STATS, *id);
            encode_stats(enc, stats);
            enc.u64(times.run_us);
            enc.u64(times.flush_us);
        }
    }
}

fn encode_stats(enc: &mut Encoder, stats: &FileStats) {
    let fields = [
        stats.put_bytes,
        stats.put_us,
        stats.home_requests,
        stats.home_wait_us,
        stats.cold_misses,
        stats.cold_miss_us,
    ];
    fields.into_iter().for_each(|v| enc.u64(v));
}

fn encode_hello(enc: &mut Encoder, hello: &Hello) {
    enc.u8(tag::HELLO);
    enc.u32(hello.version);
    enc.u32(hello.fingerprints.len() as u32);
    for (k, v) in &hello.fingerprints {
        enc.bytes(k.as_bytes());
        enc.bytes(v.as_bytes());
    }
    enc.u32(hello.threads);
}

fn encode_spawn(enc: &mut Encoder, spawn: &Spawn) {
    enc.tag_id(tag::SPAWN, spawn.id);
    enc.u32(spawn.argv.len() as u32);
    spawn.argv.iter().for_each(|a| enc.bytes(a));
    enc.bytes(&spawn.cwd);
    enc.u32(spawn.env.len() as u32);
    for (k, v) in &spawn.env {
        enc.bytes(k);
        enc.bytes(v);
    }
    enc.i32(spawn.nice);
}

fn encode_exit_status(enc: &mut Encoder, status: &ExitStatus) {
    let (kind, value) = match status {
        ExitStatus::Code(c) => (0u8, *c),
        ExitStatus::Signal(s) => (1u8, *s),
    };
    enc.u8(kind);
    enc.i32(value);
}

pub fn decode(body: &[u8]) -> io::Result<Frame> {
    let mut dec = Decoder { buf: body, pos: 0 };
    let frame = decode_body(&mut dec)?;
    if dec.pos != body.len() {
        return Err(invalid("trailing bytes after frame".into()));
    }
    Ok(frame)
}

fn decode_body(dec: &mut Decoder) -> io::Result<Frame> {
    let frame = match dec.u8()? {
        tag::HELLO => Frame::Hello(Hello {
            version: dec.u32()?,
            fingerprints: dec.string_map()?,
            threads: dec.u32()?,
        }),
        tag::SPAWN => Frame::Spawn(Spawn {
            id: dec.u64()?,
            argv: dec.byte_list()?,
            cwd: dec.bytes()?,
            env: dec.byte_pairs()?,
            nice: dec.i32()?,
        }),
        tag::STARTED => Frame::Started {
            id: dec.u64()?,
            queued_us: dec.u64()?,
            start_us: dec.u64()?,
        },
        tag::STDOUT => Frame::Stdout {
            id: dec.u64()?,
            bytes: dec.bytes()?,
        },
        tag::STDERR => Frame::Stderr {
            id: dec.u64()?,
            bytes: dec.bytes()?,
        },
        tag::EXIT => Frame::Exit {
            id: dec.u64()?,
            status: dec.exit_status()?,
        },
        tag::SIGNAL => Frame::Signal {
            id: dec.u64()?,
            signo: dec.i32()?,
        },
        tag::HEARTBEAT => Frame::Heartbeat {
            capacity_milli: dec.u32()?,
            running: dec.u32()?,
            speed_milli: dec.u32()?,
        },
        tag::PROBE => Frame::Probe { nice: dec.i32()? },
        tag::ERROR => Frame::Error {
            id: dec.u64()?,
            message: dec.string()?,
        },
        tag::PLACEMENT => Frame::Placement {
            id: dec.u64()?,
            place: dec.place()?,
            reason: dec.string()?,
            jobserver: dec.string()?,
        },
        tag::FILE => Frame::File(crate::file::decode(dec)?),
        tag::RERUN => Frame::Rerun {
            id: dec.u64()?,
            reason: dec.string()?,
            jobserver: dec.string()?,
        },
        tag::STATS => Frame::Stats {
            id: dec.u64()?,
            stats: dec.stats()?,
            times: RunTimes {
                run_us: dec.u64()?,
                flush_us: dec.u64()?,
            },
        },
        other => return Err(invalid(format!("unknown frame tag {other}"))),
    };
    Ok(frame)
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub(crate) struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub(crate) fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    pub(crate) fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.buf.extend_from_slice(v);
    }
    fn tag_id(&mut self, tag: u8, id: ProcId) {
        self.u8(tag);
        self.u64(id);
    }
}

pub(crate) struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Decoder<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len());
        let end = end.ok_or_else(|| invalid("frame body truncated".into()))?;
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }
    pub(crate) fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u32(&mut self) -> io::Result<u32> {
        self.array().map(u32::from_le_bytes)
    }
    pub(crate) fn i32(&mut self) -> io::Result<i32> {
        self.array().map(i32::from_le_bytes)
    }
    pub(crate) fn u64(&mut self) -> io::Result<u64> {
        self.array().map(u64::from_le_bytes)
    }
    pub(crate) fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn string(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| invalid("string is not UTF-8".into()))
    }
    fn byte_list(&mut self) -> io::Result<Vec<Vec<u8>>> {
        let n = self.u32()?;
        (0..n).map(|_| self.bytes()).collect()
    }
    fn byte_pairs(&mut self) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let n = self.u32()?;
        (0..n).map(|_| Ok((self.bytes()?, self.bytes()?))).collect()
    }
    fn string_map(&mut self) -> io::Result<BTreeMap<String, String>> {
        let n = self.u32()?;
        (0..n)
            .map(|_| Ok((self.string()?, self.string()?)))
            .collect()
    }
    fn exit_status(&mut self) -> io::Result<ExitStatus> {
        match (self.u8()?, self.i32()?) {
            (0, c) => Ok(ExitStatus::Code(c)),
            (1, s) => Ok(ExitStatus::Signal(s)),
            (k, _) => Err(invalid(format!("unknown exit kind {k}"))),
        }
    }
    fn stats(&mut self) -> io::Result<FileStats> {
        Ok(FileStats {
            put_bytes: self.u64()?,
            put_us: self.u64()?,
            home_requests: self.u64()?,
            home_wait_us: self.u64()?,
            cold_misses: self.u64()?,
            cold_miss_us: self.u64()?,
        })
    }
    fn place(&mut self) -> io::Result<Place> {
        match self.u8()? {
            0 => Ok(Place::Home),
            1 => Ok(Place::Remote),
            p => Err(invalid(format!("unknown place {p}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_frame() -> Vec<Frame> {
        let all_bytes: Vec<u8> = (0..=255).collect();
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
            Frame::Stdout {
                id: 7,
                bytes: all_bytes,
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
            Frame::Heartbeat {
                capacity_milli: 4_800,
                running: 3,
                speed_milli: 612_500,
            },
            Frame::Probe { nice: 10 },
            Frame::Error {
                id: 0,
                message: "no such file".into(),
            },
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

    /// Hands out at most `chunk` bytes per read, the way a pipe can.
    struct Trickle<'a> {
        data: &'a [u8],
        chunk: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.chunk.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    fn stream_of(frames: &[Frame]) -> Vec<u8> {
        let mut out = Vec::new();
        frames
            .iter()
            .for_each(|f| write_frame(&mut out, f).unwrap());
        out
    }

    fn read_all(r: &mut impl Read) -> Vec<Frame> {
        std::iter::from_fn(|| read_frame(r).unwrap()).collect()
    }

    #[test]
    fn every_frame_round_trips() {
        for frame in every_frame() {
            let encoded = encode(&frame);
            let mut bytes = encoded.as_slice();
            assert_eq!(read_frame(&mut bytes).unwrap(), Some(frame));
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn stream_round_trips_under_partial_reads() {
        let frames = every_frame();
        let stream = stream_of(&frames);
        for chunk in [1, 2, 3, 5, 7, 64, 4096] {
            let mut reader = Trickle {
                data: &stream,
                chunk,
            };
            assert_eq!(read_all(&mut reader), frames, "chunk size {chunk}");
        }
    }

    #[test]
    fn clean_eof_at_boundary_is_none() {
        assert_eq!(read_frame(&mut &[][..]).unwrap(), None);
    }

    #[test]
    fn eof_inside_a_frame_is_an_error() {
        let stream = encode(&Frame::Stdout {
            id: 1,
            bytes: b"hello".to_vec(),
        });
        for cut in 1..stream.len() {
            let err = read_frame(&mut &stream[..cut]).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn garbage_is_rejected_not_allocated() {
        let huge = u32::MAX.to_le_bytes();
        let err = read_frame(&mut &huge[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let unknown_tag = [1, 0, 0, 0, 0xee];
        assert!(read_frame(&mut &unknown_tag[..]).is_err());
    }

    #[test]
    fn a_length_past_the_body_is_rejected() {
        let mut frame = encode(&Frame::Error {
            id: 1,
            message: "x".into(),
        });
        frame.pop();
        let len = (frame.len() - 4) as u32;
        frame[..4].copy_from_slice(&len.to_le_bytes());
        assert!(read_frame(&mut frame.as_slice()).is_err());
    }
}
