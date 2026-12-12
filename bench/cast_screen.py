#!/usr/bin/env python3
"""Shows what a terminal screen held at a moment of an asciicast v2 file.

    bench/cast_screen.py FILE.cast [SECONDS]      (default: the end)
    bench/cast_screen.py FILE.cast --check        exit 1 if the block ever stood on the output

A small emulator of what xcom's live view and cargo write: printable text,
CR, LF, backspace, cursor addressing (CUP, CUU, CUD, CUF, CUB), erase in line
and in display, a scroll region (DECSTBM), and cursor save and restore
(DECSC, DECRC). Colour and mode sequences are read and ignored. It exists to
check, from the bytes, that the pinned block never overwrites the output of the
command above it.
"""
import json
import re
import sys

CSI = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])")


class Screen:
    def __init__(self, rows, cols):
        self.rows, self.cols = rows, cols
        self.grid = [[" "] * cols for _ in range(rows)]
        self.row = self.col = 0
        self.top, self.bottom = 0, rows - 1
        self.saved = (0, 0)

    def put(self, ch):
        if self.col >= self.cols:
            self.col = 0
            self.linefeed()
        self.grid[self.row][self.col] = ch
        self.col += 1

    def linefeed(self):
        if self.row == self.bottom:
            del self.grid[self.top]
            self.grid.insert(self.bottom, [" "] * self.cols)
        elif self.row < self.rows - 1:
            self.row += 1

    def erase_line(self, mode):
        spans = {0: (self.col, self.cols), 1: (0, self.col + 1), 2: (0, self.cols)}
        a, b = spans.get(mode, (0, self.cols))
        for c in range(a, min(b, self.cols)):
            self.grid[self.row][c] = " "

    def erase_display(self, mode):
        if mode == 0:
            self.erase_line(0)
            for r in range(self.row + 1, self.rows):
                self.grid[r] = [" "] * self.cols
        elif mode == 2:
            self.grid = [[" "] * self.cols for _ in range(self.rows)]

    def move(self, row, col):
        self.row = min(max(row, 0), self.rows - 1)
        self.col = min(max(col, 0), self.cols - 1)

    def csi(self, params, final):
        nums = [int(p) if p.isdigit() else 0 for p in params.lstrip("?").split(";")] or [0]
        n = nums[0] or 1
        if final in "Hf":
            self.move((nums[0] or 1) - 1, ((nums[1] if len(nums) > 1 else 0) or 1) - 1)
        elif final == "A":
            self.move(self.row - n, self.col)
        elif final == "B":
            self.move(self.row + n, self.col)
        elif final == "C":
            self.move(self.row, self.col + n)
        elif final == "D":
            self.move(self.row, self.col - n)
        elif final == "K":
            self.erase_line(nums[0])
        elif final == "J":
            self.erase_display(nums[0])
        elif final == "r":
            self.set_region(nums)
        # m, h, l and the rest change nothing the screen holds.

    def set_region(self, nums):
        top = (nums[0] or 1) - 1
        bottom = (nums[1] if len(nums) > 1 and nums[1] else self.rows) - 1
        self.top, self.bottom = top, bottom
        self.move(0, 0)

    def feed(self, text):
        i = 0
        while i < len(text):
            ch = text[i]
            m = CSI.match(text, i) if ch == "\x1b" else None
            if m:
                self.csi(m.group(1), m.group(2))
                i = m.end()
                continue
            i += self.plain(text, i)

    def plain(self, text, i):
        ch = text[i]
        if ch == "\x1b" and text[i + 1 : i + 2] == "7":
            self.saved = (self.row, self.col)
            return 2
        if ch == "\x1b" and text[i + 1 : i + 2] == "8":
            self.move(*self.saved)
            return 2
        if ch == "\r":
            self.col = 0
        elif ch == "\n":
            self.linefeed()
        elif ch == "\b":
            self.col = max(self.col - 1, 0)
        elif ch >= " " and ch != "\x1b":
            self.put(ch)
        return 1

    def lines(self):
        return ["".join(r).rstrip() for r in self.grid]


def screen_at(path, moment=None):
    with open(path) as f:
        header = json.loads(f.readline())
        screen = Screen(header["height"], header["width"])
        for line in f:
            t, kind, data = json.loads(line)
            if moment is not None and t > moment:
                break
            if kind == "o":
                screen.feed(data)
    return screen


BLOCK_LINE = re.compile(r"^(xcom 2\d{7}T\d{6}-[0-9a-f]{4} |jobs  \d+ done|MACHINE  STATE)")


def violations(path):
    """Moments at which a line of the status block stood where the command writes.

    After every write, no row inside the scroll region may hold a line of the
    block, and once the region is given back no row may. The block's own rows
    are outside the region while it is pinned, and gone after.
    """
    found = []
    with open(path) as f:
        header = json.loads(f.readline())
        screen = Screen(header["height"], header["width"])
        for line in f:
            t, kind, data = json.loads(line)
            if kind != "o":
                continue
            screen.feed(data)
            for row, text in enumerate(screen.lines()):
                inside = screen.top <= row <= screen.bottom
                if inside and BLOCK_LINE.match(text):
                    found.append((t, row, text))
    return found


def main():
    if len(sys.argv) > 2 and sys.argv[2] == "--check":
        bad = violations(sys.argv[1])
        for t, row, text in bad[:10]:
            print(f"{t:.3f}s row {row}: {text}")
        print(f"{len(bad)} violations")
        sys.exit(1 if bad else 0)
    moment = float(sys.argv[2]) if len(sys.argv) > 2 else None
    print("\n".join(screen_at(sys.argv[1], moment).lines()))


if __name__ == "__main__":
    main()
