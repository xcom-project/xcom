"""Clean-room codec for the xcom wire protocol, version 5.

Written from docs/spec/*.md only. Python 3 standard library only.

Value model (what decode returns and encode takes):

    u8 u32 i32 u64 i64   int
    bool                 bool
    bytes                bytes
    string               str
    list<T>              list
    pair<A,B>            2-tuple
    map<string,string>   dict
    writer               None (wire value 0) or int
    enumeration          the variant name, e.g. "Remote"
    variant with data    {"Code": -1}, {"Is": <attr>}, {"At": -3}
    record               dict keyed by field name

A frame is `Frame(name, fields, file)`. `file` is None, except for the frame
`File`, where it names the file frame (for example "Dir") and `fields` holds
that file frame's fields.
"""

import struct
from dataclasses import dataclass
from typing import Optional

PROTOCOL_VERSION = 5
MAX_FRAME_LEN = 64 << 20  # framing.md, "Frame layout"
FILE_FRAME_TAG = 11


class StreamError(Exception):
    """A stream error (lifecycle.md): the receiver must not read the stream again."""

    def __init__(self, kind, message):
        super().__init__(message)
        self.kind = kind


class EncodeError(ValueError):
    """The value cannot be written as a conforming frame."""


@dataclass
class Frame:
    name: str
    fields: dict
    file: Optional[str] = None


# ---------------------------------------------------------------- schema
# A type is a primitive name or a tuple whose first item names the kind.

U8, U32, I32, U64, I64 = "u8", "u32", "i32", "u64", "i64"
BOOL, BYTES, STRING, WRITER = "bool", "bytes", "string", "writer"


def enum(label, names):
    return ("enum", label, tuple(names))


def variant(label, cases):
    # cases: tuple of (name, payload type or None), index is the wire code.
    return ("variant", label, tuple(cases))


def record(*fields):
    return ("record", tuple(fields))


def lst(t):
    return ("list", t)


PLACE = enum("place", ["Home", "Remote"])
KIND = enum("file kind", ["File", "Dir"])
LEASE = enum("lease", ["None", "Watched", "Static"])

VALIDATOR = record(("ino", U64), ("size", U64), ("mtime_ns", I64), ("ctime_ns", I64))
ATTR = record(
    ("kind", KIND), ("mode", U32), ("nlink", U32), ("validator", VALIDATOR)
)
ENTRY = record(("name", BYTES), ("attr", ATTR))
ROOT = record(("path", BYTES), ("writable", BOOL))
EXIT_STATUS = variant("exit kind", [("Code", I32), ("Signal", I32)])
NOW = variant("invalidation state", [("Unknown", None), ("Gone", None), ("Is", ATTR)])
SET_TIME = ("settime",)
OPT_MODE = ("optmode",)  # has_mode (bool) then mode (u32), always both

FRAMES = {
    1: ("Hello", [("version", U32), ("fingerprints", ("map", STRING, STRING)), ("threads", U32)]),
    2: ("Spawn", [("id", U64), ("argv", lst(BYTES)), ("cwd", BYTES),
                  ("env", lst(("pair", BYTES, BYTES))), ("nice", I32)]),
    3: ("Started", [("id", U64), ("queued_us", U64), ("start_us", U64)]),
    4: ("Stdout", [("id", U64), ("bytes", BYTES)]),
    5: ("Stderr", [("id", U64), ("bytes", BYTES)]),
    6: ("Exit", [("id", U64), ("status", EXIT_STATUS)]),
    7: ("Signal", [("id", U64), ("signo", I32)]),
    8: ("Heartbeat", [("capacity_milli", U32), ("running", U32), ("speed_milli", U32)]),
    9: ("Error", [("id", U64), ("message", STRING)]),
    10: ("Placement", [("id", U64), ("place", PLACE), ("reason", STRING), ("jobserver", STRING)]),
    11: ("File", None),
    12: ("Rerun", [("id", U64), ("reason", STRING), ("jobserver", STRING)]),
    13: ("Stats", [("id", U64), ("put_bytes", U64), ("put_us", U64), ("home_requests", U64),
                   ("home_wait_us", U64), ("cold_misses", U64), ("cold_miss_us", U64),
                   ("run_us", U64), ("flush_us", U64)]),
    14: ("Probe", [("nice", I32)]),
}

_REQ = ("req", U64)
FILE_FRAMES = {
    1: ("Dir", [_REQ, ("path", BYTES)]),
    2: ("Get", [_REQ, ("path", BYTES)]),
    3: ("Listing", [_REQ, ("lease", LEASE), ("entries", lst(ENTRY))]),
    4: ("Content", [_REQ, ("attr", ATTR), ("racy", BOOL)]),
    5: ("Chunk", [_REQ, ("bytes", BYTES)]),
    6: ("Failed", [_REQ, ("errno", I32)]),
    7: ("Invalidate", [("dir", BYTES), ("name", BYTES), ("now", NOW)]),
    8: ("Stat", [_REQ, ("path", BYTES)]),
    9: ("Roots", [_REQ]),
    10: ("Create", [_REQ, ("path", BYTES), ("mode", U32), ("exclusive", BOOL), ("writer", WRITER)]),
    11: ("Mkdir", [_REQ, ("path", BYTES), ("mode", U32), ("writer", WRITER)]),
    12: ("Rename", [_REQ, ("from", BYTES), ("to", BYTES), ("noreplace", BOOL)]),
    13: ("Unlink", [_REQ, ("path", BYTES)]),
    14: ("Rmdir", [_REQ, ("path", BYTES)]),
    15: ("SetAttr", [_REQ, ("path", BYTES), ("mode", OPT_MODE),
                     ("atime", SET_TIME), ("mtime", SET_TIME)]),
    16: ("Put", [_REQ, ("path", BYTES), ("mode", U32), ("len", U64), ("writer", WRITER)]),
    17: ("Attrs", [_REQ, ("attr", ATTR), ("lease", LEASE)]),
    18: ("Done", [_REQ]),
    19: ("RootList", [_REQ, ("roots", lst(ROOT))]),
    20: ("PutFailed", [("path", BYTES), ("errno", I32)]),
}

FRAME_TAGS = {name: tag for tag, (name, _) in FRAMES.items()}
FILE_FRAME_TAGS = {name: tag for tag, (name, _) in FILE_FRAMES.items()}

_STRUCT = {U8: "<B", U32: "<I", I32: "<i", U64: "<Q", I64: "<q"}
_RANGE = {
    U8: (0, 1 << 8), U32: (0, 1 << 32), I32: (-(1 << 31), 1 << 31),
    U64: (0, 1 << 64), I64: (-(1 << 63), 1 << 63),
}


# ---------------------------------------------------------------- decoding

class _Body:
    """A cursor over one frame body. Every read is bounds-checked."""

    def __init__(self, data):
        self.data = data
        self.pos = 0

    def take(self, n):
        end = self.pos + n
        if end > len(self.data):
            raise StreamError("truncated", "frame body truncated")
        chunk = self.data[self.pos:end]
        self.pos = end
        return chunk

    def number(self, t):
        fmt = _STRUCT[t]
        return struct.unpack(fmt, self.take(struct.calcsize(fmt)))[0]

    def remaining(self):
        return len(self.data) - self.pos


def _decode(t, r):
    if isinstance(t, str):
        if t in _STRUCT:
            return r.number(t)
        if t == BOOL:
            return r.number(U8) != 0
        if t == BYTES:
            return bytes(r.take(r.number(U32)))
        if t == STRING:
            raw = r.take(r.number(U32))
            try:
                return bytes(raw).decode("utf-8")
            except UnicodeDecodeError:
                raise StreamError("not_utf8", "string is not UTF-8") from None
        if t == WRITER:
            n = r.number(U64)
            return None if n == 0 else n
        raise AssertionError(t)
    kind = t[0]
    if kind == "list":
        # No pre-allocation from the count: it is attacker controlled.
        return [_decode(t[1], r) for _ in range(r.number(U32))]
    if kind == "pair":
        a = _decode(t[1], r)
        return (a, _decode(t[2], r))
    if kind == "map":
        out = {}
        for _ in range(r.number(U32)):
            k = _decode(t[1], r)
            out[k] = _decode(t[2], r)
        return out
    if kind == "record":
        return {name: _decode(ft, r) for name, ft in t[1]}
    if kind == "enum":
        code = r.number(U8)
        if code >= len(t[2]):
            raise StreamError("unknown_enum", f"unknown {t[1]} {code}")
        return t[2][code]
    if kind == "variant":
        code = r.number(U8)
        if code >= len(t[2]):
            raise StreamError("unknown_enum", f"unknown {t[1]} {code}")
        name, payload = t[2][code]
        return name if payload is None else {name: _decode(payload, r)}
    if kind == "settime":
        # The u64 is read before the code is checked (files.md, SetTime).
        # A non-zero value with code Keep or Now is ignored (files.md, SetAttr).
        code = r.number(U8)
        value = r.number(I64)
        if code > 2:
            raise StreamError("unknown_enum", f"unknown time code {code}")
        return ("Keep", "Now")[code] if code < 2 else {"At": value}
    if kind == "optmode":
        has = r.number(U8) != 0
        mode = r.number(U32)
        return mode if has else None
    raise AssertionError(t)


def decode_payload(payload):
    """Decode the `len` bytes after the length prefix (tag and body)."""
    r = _Body(payload)
    tag = r.number(U8)
    if tag not in FRAMES:
        raise StreamError("unknown_tag", f"unknown frame tag {tag}")
    name, schema = FRAMES[tag]
    file = None
    if name == "File":
        ftag = r.number(U8)
        if ftag not in FILE_FRAMES:
            raise StreamError("unknown_tag", f"unknown file frame tag {ftag}")
        file, schema = FILE_FRAMES[ftag]
    fields = {fname: _decode(ft, r) for fname, ft in schema}
    if r.remaining():
        raise StreamError("trailing", "trailing bytes after frame")
    return Frame(name, fields, file)


class FrameReader:
    """Incremental receiver for one stream: framing.md, "Receiver rules".

    feed(data) returns the frames completed by `data`. close() reports the end
    of the stream. After any StreamError the reader refuses all further use.
    """

    def __init__(self):
        self._buf = bytearray()
        self._broken = None

    def _fail(self, kind, message):
        self._broken = StreamError(kind, message)
        raise self._broken

    def feed(self, data):
        if self._broken:
            raise self._broken
        self._buf += data
        frames = []
        while True:
            if len(self._buf) < 4:
                return frames
            (length,) = struct.unpack_from("<I", self._buf)
            # Checked before any body byte is awaited or allocated (rule 2).
            if length < 1 or length > MAX_FRAME_LEN:
                self._fail("length", f"frame length {length} out of range")
            if len(self._buf) < 4 + length:
                return frames
            payload = bytes(self._buf[4:4 + length])
            del self._buf[:4 + length]
            try:
                frames.append(decode_payload(payload))
            except StreamError as e:
                self._broken = e
                raise

    def close(self):
        """End of stream. Clean only at a frame boundary (rule 1)."""
        if self._broken:
            raise self._broken
        if self._buf:
            self._fail("eof_in_frame", "stream ended inside a frame")


def decode_frame(data):
    """Decode exactly one complete frame (length prefix included)."""
    reader = FrameReader()
    frames = reader.feed(data)
    reader.close()
    if len(frames) != 1:
        raise StreamError("count", f"expected one frame, found {len(frames)}")
    return frames[0]


def decode_stream(data, chunk=None):
    """Decode a whole stream, optionally fed `chunk` bytes at a time."""
    reader = FrameReader()
    frames = []
    step = chunk or max(len(data), 1)
    for i in range(0, len(data), step):
        frames += reader.feed(data[i:i + step])
    reader.close()
    return frames


# ---------------------------------------------------------------- encoding

def _put_number(t, value, out):
    lo, hi = _RANGE[t]
    if isinstance(value, bool) or not isinstance(value, int) or not lo <= value < hi:
        raise EncodeError(f"{value!r} is not a valid {t}")
    out += struct.pack(_STRUCT[t], value)


def _put_bytes(raw, out):
    _put_number(U32, len(raw), out)
    out += raw


def _name_code(t, name):
    names = t[2] if t[0] == "enum" else tuple(n for n, _ in t[2])
    if name not in names:
        raise EncodeError(f"{name!r} is not a {t[1]}")
    return names.index(name)


def _encode(t, v, out):
    if isinstance(t, str):
        if t in _STRUCT:
            return _put_number(t, v, out)
        if t == BOOL:
            if not isinstance(v, bool):
                raise EncodeError(f"{v!r} is not a bool")
            return _put_number(U8, int(v), out)
        if t == BYTES:
            return _put_bytes(bytes(v), out)
        if t == STRING:
            if not isinstance(v, str):
                raise EncodeError(f"{v!r} is not a string")
            return _put_bytes(v.encode("utf-8"), out)
        if t == WRITER:
            if v is not None and v == 0:
                raise EncodeError("writer 0 means none; use None")
            return _put_number(U64, 0 if v is None else v, out)
        raise AssertionError(t)
    kind = t[0]
    if kind == "list":
        _put_number(U32, len(v), out)
        for item in v:
            _encode(t[1], item, out)
    elif kind == "pair":
        _encode(t[1], v[0], out)
        _encode(t[2], v[1], out)
    elif kind == "map":
        # Keys in ascending byte order: the sender SHOULD (framing.md).
        items = sorted(v.items(), key=lambda kv: kv[0].encode("utf-8"))
        _put_number(U32, len(items), out)
        for k, val in items:
            _encode(t[1], k, out)
            _encode(t[2], val, out)
    elif kind == "record":
        for name, ft in t[1]:
            _encode(ft, v[name], out)
    elif kind == "enum":
        _put_number(U8, _name_code(t, v), out)
    elif kind == "variant":
        name, payload = (v, None) if isinstance(v, str) else next(iter(v.items()))
        _put_number(U8, _name_code(t, name), out)
        has_payload = dict(t[2])[name] is not None
        if has_payload:
            _encode(dict(t[2])[name], payload, out)
    elif kind == "settime":
        name, value = (v, 0) if isinstance(v, str) else next(iter(v.items()))
        if name not in ("Keep", "Now", "At") or (name == "At") == isinstance(v, str):
            raise EncodeError(f"{v!r} is not a SetTime")
        _put_number(U8, ("Keep", "Now", "At").index(name), out)
        _put_number(I64, value, out)
    elif kind == "optmode":
        _put_number(U8, int(v is not None), out)
        _put_number(U32, 0 if v is None else v, out)
    else:
        raise AssertionError(t)


def encode_frame(frame):
    """Encode a Frame, length prefix included."""
    if frame.name not in FRAME_TAGS:
        raise EncodeError(f"unknown frame {frame.name!r}")
    tag = FRAME_TAGS[frame.name]
    body = bytearray([tag])
    if frame.name == "File":
        if frame.file not in FILE_FRAME_TAGS:
            raise EncodeError(f"unknown file frame {frame.file!r}")
        body.append(FILE_FRAME_TAGS[frame.file])
        schema = FILE_FRAMES[FILE_FRAME_TAGS[frame.file]][1]
    else:
        schema = FRAMES[tag][1]
    for fname, ft in schema:
        if fname not in frame.fields:
            raise EncodeError(f"{frame.name} is missing field {fname!r}")
        _encode(ft, frame.fields[fname], body)
    if len(body) > MAX_FRAME_LEN:
        raise EncodeError(f"frame length {len(body)} is above the limit {MAX_FRAME_LEN}")
    return struct.pack("<I", len(body)) + bytes(body)
