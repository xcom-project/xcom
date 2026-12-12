#!/usr/bin/env python3
"""Fill index.html's generated parts: the xcom wordmark, the picture library symbols and the pictures.

    python3 site/build_page.py          write index.html
    python3 site/build_page.py --check  change nothing; exit 1 if index.html is stale

It reuses design/build.py and design/pictures.py unchanged, so the pictures on the page are the
same ones the design build checks. Run design/build.py first.
"""

import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / "design"))

import build  # noqa: E402  (path set above)
import pictures  # noqa: E402

PAGE = HERE / "index.html"
PICTURES = ["xcom-pool", "xcom-promise", "xcom-flow-1", "xcom-flow-2", "xcom-flow-3", "xcom-flow-4"]


def generated_blocks():
    core, products, _ = build.load()
    merged = {pid: build.merge(core, layer) for pid, layer in products.items()}
    default = next(iter(merged))
    inline, _, problems, _ = pictures.build(merged[default], ({p: build.colors(m) for p, m in merged.items()}, build.contrast))
    if problems:
        sys.exit("build_page.py: the design build has problems; run design/build.py.\n  " + "\n  ".join(problems))
    wordmark = (build.WORDMARKS / "xcom.svg").read_text().split("\n", 1)[1].strip()
    blocks = {"symbols": "\n".join([wordmark, pictures.library_symbols(merged[default])])}
    blocks.update({f"picture:{name}": inline[name] for name in PICTURES})
    return blocks


def main():
    html = PAGE.read_text()
    new = build.fill_markers(html, generated_blocks())
    if "--check" in sys.argv[1:]:
        if new != html:
            print("build_page.py --check: index.html is stale. Run python3 site/build_page.py.")
        sys.exit(1 if new != html else 0)
    PAGE.write_text(new)


if __name__ == "__main__":
    main()
