# Image system

Every picture on the site is assembled from `library.svg` by `../build.py`. A picture reads the theme tokens, so dark mode and each product's accent reach it without a redraw.

## Rules

The composition rules follow assembly instructions (Agrawala et al., SIGGRAPH 2003) and Isotype:

1. The finished picture comes first. The hero shows the pool of machines at work before any step.
2. Each frame shows one action and carries its step number. The caption states the action in one sentence.
3. Objects are front-on.
4. An arrow shows movement only and must name it in `data-motion`. The build checks this.
5. Placed work is the blue thread, with a knot at each end. A frame has one active thread (`p-thread`); other threads are `p-thread-quiet`. The build checks this.
6. A label is two words at most and sits under its object. The build checks this.

## Grid, strokes and type

| Frame | viewBox | Shown at | Label |
|---|---|---|---|
| `step` | 320 × 320 (40 × 40 grid units) | 206–320 px: four across in the wide column, two from 48 rem, one on a phone | 20 units, 12.9–20 px |
| `figure` | 480 × 320 (60 × 40) | 288–672 px: hero and figures | 20 units, 12–28 px |

- Every position and size is a multiple of the 8-unit grid.
- Strokes use `vector-effect: non-scaling-stroke`. Their weights in `core.json` `picture.stroke` are rendered pixels: line 2, detail 1.25, text 2.5, heading 4, thread 3, quiet thread 1.5 and arrow 2.5. A line therefore keeps its weight at every display size.
- Labels and step numbers are Source Sans 3 and scale with the frame. The build fails if a label would render under 12 px at the frame's minimum width. If a picture cannot meet that limit, its words go in the caption.

## Each picture

- **Title and alt text.** The source sets `data-title` and `data-alt`. The output carries `role="img"`, `<title>` and `<desc>`. The build fails if either is empty.
- **Dark mode.** Colour comes only from the picture classes, which read the theme roles. The build rejects a `fill`, `stroke`, `style` or `color` attribute in a source, so a picture cannot carry a fixed colour. Standalone files carry both themes and switch on `prefers-color-scheme`.
- **Reduced motion.** The only motion is the thread wipe, a `transform` on each thread group, run once when the frame scrolls into view. With reduced motion, the threads are drawn from the start. The build rejects animation elements.
- **Contrast.** Outlines, text lines, threads and region edges must reach 3:1 against their ground, and labels 4.5:1. The build checks this in both themes for every product.

## Primitives and objects

The drawing has two levels.

| Level | Where | Built from |
|---|---|---|
| Primitive | `PRIMITIVES` in `../pictures.py`, used as `x:<name>` | Nothing. A primitive is the smallest drawn part |
| Object | One `<symbol>` in `library.svg` | Primitives only |
| Picture | `src/<name>.svg` | Objects (`<use>`) and primitives |

The ten primitives:

| Primitive | Draws |
|---|---|
| `stroke` | An open line |
| `shape` | A closed outline |
| `box` | A box with a token corner radius |
| `text-line` | A line of text |
| `ring` | A circle |
| `knot` | A thread end |
| `thread` | A citation line with its knots |
| `arrowhead` | An arrowhead |
| `label` | A word or two |
| `numeral` | A step number |

Geometry attributes take numbers. Every other attribute takes a token name, such as `weight="detail"` or `radius="region"`. As a result, a primitive cannot carry a colour or a line weight of its own. The build rejects a raw SVG shape at every level. `pictures.py` lists each primitive's attributes.

**When a new primitive is allowed.** Only when no composition of the existing primitives can show the thing. That is the case when the drawing needs one of these:
- a geometry that no primitive takes, such as an ellipse or a glyph;
- a fill or line that the token names do not offer.

Needing more of the existing primitives is never a reason. The request must show the failed composition, and the design-system owner decides. `PRIMITIVES_VERSION` in `pictures.py` sets the version:
- A new primitive raises the minor version.
- A change to what an existing primitive draws or accepts raises the major version. Every object is then re-checked, and `data-primitives` on `library.svg` is raised to match. The build fails while the major versions differ.

Name the version in the commit message.

**When a new object is allowed.** When a picture needs a thing that the library cannot place. The new object enters as `data-status="candidate"`. It becomes `stable` after it appears in a published picture in both themes. The checklist follows; the build checks every item marked *checked*:

1. Built from primitives only, so its strokes, fills and colours come from tokens (*checked*).
2. Its viewBox is a multiple of the 8-unit grid (*checked*).
3. It is seen front-on and carries no words (no words: *checked*).
4. Its `data-name` has one or two words (*checked*), and its id is lowercase with hyphens.
5. Its `data-alt` is not empty (*checked*).
6. Its `data-min` gives the smallest rendered width in px. A picture that draws the object smaller fails (*checked*).
7. Dark mode: each class it uses meets its contrast bar in both themes of every product (*checked*).
8. A page that shows the library lists the object. Every object is in `library.svg`, which `build.py` reads.

**Naming and layout.**
- Primitives: one lowercase noun, hyphenated if it has two words (`text-line`).
- Object ids: the reader's word for the thing (`search-box`, `citation-chip`). `library.svg` keeps the objects in groups, in this order:
  1. Document parts
  2. Documents
  3. Devices and tools
  4. The citation
  5. Instruction marks
- Picture sources: `src/<surface>-<n>.svg` (`flow-3`), built to `out/` under the same name.

## Add a picture

1. Write `src/<name>.svg`. Its root carries `data-frame`, `data-title` and `data-alt`, plus `data-step` if the picture is a step. Place library objects with `<use href="#page" x y width height/>`. Draw regions, outlines and threads with the picture classes.
2. Run `python3 site/design/build.py`. The build writes `out/<name>.svg` as a standalone file. It also writes an inline copy between the `<!-- picture:<name>:begin -->` markers in a page that has them; `../build_page.py` does this for the release page.
3. When the build fails, it names the source, the rule and the fix.
