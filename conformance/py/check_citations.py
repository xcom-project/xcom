"""Check that a source citation in a document points at something that exists.

Usage: python3 -I conformance/py/check_citations.py [ROOT]

A citation is a code span that names a source file: `src/agent.rs`,
`src/agent.rs::Agent::start`, or the old form `src/agent.rs:10-20`. It fails if
  - the file does not exist;
  - an item (`::Item`) is not defined in the file;
  - a line range runs past the end of the file.
Documents checked: README.md, conformance/README.md and docs/**/*.md.
"""

import os
import re
import sys

SPAN = re.compile(r"`([^`\n]+)`")
CITATION = re.compile(
    r"^((?:src|crates)/[\w./-]+\.rs)"
    r"(?:::([A-Za-z_]\w*(?:::[A-Za-z_]\w*)*)|:(\d+)(?:-(\d+))?)?$"
)
DEFINES = r"\b(?:fn|struct|enum|trait|const|static|type|mod|union)\s+{}\b"


def documents(root):
    for name in ("README.md", os.path.join("conformance", "README.md")):
        if os.path.exists(os.path.join(root, name)):
            yield name
    for base, _, files in os.walk(os.path.join(root, "docs")):
        for name in sorted(files):
            if name.endswith(".md"):
                yield os.path.relpath(os.path.join(base, name), root)


def read(root, path):
    with open(os.path.join(root, path), encoding="utf-8") as f:
        return f.read()


def problem(root, cite):
    """Return None when the citation holds, else the reason it does not."""
    path, items, first, last = cite.groups()
    if not os.path.isfile(os.path.join(root, path)):
        return "no such file"
    source = read(root, path)
    if items:
        # The last segment is the item; an owner before it only has to appear.
        *owners, item = items.split("::")
        if not re.search(DEFINES.format(re.escape(item)), source):
            return f"`{item}` is not defined in the file"
        for owner in owners:
            if not re.search(rf"\b{re.escape(owner)}\b", source):
                return f"`{owner}` does not appear in the file"
    if first:
        lines = source.count("\n") + (0 if source.endswith("\n") else 1)
        end = int(last or first)
        if int(first) < 1 or end < int(first) or end > lines:
            return f"lines {first}-{end} are outside a file of {lines} lines"
    return None


def check(root):
    results = []
    for doc in documents(root):
        for number, line in enumerate(read(root, doc).split("\n"), 1):
            for span in SPAN.finditer(line):
                cite = CITATION.match(span.group(1))
                if cite:
                    why = problem(root, cite)
                    results.append((f"{doc}:{number} {span.group(1)}", why))
    return results


def main(argv):
    root = argv[1] if len(argv) > 1 else "."
    results = check(root)
    for name, why in results:
        print(f"{'PASS' if why is None else 'FAIL'} {name}" + (f" -- {why}" if why else ""))
    bad = sum(1 for _, why in results if why)
    print(f"{len(results)} citations: {len(results) - bad} ok, {bad} bad")
    return 1 if bad or not results else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
