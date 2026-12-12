"""Assemble pictures from primitives and objects, and check them against the rules.

build.py calls build(); run `python3 site/design/build.py` rather than this file.

Two levels, in pictures/library.svg and pictures/src/:

- A primitive (x:stroke, x:box, ...) is the smallest drawn part. PRIMITIVES below defines
  each one: its attributes, the token names they accept, and the SVG it expands to.
- An object is a <symbol> in library.svg built only from primitives.
- A picture source places objects with <use> and adds primitives (regions, threads, labels).
  Its root carries data-frame (step | figure), data-title, data-alt and, for a step,
  data-step. Raw SVG shapes are rejected at every level.

Output: pictures/out/<name>.svg, standalone with its own light and dark styles, and an inline
copy for the specimen that reads the page's custom properties and its lib- symbols.
"""

import re
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent / "pictures"
NS, XNS = "http://www.w3.org/2000/svg", "urn:x-series:pictures"
ET.register_namespace("", NS)
ET.register_namespace("x", XNS)
Q = lambda tag: f"{{{NS}}}{tag}"

# Major.minor. A new primitive bumps the minor; changing what an existing primitive draws or
# accepts bumps the major, and library.svg must then be re-checked and its data-primitives raised.
PRIMITIVES_VERSION = "1.0"

ROLES = ["text.default", "text.muted", "bg.canvas", "bg.subtle", "border.control",
         "accent.thread", "accent.interactive-hover", "accent.text"]

PAIRS = [
    ("text.default", "bg.canvas", 3.0, "object outlines"),
    ("text.default", "bg.subtle", 3.0, "arrows on the frame ground"),
    ("text.muted", "bg.canvas", 3.0, "text lines on paper"),
    ("border.control", "bg.canvas", 3.0, "details, outlines, quiet threads"),
    ("accent.thread", "bg.canvas", 3.0, "thread on paper"),
    ("accent.thread", "bg.subtle", 3.0, "thread on the frame ground"),
    ("accent.thread", "accent.interactive-hover", 3.0, "thread and region edge on the region tint"),
    ("accent.text", "accent.interactive-hover", 3.0, "chip line on the chip"),
    ("text.muted", "bg.subtle", 4.5, "labels"),
]

SHAPE_RULES = """\
.p-line, .p-paper, .p-detail, .p-dotted, .p-outline, .p-text, .p-head, .p-region, .p-thread, .p-thread-quiet,
.p-chip, .p-chip-text, .p-arrow { vector-effect: non-scaling-stroke; stroke-linecap: round; stroke-linejoin: round; }
.p-ground { fill: var(--bg-subtle); }
.p-line { fill: none; stroke: var(--text-default); stroke-width: var(--pic-line); }
.p-paper { fill: var(--bg-canvas); }
.p-detail { fill: none; stroke: var(--border-control); stroke-width: var(--pic-detail); }
.p-dotted { fill: none; stroke: var(--border-control); stroke-width: var(--pic-detail); stroke-dasharray: 2 5; }
.p-outline { fill: none; stroke: var(--border-control); stroke-width: var(--pic-detail); stroke-dasharray: 4 4; }
.p-text { fill: none; stroke: var(--text-muted); stroke-width: var(--pic-text); }
.p-head { fill: none; stroke: var(--text-default); stroke-width: var(--pic-heading); }
.p-region { fill: var(--accent-interactive-hover); stroke: var(--accent-thread); stroke-width: var(--pic-detail); }
.p-thread { fill: none; stroke: var(--accent-thread); stroke-width: var(--pic-thread); }
.p-thread-quiet { fill: none; stroke: var(--border-control); stroke-width: var(--pic-thread-quiet); }
.p-knot { fill: var(--accent-thread); }
.p-knot-quiet { fill: var(--border-control); }
.p-chip { fill: var(--accent-interactive-hover); stroke: none; }
.p-chip-text { fill: none; stroke: var(--accent-text); stroke-width: var(--pic-text); }
.p-arrow { fill: none; stroke: var(--text-default); stroke-width: var(--pic-arrow); }
.p-label { font-family: "Source Sans 3", system-ui, sans-serif; font-weight: 500; fill: var(--text-muted); }
.p-step { font-family: "Source Sans 3", system-ui, sans-serif; font-weight: 600; fill: var(--text-default); font-variant-numeric: lining-nums; }
"""

STROKE_CLASS = {"line": "p-line", "detail": "p-detail", "dotted": "p-dotted", "text": "p-text",
                "heading": "p-head", "arrow": "p-arrow", "chip": "p-chip-text"}
FILL_CLASS = {"none": None, "paper": "p-paper", "region": None, "chip": "p-chip"}
EDGE_CLASS = {"none": None, "line": "p-line", "detail": "p-detail", "outline": "p-outline", "region": "p-region"}

# name: (required attributes, {attribute: allowed token names}, defaults, what it draws).
# Geometry attributes take numbers in the parent's viewBox units; every other attribute
# takes one of the listed names, so a primitive cannot carry a colour or a weight of its own.
PRIMITIVES = {
    "stroke": (("d",), {"weight": STROKE_CLASS}, {"weight": "line"}, "An open line or curve"),
    "shape": (("d",), {}, {}, "A closed outline on paper, for silhouettes a box cannot draw"),
    "box": (("x", "y", "w", "h"), {"radius": ("object", "region", "grid", "chip", "pill", "none"),
                                   "fill": FILL_CLASS, "edge": EDGE_CLASS},
            {"radius": "none", "fill": "none", "edge": "none"}, "A rectangle with a token corner radius"),
    "text-line": (("x", "y", "w"), {"weight": ("text", "heading", "chip")}, {"weight": "text"}, "One line of text"),
    "ring": (("cx", "cy", "r"), {"weight": ("line", "detail")}, {"weight": "line"}, "A circle outline"),
    "knot": (("cx", "cy"), {"kind": ("active", "quiet")}, {"kind": "active"}, "The dot at a thread end"),
    "thread": (("d",), {"kind": ("active", "quiet"), "knots": ("both", "start", "end", "none")},
               {"kind": "active", "knots": "both"}, "A citation line, with its knots"),
    "arrowhead": (("x", "y"), {"dir": ("right", "left", "up", "down")}, {"dir": "right"}, "The head of a movement arrow"),
    "label": (("x", "y"), {}, {}, "Up to two words in Source Sans 3, centred on x"),
    "numeral": (("x", "y"), {}, {}, "A step number in Source Sans 3 600"),
}
GEOMETRY = {"x", "y", "w", "h", "cx", "cy", "r", "d", "rotate"}
OBJECT_ONLY_FORBIDDEN = {"label"}
FORBIDDEN_TAGS = {"animate", "animateTransform", "animateMotion", "set", "image", "style", "script"}


@dataclass
class Draw:
    """What a primitive needs to expand: token values and the frame's label size."""
    tokens: dict
    label: float = 20
    step: float = 36
    threads: list = field(default_factory=list)

    def radius(self, name, h):
        if name == "pill":
            return h / 2
        if name == "none":
            return 0
        return self.tokens["picture"]["radius"][name]["$value"]["value"]

    def knot(self, kind):
        return self.tokens["picture"]["knot"][kind]["$value"]["value"]


def stroke_vars(tokens):
    return [f"  --pic-{k}: {v['$value']['value']}{v['$value']['unit']};"
            for k, v in tokens["picture"]["stroke"].items() if not k.startswith("$")]


def local(el):
    return el.tag.split("}")[-1]


def attrs(el):
    name = local(el)
    _, _, defaults, _ = PRIMITIVES[name]
    return {**defaults, **{k: v for k, v in el.attrib.items()}}


def svg_el(tag, a):
    """An SVG element; a "rotate" entry ("angle cx cy") becomes its transform."""
    a = {k: v for k, v in a.items() if v is not None}
    if "rotate" in a:
        a["transform"] = f"rotate({a.pop('rotate')})"
    return ET.Element(Q(tag), a)


def classes(*names):
    return " ".join(n for n in names if n) or None


def expand_box(a, draw):
    h = float(a["h"])
    fill = "p-region" if a["fill"] == "region" else FILL_CLASS[a["fill"]]
    edge = None if a["edge"] == "region" and fill == "p-region" else EDGE_CLASS[a["edge"]]
    if a["edge"] == "region" and fill != "p-region":
        edge = "p-region"
    r = draw.radius(a["radius"], h)
    return [svg_el("rect", {"class": classes(fill, edge), "x": a["x"], "y": a["y"], "width": a["w"], "height": a["h"],
                            "rx": f"{r:g}" if r else None, "rotate": a.get("rotate")})]


def thread_ends(d):
    nums = [float(n) for n in re.findall(r"-?\d+(?:\.\d+)?", d)]
    return (nums[0], nums[1]), (nums[-2], nums[-1])


def expand_thread(a, draw):
    quiet = a["kind"] == "quiet"
    out = [svg_el("path", {"class": "p-thread-quiet" if quiet else "p-thread", "d": a["d"]})]
    start, end = thread_ends(a["d"])
    for point, want in ((start, ("both", "start")), (end, ("both", "end"))):
        if a["knots"] in want:
            out.append(svg_el("circle", {"class": "p-knot-quiet" if quiet else "p-knot",
                                         "cx": f"{point[0]:g}", "cy": f"{point[1]:g}", "r": f"{draw.knot(a['kind']):g}"}))
    return out


def expand_arrowhead(a, _draw):
    x, y = float(a["x"]), float(a["y"])
    dx, dy = {"right": (-9, 0), "left": (9, 0), "down": (0, -9), "up": (0, 9)}[a["dir"]]
    px, py = (0, 6) if dx else (6, 0)
    d = f"M{x + dx - px:g} {y + dy - py:g}L{x:g} {y:g}L{x + dx + px:g} {y + dy + py:g}"
    return [svg_el("path", {"class": "p-arrow", "d": d})]


def expand_text(el, draw):
    a, numeral = attrs(el), local(el) == "numeral"
    t = svg_el("text", {"class": "p-step" if numeral else "p-label", "x": a["x"], "y": a["y"],
                        "font-size": f"{draw.step if numeral else draw.label:g}",
                        "text-anchor": None if numeral else "middle"})
    t.text = el.text
    return [t]


def expand(el, draw):
    """One primitive element -> its SVG elements."""
    name, a = local(el), attrs(el)
    if name == "stroke":
        return [svg_el("path", {"class": STROKE_CLASS[a["weight"]], "d": a["d"], "rotate": a.get("rotate")})]
    if name == "shape":
        return [svg_el("path", {"class": "p-paper p-line", "d": a["d"], "rotate": a.get("rotate")})]
    if name == "box":
        return expand_box(a, draw)
    if name == "text-line":
        x, y, w = (float(a[k]) for k in ("x", "y", "w"))
        cls = {"text": "p-text", "heading": "p-head", "chip": "p-chip-text"}[a["weight"]]
        return [svg_el("path", {"class": cls, "d": f"M{x:g} {y:g}H{x + w:g}", "rotate": a.get("rotate")})]
    if name == "ring":
        return [svg_el("circle", {"class": STROKE_CLASS[a["weight"]], "cx": a["cx"], "cy": a["cy"], "r": a["r"]})]
    if name == "knot":
        return [svg_el("circle", {"class": "p-knot" if a["kind"] == "active" else "p-knot-quiet",
                                  "cx": a["cx"], "cy": a["cy"], "r": f"{draw.knot(a['kind']):g}"})]
    if name == "thread":
        return expand_thread(a, draw)
    if name == "arrowhead":
        return expand_arrowhead(a, draw)
    return expand_text(el, draw)


def primitive_errors(where, el):
    """Problems with one element that should be a primitive."""
    if el.tag.split("}")[0].lstrip("{") != XNS:
        return [f"{where}: <{local(el)}> is a raw SVG element. Draw with primitives (x:stroke, x:box, ...)."]
    name = local(el)
    if name not in PRIMITIVES:
        return [f"{where}: x:{name} is not a primitive. The primitives are {', '.join(PRIMITIVES)}."]
    required, enums, _, _ = PRIMITIVES[name]
    errors = [f"{where}: x:{name} needs {r}." for r in required if r not in el.attrib]
    for key, value in el.attrib.items():
        if key in enums and value not in enums[key]:
            errors.append(f"{where}: x:{name} {key}={value!r}; use one of {', '.join(enums[key])}.")
        elif key not in enums and key not in GEOMETRY:
            errors.append(f"{where}: x:{name} does not take {key}. Colour and weight come from token names.")
    if name == "label" and len((el.text or "").split()) > 2:
        errors.append(f"{where}: label {el.text!r} is over two words. Put the sentence in the caption.")
    return errors


def object_errors(sym):
    """Checks for one library object: metadata, grid, and primitives only."""
    sid = sym.get("id")
    errors = []
    name = sym.get("data-name") or ""
    if not 1 <= len(name.split()) <= 2:
        errors.append(f"object #{sid}: data-name {name!r} must be one or two words.")
    if not (sym.get("data-alt") or "").strip():
        errors.append(f"object #{sid}: data-alt is empty. Every object needs alt text.")
    if not (sym.get("data-min") or "").isdigit():
        errors.append(f"object #{sid}: data-min must give the smallest rendered width in px.")
    if sym.get("data-status") not in ("candidate", "stable"):
        errors.append(f"object #{sid}: data-status must be candidate or stable.")
    vb = [float(v) for v in (sym.get("viewBox") or "0 0 0 0").split()]
    if any(v % 8 for v in vb):
        errors.append(f"object #{sid}: viewBox {sym.get('viewBox')} is off the 8-unit grid.")
    for el in sym:
        errors += primitive_errors(f"object #{sid}", el)
        if local(el) in OBJECT_ONLY_FORBIDDEN:
            errors.append(f"object #{sid}: objects carry no words; put x:{local(el)} in the picture, not the object.")
    return errors


def library():
    root = ET.parse(HERE / "library.svg").getroot()
    return root, {s.get("id"): s for s in root.iter(Q("symbol"))}


def library_errors():
    root, lib = library()
    declared = root.get("data-primitives", "")
    errors = []
    if declared.split(".")[0] != PRIMITIVES_VERSION.split(".")[0]:
        errors.append(f"library.svg is written for primitives {declared!r}; pictures.py defines "
                      f"{PRIMITIVES_VERSION}. Re-check every object, then raise data-primitives.")
    for sym in lib.values():
        errors += object_errors(sym)
    return errors


def expanded_symbol(sym, draw):
    """An object's symbol with its primitives expanded; the caller sets the id."""
    out = svg_el("symbol", {k: v for k, v in sym.attrib.items() if not k.startswith("data-")})
    for el in sym:
        out.extend(expand(el, draw))
    return out


def frame_spec(tokens, name):
    f = tokens["picture"]["frame"][name]
    val = lambda k: f[k]["$value"]["value"]
    label = tokens["picture"]["label"]
    return {"w": val("width"), "h": val("height"), "min": val("min-render"),
            "label": label[name]["$value"]["value"], "step": label["step-number"]["$value"]["value"],
            "min_px": label["min-px"]["$value"]["value"]}


@dataclass
class Job:
    """One picture being rendered: its source text, frame spec and the shared inputs."""
    name: str
    source: str
    spec: dict
    lib: dict
    tokens: dict
    colors: dict

    def root(self):
        return ET.fromstring(self.source)

    def draw(self):
        return Draw(self.tokens, self.spec["label"], self.spec["step"])


def use_errors(job, el):
    ref = (el.get("href") or "").lstrip("#")
    if ref not in job.lib:
        return [f"{job.name}: <use href='#{ref}'> is not an object in pictures/library.svg."]
    errors = []
    if ref == "arrow" and not el.get("data-motion"):
        errors.append(f"{job.name}: an arrow needs data-motion naming the movement. Arrows show movement only.")
    rendered = float(el.get("width", 0)) * job.spec["min"] / job.spec["w"]
    floor = int(job.lib[ref].get("data-min") or 0)
    if rendered < floor:
        errors.append(f"{job.name}: #{ref} renders {rendered:.0f} px wide at the frame's minimum; the object's "
                      f"floor is {floor} px. Draw it larger or leave it out.")
    return errors


def check_source(job):
    root, spec = job.root(), job.spec
    errors = [f"{job.name}: {a} is empty. Every picture needs a title and alt text."
              for a in ("data-title", "data-alt") if not (root.get(a) or "").strip()]
    active = 0
    for el in root:
        if el.tag == Q("use"):
            errors += use_errors(job, el)
            continue
        errors += primitive_errors(job.name, el)
        active += local(el) == "thread" and el.get("kind", "active") == "active"
    for el in root.iter():
        if local(el) in FORBIDDEN_TAGS:
            errors.append(f"{job.name}: <{local(el)}> is not allowed. Motion is the page's thread wipe.")
    if active > 1:
        errors.append(f"{job.name}: {active} active threads. One accent per frame: make the others kind=\"quiet\".")
    for size, what in ((spec["label"], "label"), (spec["step"], "step number")):
        rendered = size * spec["min"] / spec["w"]
        if rendered < spec["min_px"]:
            errors.append(f"{job.name}: {what} renders at {rendered:.1f} px at the frame's minimum width; "
                          f"the floor is {spec['min_px']} px. Raise picture.label in tokens.")
    return errors


def wipe_group(index, parts):
    """Wrap a thread's elements so the page can draw it from its first point to its last."""
    start, end = thread_ends(parts[0].get("d"))
    g = svg_el("g", {"class": "p-wipe", "style": f"--i:{index};transform-origin:{'100%' if start[0] > end[0] else '0%'} 50%"})
    g.extend(parts)
    return g


def assemble(job, prefix):
    """The picture body: ground, step number, objects and primitives, threads last."""
    root, spec, draw = job.root(), job.spec, job.draw()
    body = [svg_el("rect", {"class": "p-ground", "width": f"{spec['w']:g}", "height": f"{spec['h']:g}", "rx": "10"})]
    threads = []
    for el in root:
        if el.tag == Q("use"):
            body.append(svg_el("use", {"href": f"#{prefix}{el.get('href').lstrip('#')}",
                                       **{k: el.get(k) for k in ("x", "y", "width", "height")}}))
        elif local(el) == "thread":
            threads.append((el.get("kind", "active") != "active", expand(el, draw)))
        else:
            body.extend(expand(el, draw))
    if root.get("data-step"):
        numeral = ET.Element(f"{{{XNS}}}numeral", {"x": "16", "y": f"{16 + round(spec['step'] * 0.74)}"})
        numeral.text = root.get("data-step")
        body.extend(expand(numeral, draw))
    body.extend(wipe_group(i, parts) for i, (_, parts) in enumerate(sorted(threads, key=lambda t: t[0])))
    return body


def svg_root(job):
    root, spec, pid = job.root(), job.spec, f"pic-{job.name}"
    svg = svg_el("svg", {"viewBox": f"0 0 {spec['w']:g} {spec['h']:g}", "role": "img",
                         "aria-labelledby": f"{pid}-t {pid}-d", "class": "picture"})
    ET.SubElement(svg, Q("title"), {"id": f"{pid}-t"}).text = root.get("data-title")
    ET.SubElement(svg, Q("desc"), {"id": f"{pid}-d"}).text = root.get("data-alt")
    return svg


def standalone_style(job):
    tokens, colors = job.tokens, job.colors
    lines = [":root {", *stroke_vars(tokens)]
    lines += [f"  --{r.replace('.', '-')}: {colors['light'][r]};" for r in ROLES]
    lines += ["}", "@media (prefers-color-scheme: dark) {", "  :root {"]
    lines += [f"    --{r.replace('.', '-')}: {colors['dark'][r]};" for r in ROLES]
    lines += ["  }", "}", SHAPE_RULES]
    return "\n".join(lines)


def serialize(el):
    return ET.tostring(el, encoding="unicode", short_empty_elements=True)


def inline_svg(job):
    """The specimen copy: reads the page's custom properties and its lib- symbols."""
    svg = svg_root(job)
    art = ET.SubElement(svg, Q("g"), {"id": f"pic-{job.name}-art"})
    art.extend(assemble(job, "lib-"))
    return serialize(svg)


def standalone_svg(job):
    """A file that renders on its own, light or dark, with its objects embedded."""
    svg = svg_root(job)
    ET.SubElement(svg, Q("style")).text = standalone_style(job)
    defs = ET.SubElement(svg, Q("defs"))
    used = sorted({(u.get("href") or "").lstrip("#") for u in job.root().iter(Q("use"))})
    for sid in used:
        sym = expanded_symbol(job.lib[sid], job.draw())
        sym.set("id", f"{job.name}-{sid}")
        defs.append(sym)
    svg.extend(assemble(job, f"{job.name}-"))
    return serialize(svg) + "\n"


def contrast_errors(theming):
    colors_by_product, contrast = theming
    errors, rows = [], []
    for product, themes in colors_by_product.items():
        for theme, c in themes.items():
            for fg, bg, bar, what in PAIRS:
                ratio = contrast(c[fg], c[bg])
                rows.append((product, theme, fg, bg, ratio, bar, what))
                if ratio < bar:
                    errors.append(f"pictures, {product} {theme}: {fg} on {bg} is {ratio:.2f}:1, under {bar}:1 ({what}).")
    return errors, rows


def library_symbols(tokens):
    """The library as page-level symbols with ids prefixed lib-, for the specimen."""
    _, lib = library()
    draw = Draw(tokens, 20, tokens["picture"]["label"]["step-number"]["$value"]["value"])
    out = []
    for sid, sym in lib.items():
        expanded = expanded_symbol(sym, draw)
        expanded.set("id", f"lib-{sid}")
        out.append(serialize(expanded))
    return "\n".join(out)


def library_entries():
    """(id, name, viewBox, primitives used, min px, status) for each object."""
    _, lib = library()
    return [(sid, s.get("data-name"), s.get("viewBox"), sorted({local(el) for el in s}),
             s.get("data-min"), s.get("data-status")) for sid, s in lib.items()]


def primitive_rows():
    return [(name, required, {k: list(v) for k, v in enums.items()}, what)
            for name, (required, enums, _, what) in PRIMITIVES.items()]


def build(tokens, theming):
    """Render every source. theming = ({product: {theme: {role: hex}}}, contrast function), default
    product first. Returns ({name: inline svg}, {name: standalone svg}, errors, contrast rows)."""
    colors_by_product, _ = theming
    _, lib = library()
    default_colors = next(iter(colors_by_product.values()))
    inline, alone, errors = {}, {}, library_errors()
    for src in sorted((HERE / "src").glob("*.svg")):
        text = src.read_text()
        frame = ET.fromstring(text).get("data-frame", "")
        if frame not in tokens["picture"]["frame"]:
            errors.append(f"{src.stem}: data-frame={frame!r} is not a frame in tokens picture.frame.")
            continue
        job = Job(src.stem, text, frame_spec(tokens, frame), lib, tokens, default_colors)
        problems = check_source(job)
        errors += problems
        if not problems:
            inline[job.name], alone[job.name] = inline_svg(job), standalone_svg(job)
    errs, rows = contrast_errors(theming)
    return inline, alone, errors + errs, rows
