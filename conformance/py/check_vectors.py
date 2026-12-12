"""Check xcom_wire against the golden vector files, then run negative tests.

Usage: python3 -I conformance/py/check_vectors.py crates/xcom-proto/vectors

The vector file format is defined in docs/spec/vectors.md. The checks:
  frame/, file/        decode the hex and compare with the fields; encode the
                       fields and compare with the hex.
  negative/, generated/  feed the input; the outcome is the file's `outcome`.
  negative_tests.py    the receiver rules of the spec, written as code.
"""

import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import xcom_wire as w  # noqa: E402
from negative_tests import run_negative_tests  # noqa: E402


def expand_bytes(v):
    """A `bytes` value: a hex string, or {"repeat": {"byte": hex, "count": n}}."""
    if isinstance(v, str):
        return bytes.fromhex(v)
    rep = v["repeat"]
    return bytes.fromhex(rep["byte"]) * rep["count"]


def native_from_vector(t, v):
    """Convert a vector JSON value to the codec's value model, by type."""
    if isinstance(t, str):
        return expand_bytes(v) if t == w.BYTES else v
    kind = t[0]
    if kind == "list":
        return [native_from_vector(t[1], x) for x in v]
    if kind == "pair":
        return (native_from_vector(t[1], v[0]), native_from_vector(t[2], v[1]))
    if kind == "map":
        return dict(v)
    if kind == "record":
        return {name: native_from_vector(ft, v[name]) for name, ft in t[1]}
    if kind == "variant" and isinstance(v, dict):
        (name, payload), = v.items()
        return {name: native_from_vector(dict(t[2])[name], payload)}
    return v


def frame_from_vector(frame_name, file_name, fields):
    if frame_name == "Stats":
        fields = {"id": fields["id"], **fields["stats"], **fields["times"]}
    tag = w.FRAME_TAGS[frame_name]
    if file_name is None:
        schema = w.FRAMES[tag][1]
    else:
        schema = w.FILE_FRAMES[w.FILE_FRAME_TAGS[file_name]][1]
    native = {name: native_from_vector(ft, fields[name]) for name, ft in schema}
    return w.Frame(frame_name, native, file_name)


def first_diff(got, want):
    for i, (a, b) in enumerate(zip(got, want)):
        if a != b:
            return i
    return min(len(got), len(want)) if len(got) != len(want) else None


def check_case(frame_name, file_name, case):
    """Return (passed, detail)."""
    want = bytes.fromhex(case["hex"])
    problems = []
    expected = frame_from_vector(frame_name, file_name, case["fields"])
    try:
        got = w.decode_frame(want)
        if got != expected:
            problems.append(f"decode: fields differ: got {got.fields!r}")
    except w.StreamError as e:
        problems.append(f"decode: {e}")
    try:
        encoded = w.encode_frame(expected)
        at = first_diff(encoded, want)
        if at is not None:
            problems.append(f"encode: first differing byte offset {at}")
    except w.EncodeError as e:
        problems.append(f"encode: {e}")
    return (not problems, "; ".join(problems))


def vector_files(root):
    for sub in ("frame", "file"):
        d = os.path.join(root, sub)
        for name in sorted(os.listdir(d)):
            if name.endswith(".json"):
                yield os.path.join(d, name)


def run_vectors(root):
    results = []
    for path in vector_files(root):
        with open(path, encoding="utf-8") as f:
            doc = json.load(f)
        label = os.path.relpath(path, root)
        for i, case in enumerate(doc["cases"]):
            ok, detail = check_case(doc["frame"], doc.get("file"), case)
            results.append((f"{label}[{i}]", ok, detail))
    return results


# vectors.md, "Reject reasons": the category a reference receiver reports,
# mapped to the kind of error xcom_wire raises.
REASON_KIND = {
    "end_of_stream_in_frame": "eof_in_frame",
    "length_out_of_range": "length",
    "unknown_frame_tag": "unknown_tag",
    "unknown_file_tag": "unknown_tag",
    "truncated_field": "truncated",
    "trailing_bytes": "trailing",
    "not_utf8": "not_utf8",
    "unknown_enum_code": "unknown_enum",
}


def judged_input(doc):
    """The input of a negative or generated vector: `hex`, or `segments`."""
    if "hex" in doc:
        return bytes.fromhex(doc["hex"])
    parts = []
    for segment in doc["segments"]:
        parts.append(bytes.fromhex(segment["hex"]) if "hex" in segment else expand_bytes(segment))
    return b"".join(parts)


def check_judged(doc):
    """Return (passed, detail) for one negative or generated vector."""
    data = judged_input(doc)
    reader = w.FrameReader()
    try:
        frames = reader.feed(data)
        reader.close()
    except w.StreamError as e:
        if doc["outcome"] == "accept":
            return False, f"rejected a vector that must be accepted: {e}"
        want = REASON_KIND[doc["reason"]]
        return (e.kind == want), "" if e.kind == want else f"reason {e.kind}, wanted {want}"
    if doc["outcome"] == "reject":
        return False, "accepted a vector that must be rejected"
    expected = frame_from_vector(doc["frame"], doc.get("file"), doc["fields"])
    if frames != [expected]:
        return False, f"decoded {[f.fields for f in frames]!r}"
    return True, ""


def run_judged_vectors(root):
    results = []
    for sub in ("negative", "generated"):
        d = os.path.join(root, sub)
        for name in sorted(os.listdir(d)):
            with open(os.path.join(d, name), encoding="utf-8") as f:
                doc = json.load(f)
            ok, detail = check_judged(doc)
            results.append((f"{sub}/{doc['name']}", ok, detail))
    return results


def main(argv):
    if len(argv) != 2:
        print("usage: check_vectors.py VECTOR_DIR", file=sys.stderr)
        return 2
    results = run_vectors(argv[1]) + run_judged_vectors(argv[1]) + run_negative_tests()
    for name, ok, detail in results:
        print(f"{'PASS' if ok else 'FAIL'} {name}" + (f" -- {detail}" if detail else ""))
    passed = sum(1 for _, ok, _ in results if ok)
    failed = len(results) - passed
    print(f"{len(results)} cases: {passed} passed, {failed} failed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
