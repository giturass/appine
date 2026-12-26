# Terminal fonts

The bundled normal-width Iosevka Term 34.9.2 fonts are Unicode-preserving subsets
of the [official release](https://github.com/be5invis/Iosevka/releases/tag/v34.9.2).
[IosevkaTerm-OFL.txt](IosevkaTerm-OFL.txt) copies the release's OFL 1.1 license;
the copyright notice declares no Reserved Font Name. Font names remain unchanged.

Source archive:
`https://github.com/be5invis/Iosevka/releases/download/v34.9.2/PkgTTF-IosevkaTerm-34.9.2.zip`

Archive SHA-256:
`5a11f4194706b48545d4cf65bd0a44607a052bacb6bb7320cbb4311b9051de08`

| Original font | Bytes | SHA-256 |
| --- | ---: | --- |
| `IosevkaTerm-Regular.ttf` | 11,735,360 | `e053b942c17495a8776ea9260085c282f29e4717e32ca153f7ae3eb817c01607` |
| `IosevkaTerm-Bold.ttf` | 11,804,780 | `97e5ddf86914c0ce8c2815f16b9645873bf70305a9bde8c5a578a1fb2a2509e7` |
| `IosevkaTerm-Italic.ttf` | 12,294,032 | `e180a4601dd1f36e7ff0a03d811f02c4f1c3f4a2f6a0f904253e30d98f9e7172` |
| `IosevkaTerm-BoldItalic.ttf` | 12,362,088 | `bddc88a290747af1ae1bae80243c06d0a510f3a746aa677ebb848f2d887caf77` |

| Bundled font in `app/src/main/assets/fonts/` | Bytes | SHA-256 |
| --- | ---: | --- |
| `IosevkaTerm-Regular.ttf` | 1,374,760 | `715d1e1352048b8bf06c940b9492bd60b1d20e4df53f44e73feea854cbbe464e` |
| `IosevkaTerm-Bold.ttf` | 1,382,096 | `2a9ea9b4be0b090979015d53aa51b43058085a6071a6fa41121d9540eb46e367` |
| `IosevkaTerm-Italic.ttf` | 1,457,312 | `34028af4712c5f3e3e8515aa748c2b94a78ed832c2c6bc1fedc044ef306094dc` |
| `IosevkaTerm-BoldItalic.ttf` | 1,461,516 | `bf6326f6034bdb68511fefbb7023d6011198eaab73c97cf0c54c5175cc22f261` |

## Reproduction

Run from the repository root with Python 3, curl and unzip. FontTools 4.69.1
removes unused stylistic alternates and optional ligatures while retaining all
Unicode codepoints, variation mappings, hinting, composition and mark positioning.
`--notdef-outline` also preserves encoded glyphs that reference `.notdef`.

```sh
font_work=$(mktemp -d)
python3 -m venv "$font_work/venv"
"$font_work/venv/bin/pip" install fonttools==4.69.1
curl -fL 'https://github.com/be5invis/Iosevka/releases/download/v34.9.2/PkgTTF-IosevkaTerm-34.9.2.zip' -o "$font_work/source.zip"
(cd "$font_work" && sha256sum -c -) <<'SHA256'
5a11f4194706b48545d4cf65bd0a44607a052bacb6bb7320cbb4311b9051de08  source.zip
SHA256
unzip -j "$font_work/source.zip" 'IosevkaTerm-Regular.ttf' 'IosevkaTerm-Bold.ttf' 'IosevkaTerm-Italic.ttf' 'IosevkaTerm-BoldItalic.ttf' -d "$font_work"
for style in Regular Bold Italic BoldItalic; do
    "$font_work/venv/bin/pyftsubset" "$font_work/IosevkaTerm-$style.ttf" \
        --unicodes='*' --notdef-outline --hinting \
        --layout-features=ccmp,locl,mark,mkmk,kern,rlig \
        --name-IDs='*' --name-languages='*' --no-recalc-timestamp \
        --output-file="android/app/src/main/assets/fonts/IosevkaTerm-$style.ttf"
done
```

## Verification and metrics

Each font retains all 7,762 base Unicode codepoints and the U+0030/U+FE00 variation
mapping. Every encoded glyph's outline, hinting and advance matches the original.
The remaining layout features are GSUB `ccmp`/`locl` and GPOS `mark`/`mkmk`.
All 95 printable ASCII codepoints advance 500 units in a 1,000-unit em; no `fvar`
table is present. Iosevka supplies Latin/Greek/Cyrillic and symbols; Android supplies
CJK fallback glyphs.

The source hhea ascent/descent are 0.965/-0.215 em (0.070 em line gap), and OS/2
Typo ascent/descent are 0.965/-0.285 em. FreeType inspection of Android Noto Sans
CJK JP found U+6C34 at 1.000 em advance with ink from -0.081 to 0.838 em; the
local OEM SC fallback advances 0.994 em, with ink from -0.113 to 0.798 em for
U+6C49. These fit the primary baseline without glyph enlargement. This measurement
does not verify Android rasterization, device fallback selection or pixel rounding.
