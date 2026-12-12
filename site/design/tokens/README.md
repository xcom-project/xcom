# Tokens: core and products

xcom is the first product built on this copy of the system. Others can share it. The umbrella brand's name is not decided.

| Layer | File | Holds |
|---|---|---|
| Core | `core.json` | Type, space, layout, neutrals, signal colours, motion, the image system and the theme roles |
| Product | `products/<id>.json` | Accent ramp (12 OKLCH steps per theme), wordmark file and motif, name, status |

`build.py` merges each product over the core. The default product (`core.json` → `products.default`, currently `xcom`) styles `:root`. Any other product applies under `data-product="<id>"`, so one page can show several products. Theme roles that read `palette.<theme>.accent` follow the product. All other roles are the same in every product.

## Add a product

1. Copy `products/xcom.json` to `products/<id>.json`. Change the id, the name, the status and the accent hue. Keep the lightness steps. Change chroma only where the hue leaves sRGB; `build.py` also clips chroma to fit.
2. Choose a hue at least 40° from every other product's accent and from the signal hues (green 152, amber 75, red 27). An accent must never read as a status.
3. Add the product to `../wordmarks/make.py` and run it with Adobe's variable Source Serif 4 TTF. Every wordmark uses the same construction:
   - The name in Source Serif 4, opsz 60, weight 600.
   - One stroke of one letter is redrawn in the accent. It stays inside that letter's box and passes under the letter's main stroke.
4. Run `python3 site/design/build.py`. The build fails if any accent pair is below its bar in either theme, in the stylesheet or in the pictures.
5. Do not edit `core.json` to fit one product. A change there changes every product.
