"""Write a copy of an ELF whose program interpreter is the system loader: m10_patch_interp.py SRC DST

gamesim is built on a nix box, so its interpreter is a /nix/store path. On a box
without /nix/store the file does not run: "required file not found".
DST has the same bytes except the interpreter string; the RUNPATH entries that
do not exist are skipped, so libc, libm and libgcc_s come from the box. A SRC
that already has a system interpreter is copied as it is.
"""
import sys

SYSTEM_LOADER = b"/lib64/ld-linux-x86-64.so.2"


def main(src, dst):
    data = bytearray(open(src, "rb").read())
    start = data.find(b"/nix/store/")
    if 0 <= start <= 0x1000:
        end = data.index(b"\0", start)
        if not data[start:end].endswith(b"/lib/ld-linux-x86-64.so.2"):
            sys.exit(f"{src}: the string at {start:#x} is not a loader: {data[start:end]!r}")
        data[start:end] = SYSTEM_LOADER + b"\0" * (end - start - len(SYSTEM_LOADER))
    with open(dst, "wb") as out:
        out.write(data)
    print(f"{dst}: written, interpreter {'patched' if 0 <= start <= 0x1000 else 'unchanged'}")
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))
