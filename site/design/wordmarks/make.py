#!/usr/bin/env python3
"""Draw product wordmarks as SVG symbols from Source Serif 4.

    python3 make.py SourceSerif4Variable-Roman.ttf

Needs fontTools and Adobe's variable TTF (github.com/adobe-fonts/source-serif, release/VAR).
Every wordmark has the same construction: the name in Source Serif 4 at opsz 60, weight
600, with one stroke of one letter removed and redrawn as a line in the product accent.
The line stays inside that letter's box and passes under the letter's main stroke through
a masked gap. Its weight comes from --wm-thread-w, so small sizes can set it heavier.
"""

import sys
from pathlib import Path

from fontTools.pens.recordingPen import DecomposingRecordingPen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

HERE = Path(__file__).resolve().parent
TOP, BOTTOM, PAD, GAP, TRACK = -738, 14, 8, 44, -10

# letter index in the name; contours dropped from it; the main stroke the line passes under;
# the line, in font units of that letter (y up); the clip box (x0, y0, x1, y1).
PRODUCTS = {
    # The c is one contour, so its lower terminal cannot be dropped whole. `cut` is a box, in the
    # letter's font units, whose ink is masked away; the line replaces what it removed. The line
    # starts under the arm that is left and leaves through the c's mouth, to the box's edge.
    "xcom": dict(letter=1, drop=(), cut=(236, -20, 440, 140), under=(196, -13, 236, 47), line=((206, 4), (418, 98)), box=(36, -20, 418, 140)),
}


def contours(glyphs, name):
    pen = DecomposingRecordingPen(glyphs)
    glyphs[name].draw(pen)
    out, cur = [], []
    for op, args in pen.value:
        cur.append((op, args))
        if op in ("closePath", "endPath"):
            out.append(cur)
            cur = []
    return out


def svg_path(ops, dx):
    pen = SVGPathPen(None)
    for op, args in ops:
        getattr(pen, op)(*[(x + dx, -y) for x, y in args])
    return pen.getCommands()


def points(ops):
    return [p for _, args in ops for p in args]


def cut_markup(name, cut_ink, cut_box, vb, r):
    """The letter's ink with `cut_box` masked away, or nothing when the letter has no cut."""
    if cut_ink is None:
        return ""
    return (
        f'<mask id="wm-{name}-cut" maskUnits="userSpaceOnUse" x="{r(vb[0])}" y="{r(vb[1])}" width="{r(vb[2])}" height="{r(vb[3])}">'
        f'<rect x="{r(vb[0])}" y="{r(vb[1])}" width="{r(vb[2])}" height="{r(vb[3])}" fill="#fff"/>'
        f'<rect x="{r(cut_box[0])}" y="{r(-cut_box[3])}" width="{r(cut_box[2] - cut_box[0])}" height="{r(cut_box[3] - cut_box[1])}" fill="#000"/></mask>'
        f'<path fill="currentColor" mask="url(#wm-{name}-cut)" d="{cut_ink}"/>'
    )


def symbol(font, name, spec):
    glyphs, cmap = font.getGlyphSet(), font.getBestCmap()
    ink, x, cut_ink, cut_box = [], 0, None, None
    for i, ch in enumerate(name):
        gname = cmap[ord(ch)]
        cs = contours(glyphs, gname)
        if i == spec["letter"]:
            line, box = spec["line"], spec["box"]
            u = spec["under"]
            under = (svg_path(cs[u], x) if isinstance(u, int) else
                     f"M{u[0] + x} {-u[1]}H{u[2] + x}V{-u[3]}H{u[0] + x}Z")
            lx, box = x, (box[0] + x, box[1], box[2] + x, box[3])
            cs = [c for k, c in enumerate(cs) if k not in spec["drop"]]
            if "cut" in spec:
                cut_ink, cut_box = " ".join(svg_path(c, x) for c in cs), spec["cut"]
                cut_box = (cut_box[0] + x, cut_box[1], cut_box[2] + x, cut_box[3])
                cs = []
        ink.extend(svg_path(c, x) for c in cs)
        x += glyphs[gname].width + TRACK
    width = x - TRACK
    (ax, ay), (bx, by) = line
    vb = (-PAD, TOP - PAD, width + 2 * PAD, BOTTOM - TOP + 2 * PAD)
    r = lambda v: f"{v:.1f}"
    vbs = " ".join(r(v) for v in vb)
    return (
        f'<symbol id="wm-{name}" viewBox="{vbs}">'
        f'<defs><clipPath id="wm-{name}-box"><rect x="{r(box[0])}" y="{r(-box[3])}" width="{r(box[2] - box[0])}" height="{r(box[3] - box[1])}"/></clipPath>'
        f'<mask id="wm-{name}-gap" maskUnits="userSpaceOnUse" x="{r(vb[0])}" y="{r(vb[1])}" width="{r(vb[2])}" height="{r(vb[3])}">'
        f'<rect x="{r(vb[0])}" y="{r(vb[1])}" width="{r(vb[2])}" height="{r(vb[3])}" fill="#fff"/>'
        f'<path d="{under}" fill="#000" stroke="#000" stroke-width="{GAP}" stroke-linejoin="round"/></mask></defs>'
        f'<path fill="currentColor" d="{" ".join(ink)}"/>'
        + cut_markup(name, cut_ink, cut_box, vb, r) +
        f'<g clip-path="url(#wm-{name}-box)"><line x1="{r(ax + lx)}" y1="{r(-ay)}" x2="{r(bx + lx)}" y2="{r(-by)}" '
        f'mask="url(#wm-{name}-gap)" style="stroke:var(--accent-thread);stroke-width:var(--wm-thread-w, 40px)"/></g></symbol>\n'
    ), f"0 0 {r(vb[2])} {r(vb[3])}"


def main():
    font = instantiateVariableFont(TTFont(sys.argv[1]), {"wght": 600, "opsz": 60})
    for name, spec in PRODUCTS.items():
        text, outer = symbol(font, name, spec)
        text = __import__("re").sub(r"(\d+\.\d)\d+", r"\1", text)
        (HERE / f"{name}.svg").write_text(f"<!-- outer viewBox: {outer} -->\n{text}")
        print(name, outer)


if __name__ == "__main__":
    main()
