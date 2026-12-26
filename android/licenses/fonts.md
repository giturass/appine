# Terminal fonts

The bundled upright and italic variable fonts are JetBrains Mono 2.304 from the
[JetBrains Mono project](https://github.com/JetBrains/JetBrainsMono).
[JetBrainsMono-OFL.txt](JetBrainsMono-OFL.txt) preserves its OFL 1.1 license and
copyright notice. The font binaries are unchanged from the original Appine assets.

| Bundled font in `app/src/main/assets/fonts/` | Bytes | SHA-256 |
| --- | ---: | --- |
| `JetBrainsMono.ttf` | 303,144 | `662a196d58f1183bf2d77428b6d5283fe3f45161ab021bea4036bc98e5cac016` |
| `JetBrainsMono-Italic.ttf` | 308,888 | `f115aaa12113718c02ce72864fe6823b87241bc23d3e44cf1220155f861063f2` |

## Reproduction

The exact binaries and license are preserved in Appine commit
`b38d29cc0cbe94af3afcce309cc90184eaa08eec`. Run from the repository root:

```sh
git show b38d29cc0cbe94af3afcce309cc90184eaa08eec:android/app/src/main/assets/fonts/JetBrainsMono.ttf > android/app/src/main/assets/fonts/JetBrainsMono.ttf
git show b38d29cc0cbe94af3afcce309cc90184eaa08eec:android/app/src/main/assets/fonts/JetBrainsMono-Italic.ttf > android/app/src/main/assets/fonts/JetBrainsMono-Italic.ttf
git show b38d29cc0cbe94af3afcce309cc90184eaa08eec:android/licenses/JetBrainsMono-OFL.txt > android/licenses/JetBrainsMono-OFL.txt
sha256sum android/app/src/main/assets/fonts/JetBrainsMono*.ttf
```

## Metrics and rendering

Both fonts encode 1,363 Unicode codepoints and use a 1,000-unit em. All 95
printable ASCII codepoints advance 600 units. Their `wght` axis ranges from 100
to 800, with a default weight of 400; the renderer selects 400 and 700 for normal
and bold. Their hhea ascent/descent are 1.020/-0.300 em, with no line gap.
Android supplies the CJK fallback glyphs.

JetBrains Mono's natural 0.6-em cells leave 1.2 em for a two-cell CJK glyph whose
natural advance is one em. The renderer instead uses half-em cells and condenses
single-cell JetBrains Mono text horizontally to 5/6 of its natural width. The
vertical outlines and text size remain unchanged. CJK fallback text uses an
unscaled paint at the same text size, preserving its natural width and height.
Glyph fitting only shrinks overflow; it never enlarges glyphs to fill cells.

This is a rendering adjustment, so the original outlines, font tables, coverage,
variation data and license remain intact. Small-size rasterization and vendor CJK
fallback selection still require device verification.
