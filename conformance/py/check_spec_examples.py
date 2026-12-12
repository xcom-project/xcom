"""Check the hex examples printed in docs/spec/*.md against xcom_wire.

Usage: python3 -I conformance/py/check_spec_examples.py docs/spec

Each fenced hex block must (1) decode, (2) decode to the values the prose
beside it states (EXPECTED, written from the prose), and (3) re-encode to the
same bytes. The primitive table of framing.md is checked the same way.
"""

import os
import re
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import xcom_wire as w  # noqa: E402

ATTR = {"kind": "File", "mode": 0o644, "nlink": 1,
        "validator": {"ino": 42, "size": 3, "mtime_ns": 1700000000123456789, "ctime_ns": -5}}


def F(name, **fields):
    return w.Frame(name, fields)


def FF(file, **fields):
    return w.Frame("File", fields, file)


# (file, nth hex block in that file) -> the frame the surrounding prose describes.
EXPECTED = {
    ("framing.md", 0): F("Error", id=7, message="no"),
    ("frames.md", 0): F("Hello", version=5, fingerprints={"rustc": "rustc 1.99.1"}, threads=12),
    ("frames.md", 1): F("Spawn", id=7, argv=[b"/bin/true", b"-x"], cwd=b"/w", env=[(b"K", b"v")], nice=10),
    ("frames.md", 2): F("Started", id=7, queued_us=12, start_us=340),
    ("frames.md", 3): F("Stdout", id=7, bytes=b"hi\n"),
    ("frames.md", 4): F("Exit", id=7, status={"Code": 0}),
    ("frames.md", 5): F("Signal", id=7, signo=15),
    ("frames.md", 6): F("Heartbeat", capacity_milli=4800, running=3, speed_milli=612500),
    ("frames.md", 7): F("Error", id=7, message="no"),
    ("frames.md", 8): F("Placement", id=3, place="Remote", reason="highest_rate", jobserver=""),
    ("frames.md", 9): F("Rerun", id=3, reason="agent_exit", jobserver="-j"),
    ("frames.md", 10): F("Stats", id=3, put_bytes=1, put_us=2, home_requests=3, home_wait_us=4,
                         cold_misses=5, cold_miss_us=6, run_us=7, flush_us=8),
    ("frames.md", 11): F("Probe", nice=10),
    ("files.md", 1): FF("Dir", req=1, path=b"/w"),
    ("files.md", 2): FF("Get", req=2, path=b"/w/a"),
    ("files.md", 3): FF("Listing", req=3, lease="Watched", entries=[{"name": b"a.rs", "attr": ATTR}]),
    ("files.md", 4): FF("Content", req=5, attr=ATTR, racy=True),
    ("files.md", 5): FF("Chunk", req=5, bytes=b"abc"),
    ("files.md", 6): FF("Failed", req=6, errno=2),
    ("files.md", 7): FF("Invalidate", dir=b"/w", name=b"a", now="Gone"),
    ("files.md", 8): FF("Stat", req=7, path=b"/w/a"),
    ("files.md", 9): FF("Roots", req=8),
    ("files.md", 10): FF("Create", req=9, path=b"/w/n", mode=0o644, exclusive=True, writer=3),
    ("files.md", 11): FF("Mkdir", req=10, path=b"/w/d", mode=0o755, writer=None),
    ("files.md", 12): FF("Rename", req=11, **{"from": b"/w/a", "to": b"/w/b"}, noreplace=True),
    ("files.md", 13): FF("Unlink", req=12, path=b"/w/a"),
    ("files.md", 14): FF("Rmdir", req=13, path=b"/w/d"),
    ("files.md", 15): FF("SetAttr", req=14, path=b"/w/a", mode=0o755, atime="Now", mtime={"At": -3}),
    ("files.md", 16): FF("Put", req=16, path=b"/w/o", mode=0o600, len=3, writer=3),
    ("files.md", 17): FF("Attrs", req=17, attr=ATTR, lease="Watched"),
    ("files.md", 18): FF("Done", req=18),
    ("files.md", 19): FF("RootList", req=19, roots=[{"path": b"/w", "writable": True}]),
    ("files.md", 20): FF("PutFailed", path=b"/w/o", errno=28),
}

# files.md block 0 is a bare Attr (41 bytes, no frame header).
ATTR_BLOCK = ("files.md", 0)

PRIMITIVES = [  # (type, value, bytes) from the table in framing.md
    (w.U8, 7, "07"),
    (w.U32, 0x12345678, "78 56 34 12"),
    (w.I32, -2, "fe ff ff ff"),
    (w.U64, 0x0102030405060708, "08 07 06 05 04 03 02 01"),
    (w.I64, -5, "fb ff ff ff ff ff ff ff"),
    (w.BOOL, True, "01"),
    (w.BYTES, b"abc", "03 00 00 00 61 62 63"),
    (w.STRING, "abc", "03 00 00 00 61 62 63"),
    (w.lst(w.BYTES), [b"a", b"bc"], "02 00 00 00 01 00 00 00 61 02 00 00 00 62 63"),
    (("pair", w.BYTES, w.BYTES), (b"K", b"v"), "01 00 00 00 4b 01 00 00 00 76"),
    (("map", w.STRING, w.STRING), {"cc": "c"}, "01 00 00 00 02 00 00 00 63 63 01 00 00 00 63"),
    (w.WRITER, None, "00 00 00 00 00 00 00 00"),
]

BLOCK = re.compile(r"```\n((?:[0-9a-f]{2}(?: |\n))+)```")


def hex_blocks(path):
    text = open(path, encoding="utf-8").read()
    for m in BLOCK.finditer(text):
        yield text[:m.start()].count("\n") + 2, bytes.fromhex(m.group(1))


def decode_value(t, raw):
    r = w._Body(raw)
    value = w._decode(t, r)
    if r.remaining():
        raise w.StreamError("trailing", "trailing bytes")
    return value


def encode_value(t, value):
    out = bytearray()
    w._encode(t, value, out)
    return bytes(out)


def check_block(name, index, line, raw):
    label = f"{name}:{line}"
    if (name, index) == ATTR_BLOCK:
        want = ATTR
        if len(raw) != 41:
            return label, False, f"Attr is {len(raw)} bytes, spec says 41"
        got = decode_value(w.ATTR, raw)
        ok = got == want and encode_value(w.ATTR, want) == raw
        return label, ok, "" if ok else f"decoded {got!r}"
    want = EXPECTED[(name, index)]
    try:
        got = w.decode_frame(raw)
    except w.StreamError as e:
        return label, False, f"does not decode: {e}"
    problems = []
    if got != want:
        problems.append(f"decodes to {got!r}, prose says {want!r}")
    again = w.encode_frame(want)
    if again != raw:
        at = next((i for i, (a, b) in enumerate(zip(again, raw)) if a != b), min(len(again), len(raw)))
        problems.append(f"re-encode differs at byte {at}")
    return label, not problems, "; ".join(problems)


def check_primitives():
    for t, value, text in PRIMITIVES:
        raw = bytes.fromhex(text)
        ok = decode_value(t, raw) == value and encode_value(t, value) == raw
        yield f"framing.md primitive {text}", ok, ""


def main(argv):
    if len(argv) != 2:
        print("usage: check_spec_examples.py SPEC_DIR", file=sys.stderr)
        return 2
    results = []
    for name in ("framing.md", "frames.md", "files.md"):
        for index, (line, raw) in enumerate(hex_blocks(os.path.join(argv[1], name))):
            results.append(check_block(name, index, line, raw))
    results += list(check_primitives())
    for label, ok, detail in results:
        print(f"{'PASS' if ok else 'FAIL'} {label}" + (f" -- {detail}" if detail else ""))
    failed = sum(1 for _, ok, _ in results if not ok)
    print(f"{len(results)} examples: {len(results) - failed} agree, {failed} disagree")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
