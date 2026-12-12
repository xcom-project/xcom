"""Check that every frame in the broker scenario files is the frame its
fields say, with the clean-room codec.

Usage: python3 -I conformance/py/check_scenarios.py [SCENARIO_DIR]
       python3 -I conformance/py/check_scenarios.py --fill [SCENARIO_DIR]

SCENARIO_DIR defaults to conformance/scenarios/broker of this checkout.

docs/spec/scenarios.md defines the files. For each step that sends a frame,
decode `hex` and compare with `fields`, then encode `fields` and compare with
`hex`. With --fill, a step with no `hex` gets one from its fields first, so a
person writes the fields and the codec writes the bytes.

This checks the inputs only. Running a scenario needs a broker; the Rust
harness in src/broker/scenario.rs runs them against the reference one.
"""

import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import xcom_wire as w  # noqa: E402
from check_vectors import check_case, frame_from_vector  # noqa: E402

DEFAULT_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "scenarios", "broker")


def frame_steps(doc):
    return [s for s in doc["steps"] if "frame" in s]


def fill(path, doc):
    changed = False
    for step in frame_steps(doc):
        if "hex" not in step:
            frame = frame_from_vector(step["frame"], step.get("file"), step["fields"])
            step["hex"] = w.encode_frame(frame).hex()
            changed = True
    if changed:
        with open(path, "w") as f:
            f.write(json.dumps(doc, indent=2) + "\n")


def check(name, doc):
    """Return the number of failed steps, printing one line per step."""
    failed = 0
    for i, step in enumerate(frame_steps(doc)):
        label = f"{name} step {i} {step['frame']}" + (f"/{step['file']}" if "file" in step else "")
        if "hex" not in step:
            print(f"FAIL {label}: no hex (run with --fill)")
            failed += 1
            continue
        ok, detail = check_case(step["frame"], step.get("file"), step)
        print(f"{'PASS' if ok else 'FAIL'} {label}" + ("" if ok else f": {detail}"))
        failed += not ok
    return failed


def main(argv):
    filling = "--fill" in argv
    dirs = [a for a in argv if a != "--fill"] or [DEFAULT_DIR]
    if len(dirs) != 1:
        print("usage: check_scenarios.py [--fill] [SCENARIO_DIR]", file=sys.stderr)
        return 2
    root = dirs[0]
    total = failed = 0
    for entry in sorted(os.listdir(root)):
        if not entry.endswith(".json"):
            continue
        path = os.path.join(root, entry)
        with open(path) as f:
            doc = json.load(f)
        if filling:
            fill(path, doc)
        if doc.get("name") != entry[:-5]:
            print(f"FAIL {entry}: name {doc.get('name')!r} differs from the file name")
            failed += 1
        total += len(frame_steps(doc))
        failed += check(doc["name"], doc)
    print(f"{total} steps: {total - failed} passed, {failed} failed")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
