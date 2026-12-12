"""Negative tests: what a receiver MUST do on bad input (spec rules cited)."""

import struct

import xcom_wire as w


def frame_bytes(tag_and_body):
    return struct.pack("<I", len(tag_and_body)) + tag_and_body


def u64(n):
    return struct.pack("<Q", n)


def expect_error(kind, data, close=True):
    """Feed `data`; the stream error must have `kind`."""
    r = w.FrameReader()
    try:
        r.feed(data)
        if close:
            r.close()
    except w.StreamError as e:
        return None if e.kind == kind else f"wanted {kind}, got {e.kind}: {e}"
    return f"wanted stream error {kind}, got none"


def case_clean_eof():
    r = w.FrameReader()
    r.close()


def case_eof_one_to_three_length_bytes():
    for n in (1, 2, 3):
        err = expect_error("eof_in_frame", b"\x05\x00\x00"[:n])
        if err:
            return err


def case_eof_inside_body():
    full = w.encode_frame(w.Frame("Probe", {"nice": 10}))
    for cut in range(5, len(full)):
        err = expect_error("eof_in_frame", full[:cut])
        if err:
            return f"cut at {cut}: {err}"


def case_len_zero():
    return expect_error("length", struct.pack("<I", 0), close=False)


def case_len_over_limit_rejected_before_body():
    # Only the four length bytes arrive: the error must not wait for a body.
    return expect_error("length", struct.pack("<I", w.MAX_FRAME_LEN + 1), close=False)


def case_len_at_limit_is_not_a_length_error():
    r = w.FrameReader()
    frames = r.feed(struct.pack("<I", w.MAX_FRAME_LEN) + b"\x04")
    if frames:
        return "returned a frame from an incomplete body"
    try:
        r.close()
    except w.StreamError as e:
        if e.kind != "eof_in_frame":
            return f"wanted eof_in_frame, got {e.kind}"
        return None
    return "close() at a partial frame did not fail"


def case_max_len_frame_roundtrip():
    # A Stdout whose len is exactly 64 MiB: 1 tag + 8 id + 4 length + data.
    data = bytes(w.MAX_FRAME_LEN - 13)
    raw = w.encode_frame(w.Frame("Stdout", {"id": 1, "bytes": data}))
    if struct.unpack_from("<I", raw)[0] != w.MAX_FRAME_LEN:
        return "test frame is not at the limit"
    got = w.decode_frame(raw)
    return None if got.fields["bytes"] == data else "payload differs"


def case_sender_refuses_oversize():
    data = bytes(w.MAX_FRAME_LEN - 12)  # len would be limit + 1
    try:
        w.encode_frame(w.Frame("Stdout", {"id": 1, "bytes": data}))
    except w.EncodeError:
        return None
    return "encoder wrote a frame above the limit"


def case_unknown_frame_tags():
    for tag in (0, 15, 127, 255):
        err = expect_error("unknown_tag", frame_bytes(bytes([tag]) + b"\x00" * 8))
        if err:
            return f"tag {tag}: {err}"


def case_unknown_file_tags():
    for tag in (0, 21, 255):
        err = expect_error("unknown_tag", frame_bytes(bytes([11, tag]) + u64(1)))
        if err:
            return f"file tag {tag}: {err}"


def case_file_frame_without_file_tag():
    return expect_error("truncated", frame_bytes(bytes([11])))


def case_truncated_field():
    # Heartbeat needs 12 body bytes; give 11.
    return expect_error("truncated", frame_bytes(bytes([8]) + b"\x00" * 11))


def case_bytes_length_past_end():
    body = bytes([4]) + u64(1) + struct.pack("<I", 5) + b"abcd"
    return expect_error("truncated", frame_bytes(body))


def case_list_count_larger_than_body():
    body = bytes([2]) + u64(0) + struct.pack("<I", 0xFFFFFFFF)
    return expect_error("truncated", frame_bytes(body))


def case_trailing_bytes():
    body = bytes([14]) + struct.pack("<i", 10) + b"\x00"
    return expect_error("trailing", frame_bytes(body))


def case_trailing_bytes_in_file_frame():
    body = bytes([11, 9]) + u64(8) + b"\x00"
    return expect_error("trailing", frame_bytes(body))


def case_string_not_utf8():
    body = bytes([9]) + u64(1) + struct.pack("<I", 2) + b"\xff\xfe"
    return expect_error("not_utf8", frame_bytes(body))


def case_bytes_field_accepts_non_utf8():
    body = bytes([4]) + u64(1) + struct.pack("<I", 2) + b"\xff\xfe"
    got = w.decode_frame(frame_bytes(body))
    return None if got.fields["bytes"] == b"\xff\xfe" else "payload differs"


def _unknown_enum(label, body):
    err = expect_error("unknown_enum", frame_bytes(body))
    return f"{label}: {err}" if err else None


def case_unknown_enum_codes():
    attr = lambda kind: bytes([kind]) + struct.pack("<II", 0o644, 1) + b"\x00" * 32
    bad = [
        ("place 2", bytes([10]) + u64(1) + b"\x02" + b"\x00" * 8),
        ("exit kind 2", bytes([6]) + u64(1) + b"\x02" + b"\x00" * 4),
        ("file kind 2", bytes([11, 4]) + u64(1) + attr(2) + b"\x00"),
        ("lease 3", bytes([11, 3]) + u64(1) + b"\x03" + b"\x00" * 4),
        ("invalidation state 3", bytes([11, 7]) + struct.pack("<II", 0, 0) + b"\x03"),
        ("time code 3", bytes([11, 15]) + u64(1) + struct.pack("<I", 0) + b"\x00"
            + b"\x00" * 4 + b"\x03" + b"\x00" * 8 + b"\x00" + b"\x00" * 8),
    ]
    for label, body in bad:
        err = _unknown_enum(label, body)
        if err:
            return err


def case_enum_error_text():
    try:
        w.decode_frame(frame_bytes(bytes([10]) + u64(1) + b"\x02" + b"\x00" * 8))
    except w.StreamError as e:
        return None if str(e) == "unknown place 2" else f"message {e!s}"
    return "no error"


def case_bool_nonzero_is_true():
    body = bytes([11, 12]) + u64(1) + struct.pack("<I", 0) + struct.pack("<I", 0) + b"\x02"
    got = w.decode_frame(frame_bytes(body))
    return None if got.fields["noreplace"] is True else f"got {got.fields['noreplace']!r}"


def case_no_read_after_error():
    r = w.FrameReader()
    try:
        r.feed(struct.pack("<I", 0))
    except w.StreamError:
        pass
    for call in (lambda: r.feed(b"\x00"), r.close):
        try:
            call()
        except w.StreamError:
            continue
        return "reader accepted use after a stream error"


def case_split_invariance():
    stream = b"".join(
        w.encode_frame(f) for f in (
            w.Frame("Error", {"id": 7, "message": "no"}),
            w.Frame("Probe", {"nice": -3}),
            w.Frame("File", {"req": 1, "path": b"/w"}, "Dir"),
        )
    )
    whole = w.decode_stream(stream)
    for step in (1, 2, 3, 5, 7, 64, 4096):
        if w.decode_stream(stream, step) != whole:
            return f"chunk size {step} changed the result"


NEGATIVE_CASES = [
    ("receiver: empty stream ends cleanly", case_clean_eof),
    ("receiver: EOF after 1-3 length bytes is broken", case_eof_one_to_three_length_bytes),
    ("receiver: EOF at every cut inside a frame is broken", case_eof_inside_body),
    ("receiver: len 0 is a stream error", case_len_zero),
    ("receiver: len 64MiB+1 rejected before the body arrives", case_len_over_limit_rejected_before_body),
    ("receiver: len 64MiB is within range", case_len_at_limit_is_not_a_length_error),
    ("receiver: a frame of exactly 64MiB decodes", case_max_len_frame_roundtrip),
    ("sender: refuses a frame above 64MiB", case_sender_refuses_oversize),
    ("receiver: unknown frame tag 0,15,127,255", case_unknown_frame_tags),
    ("receiver: unknown file frame tag 0,21,255", case_unknown_file_tags),
    ("receiver: File frame with no file tag", case_file_frame_without_file_tag),
    ("receiver: field past end of body", case_truncated_field),
    ("receiver: bytes length past end of body", case_bytes_length_past_end),
    ("receiver: list count larger than body", case_list_count_larger_than_body),
    ("receiver: trailing bytes after frame", case_trailing_bytes),
    ("receiver: trailing bytes after file frame", case_trailing_bytes_in_file_frame),
    ("receiver: string that is not UTF-8", case_string_not_utf8),
    ("receiver: bytes field takes non-UTF-8", case_bytes_field_accepts_non_utf8),
    ("receiver: unknown enumeration codes", case_unknown_enum_codes),
    ("receiver: enumeration error text", case_enum_error_text),
    ("receiver: non-zero bool reads as true", case_bool_nonzero_is_true),
    ("receiver: no read after a stream error", case_no_read_after_error),
    ("receiver: same result for any split of the bytes", case_split_invariance),
]


def run_negative_tests():
    results = []
    for name, fn in NEGATIVE_CASES:
        try:
            problem = fn()
        except Exception as e:  # a test that crashes is a failed test
            problem = f"{type(e).__name__}: {e}"
        results.append((f"negative/{name}", problem is None, problem or ""))
    return results
