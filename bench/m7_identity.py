"""Identity controls and the cmp check for M7.

usage:
  python3 -I m7_identity.py manifest TREE OUT
      One line per file under TREE, sorted: "BYTES_SHA256 LINES_SHA256  ./PATH".
      LINES_SHA256 is the hash of the file's lines in sorted order, or "-" for
      a binary file (a NUL in its first 8 KiB) or one above 16 MiB.
  python3 -I m7_identity.py compare A.manifest B.manifest EXEMPT_OUT
      For each file whose bytes differ between the two controls, writes the
      strongest form on which they still agree, one "FORM ./PATH" line each:
      `sorted-lines` when the sorted lines match, else `presence`. Prints one
      JSON summary with the count per class and form.
  python3 -I m7_identity.py check TREE_A TREE_B EXEMPT
      Exit 0 when both trees hold the same set of files, every file named in
      EXEMPT matches in its form, and every other file matches byte for byte.
      A file in one tree only fails the check even when EXEMPT names it.
      In a build script's `output`, the value of a `RUSTC_WRAPPER = ` line is
      not compared.
      Prints one JSON line: {"same", "compared", "exempt", "only_a", "only_b",
      "differ_count", "differ": [...]}.

Two trees compare only when they were built at the same absolute path:
dep-info files and build-script outputs hold the target directory's path.
"""
import hashlib
import json
import os
import sys

CHUNK = 1 << 20
SNIFF = 8192
MAX_LINES_FILE = 16 << 20
FORMS = ("sorted-lines", "presence")
# cc-rs echoes the RUSTC_WRAPPER it sees into a build script's output, and
# cargo gives every build script the wrapper it runs, so a build under
# `xcom run` names xcom where a plain build prints None. A plain build with a
# pass-through wrapper differs from one without in these lines only, objects
# included (cmpdiag, blake3 1.8.3 and cc 1.2.56, 2026-11-13).
WRAPPER_ECHO = b"RUSTC_WRAPPER = "


def bytes_hash(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(CHUNK), b""):
            h.update(block)
    return h.hexdigest()


def lines_hash(path):
    """Hash of the sorted lines, or '-' for a file that is not text."""
    if os.path.getsize(path) > MAX_LINES_FILE:
        return "-"
    data = open(path, "rb").read()
    if b"\0" in data[:SNIFF]:
        return "-"
    return hashlib.sha256(b"\n".join(sorted(data.split(b"\n")))).hexdigest()


def tree_files(tree):
    for dirpath, _dirs, files in os.walk(tree):
        for name in files:
            full = os.path.join(dirpath, name)
            if os.path.isfile(full) and not os.path.islink(full):
                yield "./" + os.path.relpath(full, tree)


def manifest(tree, out):
    lines = []
    for rel in tree_files(tree):
        full = os.path.join(tree, rel)
        lines.append(f"{bytes_hash(full)} {lines_hash(full)}  {rel}")
    lines.sort(key=lambda l: l.split("  ", 1)[1])
    with open(out, "w") as f:
        f.write("\n".join(lines) + "\n")
    print(json.dumps({"tree": tree, "files": len(lines), "manifest": out}))


def read_manifest(path):
    """{path: (bytes_sha, lines_sha)}; an old two-field line has no lines hash."""
    entries = {}
    for line in open(path):
        hashes, rel = line.rstrip("\n").split("  ", 1)
        parts = hashes.split(" ")
        entries[rel] = (parts[0], parts[1] if len(parts) > 1 else "-")
    return entries


def path_class(rel):
    parts = rel.split("/")
    if "cargo-timings" in parts:
        return "cargo-timings"
    if ".fingerprint" in parts:
        return ".fingerprint"
    if "build" in parts and parts[-1] == "output":
        return "build-script output"
    if "build" in parts and "out" in parts:
        return "build-script OUT_DIR"
    if rel.endswith(".d"):
        return "dep-info"
    if rel.endswith((".rlib", ".rmeta")):
        return "rlib/rmeta"
    return "other"


def weakest_agreeing_form(a, b):
    same_lines = a[1] != "-" and a[1] == b[1]
    return "sorted-lines" if same_lines else "presence"


def compare(paths, exempt_out):
    a, b = read_manifest(paths[0]), read_manifest(paths[1])
    both = a.keys() & b.keys()
    differ = sorted(p for p in both if a[p][0] != b[p][0])
    one_side = sorted(a.keys() ^ b.keys())
    forms = {p: weakest_agreeing_form(a[p], b[p]) for p in differ}
    forms.update({p: "presence" for p in one_side})
    with open(exempt_out, "w") as f:
        f.write("".join(f"{forms[p]} {p}\n" for p in sorted(forms)))
    classes = {}
    for p, form in forms.items():
        key = f"{path_class(p)} / {form}"
        classes[key] = classes.get(key, 0) + 1
    print(json.dumps({"a_files": len(a), "b_files": len(b), "only_a": len(a.keys() - b.keys()),
                      "only_b": len(b.keys() - a.keys()), "differ": len(differ),
                      "equal": len(both) - len(differ), "classes": classes, "exempt": exempt_out}))


def read_exempt(path):
    """{path: form}; a bare path from an older set is presence."""
    out = {}
    for line in open(path):
        line = line.rstrip("\n")
        if not line:
            continue
        form, _, rel = line.partition(" ")
        out[rel if form in FORMS else line] = form if form in FORMS else "presence"
    return out


def same_bytes(a, b):
    if os.path.getsize(a) != os.path.getsize(b):
        return False
    with open(a, "rb") as fa, open(b, "rb") as fb:
        while True:
            x, y = fa.read(CHUNK), fb.read(CHUNK)
            if x != y:
                return False
            if not x:
                return True


def same_in_form(pair, form):
    if form == "presence":
        return True
    if form == "sorted-lines":
        return lines_hash(pair[0]) == lines_hash(pair[1]) != "-"
    return same_bytes(*pair)


def wrapper_masked_lines(path):
    lines = open(path, "rb").read().split(b"\n")
    return [WRAPPER_ECHO if l.startswith(WRAPPER_ECHO) else l for l in lines]


def same_once_wrapper_masked(pair, form):
    a, b = (wrapper_masked_lines(p) for p in pair)
    return sorted(a) == sorted(b) if form == "sorted-lines" else a == b


def same_in_check(pair, form, rel):
    if same_in_form(pair, form):
        return True
    return path_class(rel) == "build-script output" and same_once_wrapper_masked(pair, form)


def check(trees, exempt_path):
    tree_a, tree_b = trees
    exempt = read_exempt(exempt_path)
    a, b = set(tree_files(tree_a)), set(tree_files(tree_b))
    only_a, only_b = sorted(a - b), sorted(b - a)
    differ = only_a + only_b
    for p in sorted(a & b):
        pair = (os.path.join(tree_a, p), os.path.join(tree_b, p))
        if not same_in_check(pair, exempt.get(p, "bytes"), p):
            differ.append(p)
    print(json.dumps({"same": not differ, "compared": len(a & b), "exempt": len(exempt),
                      "only_a": len(only_a), "only_b": len(only_b),
                      "differ_count": len(differ), "differ": differ[:50]}))
    return 0 if not differ else 1


def main(argv):
    if len(argv) == 3 and argv[0] == "manifest":
        manifest(argv[1], argv[2])
        return 0
    if len(argv) == 4 and argv[0] == "compare":
        compare(argv[1:3], argv[3])
        return 0
    if len(argv) == 4 and argv[0] == "check":
        return check(argv[1:3], argv[3])
    sys.stderr.write(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
