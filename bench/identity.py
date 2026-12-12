"""Identity of a build tree against two plain controls (design, test plan).

  manifest DIR OUT        every file under DIR, each in every form below
  compare A B X           A and B are the two plain controls, X the build
                          under test; prints one result line, exits 1 on any
                          failure
  plant X DIR OUT         X with one rlib's forms replaced by those of a
                          copy with one byte changed

File sets are compared both ways: a file the two controls both have must be
in X, and a file in X must be in a control. A file the controls disagree on
is compared in the strongest form on which they agree:

  bytes    sha256 of the content
  outputs  .rustc_info.json only: its cached outputs. Cargo keys the cache by
           a hash that includes RUSTC_WRAPPER, so the bytes differ under any
           wrapper (seen in M1)
  lines    sha256 of the sorted lines: a build script's stdout follows the
           order its parallel jobs ended in (zstd-sys, M5)
  present  the file exists

A build script's `output` is never compared above `lines`, and
`.rustc_info.json` never above `outputs`: the reasons above are known, and
two controls can agree on the order by chance.
"""
import hashlib
import json
import os
import sys

FORMS = ("bytes", "outputs", "lines", "present")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def is_build_script_output(rel):
    parts = rel.split("/")
    return len(parts) >= 4 and parts[-3] == "build" and parts[-1] == "output"


def rustc_outputs(data):
    try:
        outputs = json.loads(data)["outputs"].values()
    except (ValueError, KeyError, AttributeError):
        return None
    return sha("\n".join(sorted(json.dumps(v, sort_keys=True) for v in outputs)).encode())


def forms_of(path, rel):
    data = open(path, "rb").read()
    forms = {"bytes": sha(data), "lines": sha(b"".join(sorted(data.splitlines(keepends=True)))),
             "present": "1"}
    if rel == "./.rustc_info.json":
        forms["outputs"] = rustc_outputs(data)
    return forms


def strongest_allowed(rel):
    if is_build_script_output(rel):
        return "lines"
    if rel == "./.rustc_info.json":
        return "outputs"
    return "bytes"


def manifest(args):
    root, out = args
    rows = {}
    for dirpath, _, files in os.walk(root):
        for name in files:
            path = os.path.join(dirpath, name)
            if os.path.isfile(path) and not os.path.islink(path):
                rel = "./" + os.path.relpath(path, root)
                rows[rel] = forms_of(path, rel)
    json.dump(rows, open(out, "w"), sort_keys=True)
    print(f"{len(rows)} files")


def agreed_form(rel, controls):
    """The strongest form both controls agree on, within the file's cap."""
    a, b = controls
    allowed = FORMS[FORMS.index(strongest_allowed(rel)):]
    return next(f for f in allowed if f in a and f in b and a[f] == b[f])


def compare(args):
    a, b, x = (json.load(open(p)) for p in args)
    tally = {f: 0 for f in FORMS}
    only_x = sorted(set(x) - set(a) - set(b))
    missing = sorted(p for p in set(a) & set(b) if p not in x)
    unsettled = sorted(set(a) ^ set(b))
    differ = []
    for rel in sorted(set(a) & set(b) & set(x)):
        form = agreed_form(rel, (a[rel], b[rel]))
        tally[form] += 1
        if x[rel].get(form) != a[rel][form]:
            differ.append(f"{rel} ({form})")
    for label, items in (("only in the build", only_x), ("missing from the build", missing),
                         ("differs", differ), ("controls disagree on presence", unsettled)):
        for item in items[:8]:
            print(f"{label}: {item}", file=sys.stderr)
    compared = sum(tally.values())
    forms = ", ".join(f"{f} {n}" for f, n in tally.items())
    print(f"{compared} files compared ({forms}), {len(differ)} differ, {len(only_x)} only in the build, "
          f"{len(missing)} missing from the build, {len(unsettled)} unsettled by the controls")
    return 0 if not (differ or only_x or missing) else 1


def plant(args):
    manifest_path, root, out = args
    rows = json.load(open(manifest_path))
    victim = next(p for p in sorted(rows) if p.endswith(".rlib"))
    data = bytearray(open(os.path.join(root, victim[2:]), "rb").read())
    data[64] ^= 0x5A
    path = os.path.join(os.path.dirname(out), "planted.rlib")
    open(path, "wb").write(data)
    rows[victim] = forms_of(path, victim)
    os.remove(path)
    json.dump(rows, open(out, "w"), sort_keys=True)
    print(victim)


COMMANDS = {"manifest": manifest, "compare": compare, "plant": plant}


def main():
    command = COMMANDS.get(sys.argv[1] if len(sys.argv) > 1 else "")
    if command is None:
        sys.exit(__doc__)
    sys.exit(command(sys.argv[2:]) or 0)


if __name__ == "__main__":
    main()
