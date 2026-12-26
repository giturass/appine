# android/vtrender Map

> Static understanding snapshot, not a decision history.
> See `.agents/decisions/android/vtrender.md` for the paired decision history (pre-split decisions remain D1–D3 and the rendering part of D5 in `.agents/decisions/android/vtview.md`, and D5, D9, D16, D17, D32 and the frame/rendering parts of D7, D30, D36, D41 and D46–D48 in `.agents/decisions/android/terminal.md`).
>
> Verified: 2026-12-20 (full refresh: 4 research concerns, 14 claims independently verified — 11 confirmed, 3 partial patched, 0 refuted)
>
> Maintained: 2026-12-26 (targeted verification only since the full mapping; latest change: restored JetBrains Mono with condensed half-em Latin cells, natural CJK fallback, separate width caches, and natural preedit shaping)

## Responsibilities

`android/vtrender` defines, encodes, decodes, and paints terminal frames: the little-endian native frame wire format and Kitty image pixel extraction in `hosts/android/src/vt.c`, `VtFrame`'s in-place decoder, `VtScreen`'s cell mirror, `VtRenderer`'s font metrics and per-row hardware rendering, `VtImages`' bitmap cache, `VtGlyphs`' procedural shapes, and the bundled JetBrains Mono variable fonts.

Root: `VtFrame.kt`, `VtScreen.kt`, `VtRenderer.kt`, `VtImages.kt`, and `VtGlyphs.kt` in `android/app/src/main/java/io/github/mthli/appine/`, `android/app/src/main/assets/fonts/` (`JetBrainsMono.ttf`, `JetBrainsMono-Italic.ttf`), and the frame-format specification and Frames section of `hosts/android/src/vt.c` (including frame-driven search catch-up, viewport match marking, Kitty placement extraction, and `appine_vt_image`).

Outside the module: `VtView` lifecycle, frame request orchestration, height-shrink preview, redraw/blink/password/animation timers, input, and search queries (`android/vtview`); touch/mouse gestures, pixel scrolling, selection handles, and overlays (`android/vtgestures`); terminal creation, state ownership, theme/palette setup, Wuffs PNG decoding, mode 2026 callback ownership, cursor default options, resize, scrollback compression, background image trimming, JNI wrappers, and tab locking (`android/vtcore`).

## Key types

- `AppineVtRender` & `FrameSnap` (`vt.c`) — per-tab native render state guarded by `Tab.render` separately from `Tab.term`: owns `GhosttyRenderState`, row/cell/image iterators, the output `Buf frame`, `grapheme` / `extras` scratch buffers, viewport search-mark buffers (`marks`, `marks_sent`, `marks_cells`, `marks_nonempty`, `marks_sent_nonempty`), cached sorted/merged Kitty `Placement`s (`placed`, `images_generation`, `images_valid`), and `FrameSnap` (terminal-owned header fields snapshotted in phase 1).
- `VtFrame` (`VtFrame.kt`) — `@JvmInline value class` wrapping `VtNative.frame`'s direct `ByteBuffer` in `LITTLE_ENDIAN` byte order; decodes the 64-byte header, reads 56-byte placements into pooled `VtImages.Placement`s, and unpacks rows into `VtScreen`.
- `VtScreen` (`VtScreen.kt`) — mirror of the last applied frame: flat `cols * (rows + 1)` cell arrays (`cp`, `fg`, `bg`, `attrs`, `clusters`) covering the viewport plus one overscan row below it, pooled `rowWords` `IntArray`, per-row `selFrom`/`selTo`/`rowHasMarks`, default colors, and cursor state.
- `VtRenderer` (`VtRenderer.kt`) — owns 4 condensed `Paint`s and 4 natural fallback `Paint`s (regular/bold × upright/italic), derived integer cell metrics, separate primary/fallback `GlyphWidthCache`s, `RowDisplayState`, per-row `RenderNode`s (`rows + 1`, with software `Canvas` fallback), reusable row/glyph scratch fields, and drawing for rows, cursor/padlock, and IME preedit.
- `GlyphWidthCache` (`VtRenderer.kt`) — primitive open-addressed hash table (`IntArray` keys, `FloatArray` values, `EMPTY = -1`, `Float.NaN` miss sentinel) caching single-codepoint advances keyed by `((paintIdx and 3) shl 21) or (codepoint and 0x1FFFFF)`, growing from 256 at 70% load up to 16,384 slots and clearing on overflow or `setFont`.
- `RowDisplayState` (`VtRenderer.kt`) — 3-state (`EMPTY`, `DIRTY`, `CLEAN`) tracker for `rows + 1` per-row display lists governing lazy hardware recording, software fallback, and overscan visibility.
- `VtImages` (`VtImages.kt`) — pools `Placement`s across frames, caches `ARGB_8888` mutable bitmaps (treated as immutable once populated) keyed by `imageId` in `HashMap<Int, Picture>` storing `(bitmap, generation)`, copies via `VtNative.image`, draws layer-filtered placements intersecting a row, and drops entries without `recycle()` of drawn bitmaps.
- `VtGlyphs` (`VtGlyphs.kt`) — procedural pixel-aligned renderer for 164 codepoints: box drawing (`U+2500–U+257F`), block elements (`U+2580–U+259F`), and Powerline triangles (`U+E0B0–U+E0B3`).

## Public entry points

- **Native (`vt.c`, entered via `android/vtcore`'s `vt.rs`)**: `appine_vt_render_new`, `appine_vt_render_free`, `appine_vt_frame_begin` (`Tab.render` -> `Tab.term`), `appine_vt_frame_end` (`Tab.render` alone), `appine_vt_image` (`Tab.term` on locked `ARGB_8888` bitmap pixels).
- **`VtFrame`**: header accessors (`cols`, `rows`, `dirty`, `cursorShown`, `cursorStyle`, `cursorBlinking`, `cursorX`, `cursorY`, `defaultFg`, `defaultBg`, `cursorColor`, `rowCount`, `atBottom`, `mouseTracking`, `altScreen`, `altScroll`, `skipRows`, `selection`, `rectangle`, `searchPending`, `outputPending`, `selStartX/Y`, `selEndX/Y`, `scrollTotal`, `scrollOffset`, `scrollLen`, `searchTotal`, `searchSelected`, `imageCount`, `overscan`, `pointerShape`, `animationMs`), `placement`, `takeRows`, `DIRTY_NONE` / `DIRTY_FULL`.
- **`VtScreen`**: `resize`, `rowBuffer`, cell/selection/mark arrays, default colors, cursor properties.
- **`VtRenderer`**: `setFont`, `cellWidth`, `cellHeight`, `baseline`, `resize`, `hasGrid`, `takeRows`, `invalidateRows`, `discardDisplayLists`, `drawGrid`, `drawCursor`, `advance`, `drawPreedit`, `WIDE`, `SEARCH_MATCH`, `SEARCH_SELECTED`, `drawsForeground`, `markOf`, `computeGlyphScale`, `encodeCodepoint`, `isBlankCodepoint`.
- **`VtImages` & `VtGlyphs`**: `VtImages::{take, draw, drop, Placement}`, `LAYER_BELOW_BACKGROUND` / `LAYER_BELOW_TEXT` / `LAYER_ABOVE_TEXT`, `VtGlyphs::{covers, draw, emitLineRects}`.

## Data flow / lifecycle

### Frame format and two-phase capture

- `VtView.onDraw` captures one frame per draw on the main thread via `VtNative.frame(tab, full)`. `vt.rs` returns `null` lock-free when `full == 0 && !tab.frame_dirty.swap(false)`; otherwise clears `tab.dirty`, acquires `Tab.render` then `Tab.term` via `FrameWait::enter` (signaling `vt-pump` and `vt-compress` to yield on `frame_gate`), runs `appine_vt_frame_begin`, releases `Tab.term` before `appine_vt_frame_end`, re-arms `tab.mark_frame_dirty()` if `flags & 0xc0 != 0` or `animation_ms > 0` (or on failure), unlocks `Tab.render`, and wraps `render->frame.ptr` in a direct `ByteBuffer` valid until the next `VtNative.frame` call.
- **Phase 1 (`appine_vt_frame_begin`)**: enforces the mode 2026 hold timeout (`HOLD_LIMIT_NS = 1 s`) and resize quiet-period check (`RESIZE_QUIET_NS = 32 ms`); either freezes `render->state` (when `vt->held`) or runs `tick_animations` and `ghostty_render_state_begin_update`; when `!vt->held && !skip_rows`, refreshes `render->placed` via `images_changed` (promoting `full = true` if placements changed while images were or are shown) and marks matches via `mark_matches`, and when `!vt->held && vt->search != NULL`, advances active search via `search_catch_up` (4 ms budget). Snapshots live terminal metadata into `render->snap`.
- **Phase 2 (`appine_vt_frame_end`)**: when `!snap->skip_rows`, calls `ghostty_render_state_end_update`, queries colors, cursor geometry, and captured overscan, and writes the little-endian wire layout:
  - **64-byte header**: `cols`, `rows`, `dirty` (`0` none, `1` partial, `2` full), `cursor_visible`, `cursor_style` (`0` bar, `1` block, `2` underline, `3` hollow, `4` `CURSOR_LOCK`), `cursor_blinking`, `cursor_x/y`, `foreground`, `background`, `cursor_color` (`0xAARRGGBB`; `0` if unset), `row_count`, `viewport_bottom`, `flags` (bit 0 mouse tracking, 1 alt screen, 2 alt scroll 1007, 3 `FLAG_SKIP_ROWS`, 4 selection exists, 5 rectangular, 6 `FLAG_SEARCH_PENDING`, 7 `FLAG_OUTPUT_PENDING`), `selection_start_x/y` / `selection_end_x/y` (`0xffff` when absent/outside viewport), `scroll_total/offset/len`, `search_total/selected` (1-based from newest, `0` if none), `image_count` (clamped to `UINT16_MAX`), `overscan` (`1` when `captured.below > 0`), `pointer` (`GhosttyMouseShape`), and `animation_ms`.
  - **`image_count` × 56-byte placements**: `image_id`, `layer`, 3 reserved bytes, `generation`, signed `x`/`y` dst pixels, unsigned `width`/`height`, source rect (`source_x/y/width/height`), and `image_width`/`image_height`.
  - **`row_count` rows**: 12-byte header (`y`, `cell_count`, `extra_count`, inclusive `selection_from`/`selection_to` or `0xffff`), `cell_count` × 16-byte cells (`codepoint`, `fg`, `bg`, `attrs`, `extra`), and `extra_count` × `u32` trailing grapheme codepoints. `attrs` packs bold (0), italic (1), faint (2), blink (3), inverse (4), invisible (5), strikethrough (6), overline (7), 3-bit `GhosttySgrUnderline` (8–10; bit 11 unused), 2-bit `GhosttyCellWide` (12–13: narrow, wide, spacer tail, spacer head), and 2-bit search mark (`MARK_SHIFT = 14`: none, match, selected).
- **Row selection & unpacking**: When `dirty != DIRTY_FULL && !marks_changed`, `appine_vt_frame_end` uses `row_iterator_next_dirty` (relying on `overscan.above == 0`); otherwise walks all rows via `row_iterator_next` emitting full, render-dirty, or mark-changed (`y < snap->height`) rows. `put_row` batches row reads via `row_get_multi` (`CELLS`, `SELECTION`) and cell reads via `row_cells_get_multi` (`RAW`, `HAS_STYLING`, `GRAPHEMES_BUF` using a 16-codepoint stack buffer falling back to `render->grapheme` on `OUT_OF_SPACE`, `BG_COLOR`; plus `{STYLE, FG_COLOR}` when styled). `marks_sent` and `ghostty_render_state_clean` commit only after all allocations succeed. `VtFrame.takeRows` bulk-copies the row payload via `asIntBuffer().get` into pooled `VtScreen.rowWords`, populates `y <= screen.rows`, computes `rowHasMarks[y]`, and notifies `VtRenderer.takeRows` (`rowState.markDirty(y)`).

### Mode 2026 synchronized-output holds and resize settling

- `on_render_hold` tracks `vt->held` and `vt->held_since` without touching `GhosttyRenderState`. `vt.c` clears `vt->held` on `on_render_hold(..., false)`, `appine_vt_reset`, or in `appine_vt_frame_begin` after `HOLD_LIMIT_NS = 1 s` (clearing `GHOSTTY_MODE_SYNCHRONIZED_OUTPUT`). `appine_vt_resize` and `on_reset` do not clear `vt->held` in `vt.c`, though pinned `libghostty-vt 1.1.0` `full_reset` calls `renderHold(false)` before `effects.reset`, and `Handler.resize` calls `renderHold(false)` after `resize`.
- While `vt->held` holds, `appine_vt_frame_begin` freezes `render->state` (preserving dirty flags) and skips `tick_animations`, `begin_update`, `images_changed`, `search_catch_up`, and `mark_matches`. If `render->state` dimensions mismatch `(vt->cols, vt->height)`, `FLAG_SKIP_ROWS` emits `DIRTY_FALSE`, zeroed cursor (`cursorShown == false` even under `password_input`), `image_count = 0`, `overscan = 0`, `row_count = 0`, and `render->state` colors when `state_rows > 0` else `snap->default_fg/bg` (`vt->fg/bg`). `VtView.apply` keeps prior `VtImages`, cursor, and `hasFrame` and requests `full = true`.
- **Resize settling (`FLAG_OUTPUT_PENDING`)**: `appine_vt_resize` sets `vt->resize_pending = true; vt->resize_output_at = 0` on dimension changes; non-empty `appine_vt_feed` timestamps `resize_output_at`; `appine_vt_frame_begin` clears `resize_pending` once `!vt->held && resize_output_at != 0 && elapsed >= RESIZE_QUIET_NS (32 ms) && VT_GROUND`. Header bit 7 reports `resize_pending || held`; `VtView.apply` drops mismatched or `outputPending` frames during height-shrink preview and re-arms `full = true`.

### Overscan and search progress

- `new_render_state` sets `overscan = {above = 0, below = 1}`. Scrolled-back frames emit `y == rows` (`overscan = 1`) carrying cells and selection bounds without search marks (`VtView` offsets drawing by `-scrollPx`).
- `search_catch_up` calls `ghostty_search_feed` and `ghostty_search_tick` up to `SEARCH_BUDGET_NS = 4 ms` per frame (`FLAG_SEARCH_PENDING`). `mark_matches` resizes `marks`/`marks_sent` (`cols * height`), uses `marks_nonempty`/`marks_sent_nonempty` to skip full-grid `memset`/`memcmp`/`memcpy` when empty, converts `VIEWPORT_MATCHES` and `SELECTED_MATCH` via `viewport_ref` and `screen_point`, and stamps `MARK_MATCH` then `MARK_SELECTED`.

### Kitty graphics placements and image cache

- `tick_animations` invokes `ghostty_kitty_graphics_animation_tick` before `begin_update` when `!vt->held`, returning `0` when idle or `>= ANIMATION_MIN_MS = 8 ms` when active.
- `images_changed` skips unchanged `IMAGE_PLACEMENTS_GENERATION`; else reads 17 fields via `image_get_multi`, filters active `GHOSTTY_IMAGE_PROTOCOL_KITTY` entries, clamps dst `(x, y)` to `i32`, sorts by `(layer, z, id, placement_id, x, y)`, and merges vertically contiguous `VIRTUAL` placements within `±1 px` source rounding via `join_rows`. Returning `had || placed_len > 0` promotes `full = true`.
- `VtImages.take` pools `Placement`s and allocates fresh mutable `ARGB_8888` bitmaps (never mutating drawn bitmaps or calling `recycle()` on drawn/replaced/dropped entries; only unrecorded `VtNative.image` failures recycle immediately). `appine_vt_image` validates `id`/`generation`/dimensions/stride/data, copies opaque `RGBA` rows via `memcpy`, and converts non-opaque `RGBA`/`RGB`/`GRAY_ALPHA`/`GRAY` via branchless SIMD-friendly `premul8`.
- `VtView.dropImages` cancels `animationTick`, calls `images.drop()`, and calls `renderer.discardDisplayLists()`. `TerminalService` trims background tabs to `4 MiB` (`KITTY_TRIMMED`) via `VtNative.dropImages`.

### Font metrics, `RenderNode` display lists, and `VtGlyphs`

- `VtRenderer` loads two JetBrains Mono variable fonts at weights 400/700 with `ANTI_ALIAS_FLAG | SUBPIXEL_TEXT_FLAG` and ligatures disabled. `setFont(px)` rounds half-em cells to integer `cellWidth`, sets every paint's text size to two cell widths, and condenses each primary paint horizontally to its measured one-cell ASCII advance (approximately 5/6), preserving glyph height. Two-cell glyphs and halfwidth CJK (`U+FF61–U+FFDC`, `U+FFE8–U+FFEE`) use natural fallback paints with independent width caches. System CJK naturally occupies one em (two cells); `computeGlyphScale` only shrinks overflow beyond 0.5 px. Font updates derive row metrics, clear both caches, and invalidate recorded rows without changing Ghostty cell widths.
- `VtRenderer.resize` allocates fresh `RenderNode("vt-row-$y")` instances and resets `RowDisplayState` to `EMPTY` without discarding old nodes (preserving active height-shrink previews). `drawGrid` clips to `cols * cellWidth × rows * cellHeight`, translates by `-scrollPx`, iterates `visibleRowCount(rows, scrollPx)` (`rows + 1` if `scrollPx > 0`), records `DIRTY` / evicted rows at `-top` on hardware canvases (`drawRenderNode`), and draws software canvases directly via `drawRow`. `invalidateRows()` flips `CLEAN -> DIRTY`.
- `drawRowContent` paints in 6-layer z-order over opaque `defaultBg`: (1) `LAYER_BELOW_BACKGROUND` images, (2) coalesced non-default `bgOf`/search-mark runs (`0xFFFFE082` / `0xFFF2A57E`), (3) `LAYER_BELOW_TEXT` images, (4) selection (`0x604A90E2`), (5) foreground text/decorations (skipping `SPACER_TAIL`/`SPACER_HEAD`; `drawsForeground` hides SGR 8 ink+decorations; plain narrow ASCII batches up to 4,096 chars skipping/trimming undecorated `0`/`' '`/`U+00A0` via `isBlankCodepoint`; `U+10EEEE` hidden; `drawGlyph` batches `Canvas.scale` requiring `endScale(c)`; `markOf` lets `SPACER_TAIL` inherit wide search marks; `decorate` draws single/double/curly/dotted/dashed underlines, strike, overline; text blink ignored), (6) `LAYER_ABOVE_TEXT` images.
- `VtGlyphs` draws `164` codepoints: box-drawing (`emitLineRects` merges collinear equal-weight single arms), blocks (`U+2591..U+2593` modulate shade against `fill.alpha` via `(baseAlpha * (cp - 0x2590) * 64 + 127) / 255`), and Powerline triangles.

### Cursor, password lock, and IME preedit

- `drawCursor(c, focused, composing)` resolves OSC 12 `cursorColor` else `defaultFg`: `CURSOR_LOCK` (`password_input` sets style 4, `cursor_blinking = 0`, `cursor_visible = cursor.viewport_has_value`) draws a vector padlock when `!composing` (even unfocused), falling through to block/hollow while `composing`; `CURSOR_BAR` (`2 * light`), `CURSOR_UNDERLINE` (`2 * light`), `CURSOR_HOLLOW` / unfocused `BLOCK`, and focused `BLOCK` (redrawing through the same glyph-paint selection in `bgOf` + `endScale`). `advance` and `drawPreedit` use the natural regular paint for mixed-script shaping; preedit Latin has its original 0.6-em advance rather than the committed grid's condensed advance. `drawPreedit` clamps left edge `l` within `[0, gridWidth - w]` over opaque `defaultBg` with `light` underline.

## Dependencies (inbound / outbound)

### Inbound

- `android/vtview` (`VtView`): `VtNative.frame`, `VtScreen`, `VtRenderer` (`resize`, `takeRows`, `invalidateRows`, `discardDisplayLists`, `drawGrid`, `drawCursor`, `advance`, `drawPreedit`), `VtImages.{take, drop}`, search match colors.
- `android/vtcore` (`vt.rs`, `TerminalService`): `AppineVtRender` lifecycle, `appine_vt_frame_begin`/`end`, `AndroidBitmap` lock + `appine_vt_image`, `VtNative.dropImages`.

### Outbound

- `android/vtcore` (`AppineVt`, `FrameWait`, `VtNative.CURSOR_*`, `KITTY_STORAGE`/`KITTY_TRIMMED`, `on_render_hold`, `vt->fg/bg`/`light`, `resize_pending`), `android/vtgestures` (`viewport_ref`, `screen_point`), `android/vtview` (`vt->search`), `libghostty-vt` (`1.1.0`: `GhosttyRenderState`, `overscan`, batched `get_multi`, `row_iterator_next_dirty`, Kitty graphics/animation, `GhosttySearch`), Android `RenderNode`/`Canvas`/`Paint`/`Bitmap`/`Typeface.Builder`.

## Invariants and gotchas

- Capture and consume frames on the main thread only (`Tab.render` -> `Tab.term`, releasing `Tab.term` before `appine_vt_frame_end`; `ByteBuffer` aliases `render->frame.ptr` until the next `VtNative.frame`). `VtFrame.takeRows` assumes `VtView.apply` discards dimension-mismatched frames beforehand.
- `overscan.above == 0` is mandatory for `row_iterator_next_dirty`'s `out_y` to match viewport row `y` (`y == height` for overscan).
- Every unscaled draw after `drawGlyph` (or exiting `drawRowContent` / `drawCursor`) must call `endScale(c)`.
- Never mutate a drawn `VtImages` bitmap or call `recycle()` on bitmaps that may reside in GPU `RenderNode`s; pair `VtImages.drop()` with `discardDisplayLists()` on tab switch/hide, and never discard old `rowNodes` inside `VtRenderer.resize` while shrink previews remain alive.
- `setFont` clears measured advances and invalidates recorded rows even when the grid dimensions stay unchanged; `resize` can keep the existing row nodes.
- Keep primary and fallback advances in separate caches; the same codepoint/style may appear in either one-cell or two-cell spans. Never apply the primary paint's horizontal condensation to CJK fallback or preedit.
- `join_rows` merges `VIRTUAL` placements across ±1 px vertical source rounding; `libghostty-vt 1.1.0` clears `vt->held` via `renderHold(false)` on program RIS and `resize`, and `vt.c` now actively uses `GHOSTTY_TERMINAL_OPT_COLOR_PALETTE` and `ghostty_color_palette_generate` for light/dark themes (leaving only above-viewport overscan and contrast/luminance helpers unused).

## Confirmed bugs / technical debt

- **Alternate-screen cursor Settings leak (`vt.c` / `libghostty-vt 1.1.0`)**: Changing cursor Settings while on the alternate screen updates only the active alternate cursor, leaving the primary screen with its previous default shape after mode 1049 exits.
- **Full held frame wipes search marks (`vt.c`)**: Requesting `full = true` while `vt->held && !skip_rows` omits `mark_matches` (`snap->marked = false`) and sends rows with `marks = NULL`, clearing `VtScreen` search highlights while `render->marks_sent` stays populated so highlights stay missing after hold release until a cell or match changes.
- **Phase-2 OOM drops image placement full-frame promotion (`vt.c`)**: `images_changed` updates `render->images_generation` in phase 1, so if `appine_vt_frame_end` fails allocation and `vt.rs` re-arms `frame_dirty`, the retry sees unchanged `images_generation` and skips forcing `full = true`.
- **Unclipped `drawPreedit` overflow (`VtRenderer.kt`)**: When composing preedit width exceeds `cols * cellWidth`, `.coerceAtLeast(0f)` clamps `l = 0` without clipping the right edge at `cols * cellWidth`.
- **`join_rows` arithmetic guards (`vt.c`)**: `images_changed` does not filter `source_height == 0` and `join_rows` adds `uint32_t` height/source fields without overflow clamping.
- **On-device / emulator verification gaps**: Real Android hardware, 16 KB-page devices, Android 11–13, GPU replay cost, box-drawing and natural CJK fallback appearance, on-device `VtFontTest` / `TerminalResizeTest` / `VtShellIntegrationTest`, Kitty graphics/animation GC pressure, non-English cursor Settings, third-party IMEs at padlock cursor, and unit tests for `VtGlyphs.block` faint alpha / `drawRowContent` / `drawCursor` / `drawPreedit` remain unverified on device.

## Open questions

- Should a Nerd Font or CJK fallback font be bundled?
