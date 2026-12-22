# Terminal gestures, scrolling, selection and links (android/vtgestures) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: android/vtgestures"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Decisions on android/vtgestures made before it was split from android/vtview keep their `android/vtview` tags and live in `.agents/decisions/android/vtview.md`: D6, D11 and the gesture/selection/scrolling parts of D1 and D5; earlier `android/terminal` decisions remain in `.agents/decisions/android/terminal.md`: D25, D30, D31, D34, D40 and the gesture/selection/mouse/prompt-tap/scrolling parts of D7, D16, D17, D43, D46 and D48.

## Active

### D1: Touch/mouse gestures, scrolling, selection, links and prompt taps have a dedicated module

- **What**: android/vtgestures owns the `Selection`, `Touch`, `A mouse or touchpad` and `Scrolling` sections of `VtView.kt` plus `appine_vt_mouse` (in `Mouse and focus`) and the `Selection`, `Links` and `Taps on the prompt` sections of `hosts/android/src/vt.c`.
- **Why**: Touch/mouse gestures, pixel scrolling/flings, selection handles/menu, link detection and prompt-tap cursor movement (~980 lines in `VtView.kt` plus ~910 lines in `vt.c`) needed a focused map of their own.
- **Tradeoffs**: Pre-split decisions remain in `.agents/decisions/android/vtview.md` and `.agents/decisions/android/terminal.md`, and `VtView.kt` and `vt.c` are shared with sibling terminal modules.
- **Watch out**: Changes to `scrollPx`/overscan, selection highlights, `Host.onLink`/`onZoom` or `VtNative` selection/mouse calls require reading `android/vtgestures` together with `android/vtview`, `android/vtrender`, `android/vtcore` or `android/terminal`.
- **Source**: 02dfe2ec

### D2: Mouse tracking honors `XTSHIFTESCAPE` and delegates motion dedup and line selection to `libghostty-vt` 1.1.0

- **What**: `VtView.touch` consults `VtNative.mouseShiftCapture(tab)` when Shift is held during mouse tracking, `appine_vt_mouse` drops manual last-cell motion deduplication in favor of `libghostty-vt` 1.1.0 (`TRACK_LAST_CELL`), and gesture notes align with 1.1.0's whitespace-preserving line selection.
- **Why**: `libghostty-vt` 1.0.0 lacked `XTSHIFTESCAPE` support (forcing unconditional Shift bypass) and `appine_vt_mouse` previously duplicated motion-cell deduplication by hand.
- **Tradeoffs**: Triple-clicking an empty line now selects the blank line (matching Ghostty 1.1.0), and Shift+mouse presses under tracking incur one JNI query per press.
- **Watch out**: Hardware mouse and touchpad Shift+click/drag routing under `CSI > 1 s` has been verified in C tests and compilation only and still needs physical-device verification.
- **Source**: 73fd1427

## Superseded

- ~~Unconditional Shift bypass (`mouse-shift-capture = never`) and manual last-cell mouse motion deduplication in android/terminal D25 (77d7f36b, 62f6092e)~~ → replaced by **D2** in 73fd1427 (2026-12-12)
