"""sha256 of each member of an ar archive (an rlib), to find what differs.

usage: python3 -I m7_rlib_members.py RLIB...
Prints one JSON line per archive: {"path", "members": {NAME: SHA256}}.
Used to read the cause behind a differing rlib in an identity control.
"""
import hashlib
import json
import sys

MAGIC = b"!<arch>\n"


def members(path):
    data = open(path, "rb").read()
    if not data.startswith(MAGIC):
        sys.exit(f"{path} is not an ar archive")
    pos, names, out = len(MAGIC), b"", {}
    while pos + 60 <= len(data):
        header = data[pos:pos + 60]
        name = header[:16].decode().strip()
        size = int(header[48:58].decode().strip())
        body = data[pos + 60:pos + 60 + size]
        if name == "//":
            names = body
        elif name.startswith("/") and name[1:].isdigit():
            off = int(name[1:])
            name = names[off:names.index(b"/\n", off)].decode()
        out[name.rstrip("/")] = hashlib.sha256(body).hexdigest()
        pos += 60 + size + (size & 1)
    return out


def main(paths):
    for p in paths:
        print(json.dumps({"path": p, "members": members(p)}))


if __name__ == "__main__":
    main(sys.argv[1:])
