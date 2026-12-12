# x-series design system

The design system behind the x-series sites. This copy serves the xcom release page.

| File | Holds |
|---|---|
| `tokens/` | The source, DTCG 2025.10: `core.json` and one file per product. See `tokens/README.md` |
| `build.py` | Writes hex values, the CSS token block, the pictures; exits 1 on a failed check |
| `pictures/` | The image system: library, sources, built SVGs. See `pictures/README.md` |
| `wordmarks/` | One SVG symbol per product, drawn by `make.py` |
| `system.css` | Custom properties and plain CSS |
| `fonts/` | WOFF2 files and the three OFL texts |

To change a value, edit a file in `tokens/`, run `python3 site/design/build.py`, then run `build.py --check`. The check exits 0 when the files are current and every pair passes.

## Reader and job

A developer on a laptop or a phone, deciding in a minute whether a tool fits their work and then getting it running. A page states what the tool does well, shows how it works in pictures, and gives the next step.

## Type

Source Serif 4 sets all display and body text. Its optical-size axis (8–60, `font-optical-sizing: auto`) does the display/text split. Source Sans 3 sets controls, labels and table heads only. Source Code Pro sets code. Butterick: pair within one family or with clear contrast. One Adobe family with shared proportions cannot produce the near-miss of the first prototype.

**Italic** is for emphasis and the titles of works, in running text and captions only. Headings, titles, the hero and the wordmark are never italic. Size, weight and optical size give their rank. Do not use all-capital labels.

Prose uses old-style figures. Tables use `lnum tnum`.

**Utopia scale.** At a 360 px viewport the base is 18 px and the ratio is 1.2. At a 1440 px viewport the base is 20 px and the ratio is 1.333.

| Step | −1 | 0 | 1 | 2 | 3 | 4 | 5 |
|---|---|---|---|---|---|---|---|
| px at 360 | 15.0 | 18.0 | 21.6 | 25.9 | 31.1 | 37.3 | 44.8 |
| px at 1440 | 15.0 | 20.0 | 26.7 | 35.5 | 47.4 | 63.1 | 84.2 |

Step −2 shrinks as the viewport grows and is not for text. Space steps are the base times 0.25–6.

The measure is 29.5 em, which measured 66 characters per line at 1440 px (Bringhurst's ideal). Figures and tables break out to a 56 rem column. Prose never breaks out.

**Editorial, not newspaper.** The page follows long-read web articles: one headline, a deck, a byline and a calm centre column. There are no mastheads or column furniture. Space separates the sections, not rules.

## Colour

The palette has twelve warm greys (hue 80), one accent and green, amber and red for signals. Each ramp has twelve OKLCH steps in the Radix roles: grounds 1–2, interactive 3–5, borders 6–8, solids 9–10 and text 11–12. Dark is a warm charcoal with its own steps, not an inversion.

**Accent: one hue for each product.** A product's accent is the colour of the thing its pictures follow. xcom's is process cyan, hue 209: the placed process. A hue sits at least 40° from every other product's accent and from the signal hues (green 152, amber 75, red 27), so an accent never reads as a status. Red was rejected for any accent: on a page region it reads as a correction mark and it collides with the danger colour.

WCAG 2.2 ratios from `build.py`, for the xcom product:

| Pair | Light | Dark | Bar |
|---|---|---|---|
| Body text on canvas | 15.59 | 15.21 | 7 |
| Muted text on canvas | 6.38 | 9.27 | 4.5 |
| Link on canvas | 6.50 | 9.55 | 4.5 |
| Button label on accent | 6.50 | 4.73 | 4.5 |
| Focus ring, thread | 6.50 | 9.55 | 3 |
| Control edge | 4.04 | 4.26 | 3 |
| Success, warning, danger on tint | 5.93, 5.55, 5.89 | 8.99, 9.54, 8.04 | 4.5 |

`build.py` prints all sixteen pairs for every product.

## Wordmark

Each wordmark is the product name set in Source Serif 4 (opsz 60, weight 600) as outlines, with one stroke of one letter redrawn in `accent.thread`. The stroke is clipped flat, stays inside its letter's box and passes under the letter's main stroke through a masked gap. xcom redraws the lower terminal of the c as a straight line that leaves through the c's mouth. Clear space is the x-height. The minimum height is 20 px. The line is 40 units, or 56 units at 32 px and below (`.wordmark--small`), so it stays visible in the nav and the footer.

## Images and products

Pictures are built from a 20-object library by `build.py` and read the same tokens as the page; `pictures/README.md` has the rules. The tokens split into a core layer shared by every product and a product layer (accent, wordmark, name); `tokens/README.md` has the rules for adding a product. The umbrella brand's name is not decided.

## Components and motion

Nav: below 48 rem the links take a second, sideways-scrolling row that fades at the edge while more follow. No link is hidden.

There is one authored motion: the thread draws back to the page in 900 ms with a 60 ms stagger, on `cubic-bezier(0.16, 1, 0.3, 1)`, using `transform` only. Under reduced motion the threads are already drawn. Hover takes 160 ms and press takes 100 ms. The focus ring is 2 px with a 3 px offset.

## Deviations

- The fonts are the Fontsource Latin subsets, unchanged. Further subsetting needs Brotli, which is not installed. The serif italic has no opsz axis, because italic appears only at text sizes. This saves 77 KB. The fonts total 220 KB.
- The DTCG resolver module is not used. The themes are sibling groups.

## Sources

Butterick, *Practical Typography*, "Mixing fonts"; utopia.fyi; Bringhurst, *The Elements of Typographic Style* §2.1.2; Radix Colors, "Understanding the scale"; Agrawala et al., "Designing Effective Step-by-Step Assembly Instructions", SIGGRAPH 2003; Neurath, *International Picture Language* (1936); WCAG 2.2; DTCG format 2025.10.
