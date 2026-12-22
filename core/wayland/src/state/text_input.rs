//! `zwp_text_input_manager_v3` and `zwp_text_input_v3` protocol handlers, focus enter/leave
//! lifecycle, host IME injection (preedit, commit, delete surrounding), and `wl_keyboard` ASCII
//! fallback synthesis.

use crate::keymap::{KEY_BACKSPACE, KEY_DELETE, MOD_SHIFT, ascii_char_to_evdev};
use crate::protocol::{zwp_text_input_manager_v3, zwp_text_input_v3};
use crate::scene::Rect;
use crate::wire::WireEncoder;

use super::{
    CompositorEffects, CompositorState, Msg, ObjectKind, ProtoError, ProtoResult, SurfaceKey,
    floor_char_boundary,
};

/// Upper bound on IME UTF-8 strings encoded into a single Wayland event (safely below `u16::MAX`).
const MAX_IME_BYTES: usize = 16_384;

/// Maximum synthetic Backspace/Delete key repeats synthesized from a single IME request.
const MAX_FALLBACK_DELETES: u32 = 64;

/// Double-buffered per-object state for `zwp_text_input_v3`.
#[derive(Default)]
pub(super) struct TextInputState {
    pub(super) entered_surface: Option<u32>,
    /// Count of `commit` requests processed on this object (sent back in `done(serial)`).
    pub(super) commit_serial: u32,

    // Double-buffered pending state applied on `REQ_COMMIT`.
    pending_enable: Option<bool>,
    pending_surrounding: Option<(String, i32)>,
    pending_cursor_rect: Option<Rect>,

    // Committed active state.
    pub(super) enabled: bool,
    pub(super) surrounding_text: String,
    pub(super) surrounding_cursor: usize,
    pub(super) cursor_rect: Option<Rect>,
}

impl TextInputState {
    fn clear_pending(&mut self) {
        self.pending_enable = None;
        self.pending_surrounding = None;
        self.pending_cursor_rect = None;
    }

    fn clear_committed(&mut self) {
        self.surrounding_text.clear();
        self.surrounding_cursor = 0;
        self.cursor_rect = None;
    }

    fn reset_active(&mut self) {
        self.clear_pending();
        self.clear_committed();
        self.enabled = false;
    }

    fn is_active_for(&self, surface_id: u32) -> bool {
        self.enabled && self.entered_surface == Some(surface_id)
    }
}

/// Truncates `s` to at most `max_bytes` on a UTF-8 character boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    &s[..floor_char_boundary(s, max_bytes)]
}

/// Clamps a signed byte offset into `s` onto a valid UTF-8 character boundary.
fn clamp_char_boundary(s: &str, byte_offset: i32) -> usize {
    floor_char_boundary(s, byte_offset.max(0) as usize)
}

/// Counts UTF-8 bytes spanned by at least `max_units` UTF-16 code units from `chars`.
fn utf16_span_bytes(chars: impl Iterator<Item = char>, max_units: u32) -> u32 {
    if max_units == 0 {
        return 0;
    }
    let mut bytes = 0usize;
    let mut units = 0u32;
    for ch in chars {
        bytes += ch.len_utf8();
        units = units.saturating_add(ch.len_utf16() as u32);
        if units >= max_units {
            break;
        }
    }
    bytes as u32
}

/// Computes `(before_bytes, after_bytes)` around `cursor` in `text` corresponding to
/// `before_utf16` and `after_utf16` UTF-16 code units (matching Android `InputConnection` units).
fn utf16_counts_to_utf8_bytes(
    text: &str,
    cursor: usize,
    before_utf16: u32,
    after_utf16: u32,
) -> (u32, u32) {
    let cursor = floor_char_boundary(text, cursor);
    let before = utf16_span_bytes(text[..cursor].chars().rev(), before_utf16);
    let after = utf16_span_bytes(text[cursor..].chars(), after_utf16);
    (before, after)
}

impl CompositorState {
    pub(super) fn handle_text_input_manager(
        &mut self,
        client_id: u64,
        manager_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        match opcode {
            zwp_text_input_manager_v3::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(manager_id, payload, &mut client.rx_fds).finish()?;
                client.destroy_object(manager_id);
                Ok(())
            }
            zwp_text_input_manager_v3::REQ_GET_TEXT_INPUT => {
                let kb_focus = self.keyboard_focus;
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(manager_id, payload, &mut client.rx_fds);
                let id = msg.new_id()?;
                let seat_id = msg.object()?;
                msg.finish()?;

                if !matches!(client.objects.get(&seat_id), Some(ObjectKind::Seat { .. })) {
                    return Err(ProtoError::invalid_object("wl_seat", seat_id));
                }
                if !client.alloc_object(id, ObjectKind::TextInputV3) {
                    return Ok(());
                }
                let mut ti = TextInputState::default();
                if let Some(focus) = kb_focus
                    && focus.client_id == client_id
                {
                    ti.entered_surface = Some(focus.surface_id);
                    let mut enter = WireEncoder::new(id, zwp_text_input_v3::EVT_ENTER);
                    enter.u32(focus.surface_id);
                    client.send(enter);
                }
                client.text_inputs.insert(id, ti);
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(
                manager_id,
                "zwp_text_input_manager_v3",
                opcode,
            )),
        }
    }

    pub(super) fn handle_text_input(
        &mut self,
        client_id: u64,
        ti_id: u32,
        opcode: u16,
        payload: &[u8],
        effects: &mut CompositorEffects,
    ) -> ProtoResult {
        match opcode {
            zwp_text_input_v3::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(ti_id, payload, &mut client.rx_fds).finish()?;
                client.text_inputs.remove(&ti_id);
                client.destroy_object(ti_id);
                self.update_ime_state(effects);
                Ok(())
            }
            zwp_text_input_v3::REQ_ENABLE => {
                let client = self.client_mut(client_id);
                Msg::new(ti_id, payload, &mut client.rx_fds).finish()?;
                if let Some(ti) = client.text_inputs.get_mut(&ti_id) {
                    // Per zwp_text_input_v3 spec: enable resets all pending state from prior
                    // requests before applying subsequent setters prior to commit.
                    ti.clear_pending();
                    ti.pending_enable = Some(true);
                }
                Ok(())
            }
            zwp_text_input_v3::REQ_DISABLE => {
                let client = self.client_mut(client_id);
                Msg::new(ti_id, payload, &mut client.rx_fds).finish()?;
                if let Some(ti) = client.text_inputs.get_mut(&ti_id) {
                    ti.pending_enable = Some(false);
                }
                Ok(())
            }
            zwp_text_input_v3::REQ_SET_SURROUNDING_TEXT => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(ti_id, payload, &mut client.rx_fds);
                let (text, cursor, _anchor) = (msg.string()?, msg.i32()?, msg.i32()?);
                msg.finish()?;
                if let Some(ti) = client.text_inputs.get_mut(&ti_id) {
                    ti.pending_surrounding = Some((text, cursor));
                }
                Ok(())
            }
            zwp_text_input_v3::REQ_SET_TEXT_CHANGE_CAUSE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(ti_id, payload, &mut client.rx_fds);
                let _cause = msg.u32()?;
                msg.finish()?;
                Ok(())
            }
            zwp_text_input_v3::REQ_SET_CONTENT_TYPE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(ti_id, payload, &mut client.rx_fds);
                let (_hint, _purpose) = (msg.u32()?, msg.u32()?);
                msg.finish()?;
                Ok(())
            }
            zwp_text_input_v3::REQ_SET_CURSOR_RECTANGLE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(ti_id, payload, &mut client.rx_fds);
                let (x, y, w, h) = (msg.i32()?, msg.i32()?, msg.i32()?, msg.i32()?);
                msg.finish()?;
                if let Some(ti) = client.text_inputs.get_mut(&ti_id) {
                    ti.pending_cursor_rect = Some(Rect::new(x, y, w.max(0), h.max(0)));
                }
                Ok(())
            }
            zwp_text_input_v3::REQ_COMMIT => {
                let client = self.client_mut(client_id);
                Msg::new(ti_id, payload, &mut client.rx_fds).finish()?;
                if let Some(ti) = client.text_inputs.get_mut(&ti_id) {
                    ti.commit_serial = ti.commit_serial.wrapping_add(1);
                    let enable_transition = ti.pending_enable.take();
                    let surrounding = ti.pending_surrounding.take();
                    let cursor_rect = ti.pending_cursor_rect.take();

                    match enable_transition {
                        Some(true) if ti.entered_surface.is_some() => {
                            ti.clear_committed();
                            ti.enabled = true;
                        }
                        Some(false) => ti.reset_active(),
                        _ => {}
                    }

                    if ti.enabled {
                        if let Some((text, cursor)) = surrounding {
                            ti.surrounding_cursor = clamp_char_boundary(&text, cursor);
                            ti.surrounding_text = text;
                        }
                        if let Some(rect) = cursor_rect {
                            ti.cursor_rect = Some(rect);
                        }
                    }
                }
                self.update_ime_state(effects);
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(
                ti_id,
                "zwp_text_input_v3",
                opcode,
            )),
        }
    }

    /// Sends `zwp_text_input_v3.leave` / `enter` when keyboard focus changes and refreshes
    /// `CompositorEffects::ime_state`.
    pub(super) fn sync_text_input_focus(
        &mut self,
        old_kb: Option<SurfaceKey>,
        new_kb: Option<SurfaceKey>,
        effects: &mut CompositorEffects,
    ) {
        if let Some(old) = old_kb
            && let Some(client) = self.clients.get_mut(&old.client_id)
        {
            let mut to_leave = Vec::new();
            for (&ti_id, ti) in &mut client.text_inputs {
                if ti.entered_surface == Some(old.surface_id) {
                    ti.entered_surface = None;
                    ti.reset_active();
                    to_leave.push(ti_id);
                }
            }
            for ti_id in to_leave {
                let mut ev = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_LEAVE);
                ev.u32(old.surface_id);
                client.send(ev);
            }
        }

        if let Some(new) = new_kb
            && let Some(client) = self.clients.get_mut(&new.client_id)
        {
            let mut to_enter = Vec::new();
            for (&ti_id, ti) in &mut client.text_inputs {
                ti.entered_surface = Some(new.surface_id);
                to_enter.push(ti_id);
            }
            for ti_id in to_enter {
                let mut ev = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_ENTER);
                ev.u32(new.surface_id);
                client.send(ev);
            }
        }

        self.update_ime_state(effects);
    }

    /// Recomputes effective `(ime_active, cursor_rect)` for the focused surface and records a
    /// change in `effects` when it differs from `self.last_ime_state`.
    pub(super) fn update_ime_state(&mut self, effects: &mut CompositorEffects) {
        let current = self.compute_ime_state();
        if current != self.last_ime_state {
            self.last_ime_state = current;
            effects.ime_state = Some(current);
        }
    }

    fn compute_ime_state(&self) -> (bool, Option<Rect>) {
        let Some(focus) = self.keyboard_focus else {
            return (false, None);
        };
        let Some(client) = self.clients.get(&focus.client_id) else {
            return (false, None);
        };
        let mut active = false;
        let mut cursor_rect = None;
        for ti in client.text_inputs.values() {
            if ti.is_active_for(focus.surface_id) {
                active = true;
                if let Some(r) = ti.cursor_rect {
                    cursor_rect = Some(r);
                }
            }
        }
        (active, cursor_rect)
    }

    /// Sends one event built by `build(ti_id)` followed by `zwp_text_input_v3.done(commit_serial)`
    /// to every active `zwp_text_input_v3` on the focused surface. Returns `true` if delivered.
    fn send_active_text_inputs(&self, mut build: impl FnMut(u32) -> WireEncoder) -> bool {
        let Some(focus) = self.keyboard_focus else {
            return false;
        };
        let Some(client) = self.clients.get(&focus.client_id) else {
            return false;
        };
        let mut delivered = false;
        for (&ti_id, ti) in &client.text_inputs {
            if ti.is_active_for(focus.surface_id) {
                client.send(build(ti_id));
                let mut done = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_DONE);
                done.u32(ti.commit_serial);
                client.send(done);
                delivered = true;
            }
        }
        delivered
    }

    /// Returns whether the currently focused surface has an enabled `zwp_text_input_v3`.
    pub(crate) fn ime_active(&self) -> bool {
        self.compute_ime_state().0
    }

    /// Delivers a `zwp_text_input_v3.preedit_string` + `done` event to the focused surface if
    /// text-input-v3 is enabled. Returns `true` if delivered.
    pub(crate) fn ime_preedit(
        &mut self,
        text: Option<&str>,
        cursor_begin: i32,
        cursor_end: i32,
    ) -> bool {
        let truncated = text.map(|s| truncate_utf8(s, MAX_IME_BYTES));
        let (cb, ce) = match truncated {
            Some(s) => {
                let b = clamp_char_boundary(s, cursor_begin) as i32;
                let e = clamp_char_boundary(s, cursor_end).max(b as usize) as i32;
                (b, e)
            }
            None => (0, 0),
        };
        self.send_active_text_inputs(|ti_id| {
            let mut pre = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_PREEDIT_STRING);
            pre.opt_string(truncated).i32(cb).i32(ce);
            pre
        })
    }

    /// Delivers a `zwp_text_input_v3.commit_string` + `done` event to the focused surface if
    /// text-input-v3 is enabled. Returns `true` if delivered.
    pub(crate) fn ime_commit(&mut self, text: &str) -> bool {
        let truncated = truncate_utf8(text, MAX_IME_BYTES);
        self.send_active_text_inputs(|ti_id| {
            let mut cm = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_COMMIT_STRING);
            cm.opt_string(Some(truncated));
            cm
        })
    }

    /// Delivers `zwp_text_input_v3.delete_surrounding_text(before_bytes, after_bytes)` + `done`
    /// directly using UTF-8 byte lengths. Returns `true` if delivered.
    pub(crate) fn ime_delete_surrounding(&mut self, before_bytes: u32, after_bytes: u32) -> bool {
        self.send_active_text_inputs(|ti_id| {
            let mut del = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_DELETE_SURROUNDING_TEXT);
            del.u32(before_bytes).u32(after_bytes);
            del
        })
    }

    /// Commits `text` through `zwp_text_input_v3` when active and no Ctrl/Alt/Super modifier is
    /// latched (and not a lone newline/CR), otherwise falls back to synthesizing `wl_keyboard`
    /// key events for ASCII characters combined with `mods_mask`.
    pub(crate) fn ime_commit_or_fallback(&mut self, text: &str, mods_mask: u32, time_ms: u32) {
        if text.is_empty() {
            return;
        }
        // Single Enter/Return always routes through wl_keyboard so terminals (foot) receive CR
        // rather than a literal LF and dialog buttons activate reliably.
        let use_text_input = mods_mask == 0 && text != "\n" && text != "\r";
        if use_text_input && self.ime_commit(text) {
            return;
        }
        self.synthesize_ascii_keys(text, mods_mask, time_ms);
    }

    /// Deletes `before_utf16` / `after_utf16` UTF-16 code units around the cursor via
    /// `zwp_text_input_v3.delete_surrounding_text` when the focused client supplied surrounding
    /// text; otherwise synthesizes `KEY_BACKSPACE` / `KEY_DELETE` via `wl_keyboard`.
    pub(crate) fn ime_delete_surrounding_or_fallback(
        &mut self,
        before_utf16: u32,
        after_utf16: u32,
        time_ms: u32,
    ) {
        if before_utf16 == 0 && after_utf16 == 0 {
            return;
        }
        let mut delivered = false;
        if let Some(focus) = self.keyboard_focus
            && let Some(client) = self.clients.get_mut(&focus.client_id)
        {
            let mut sends = Vec::new();
            for (&ti_id, ti) in &mut client.text_inputs {
                if ti.is_active_for(focus.surface_id) && !ti.surrounding_text.is_empty() {
                    let (bb, ab) = utf16_counts_to_utf8_bytes(
                        &ti.surrounding_text,
                        ti.surrounding_cursor,
                        before_utf16,
                        after_utf16,
                    );
                    if bb > 0 || ab > 0 {
                        let start = ti.surrounding_cursor.saturating_sub(bb as usize);
                        let end =
                            (ti.surrounding_cursor + ab as usize).min(ti.surrounding_text.len());
                        if ti.surrounding_text.is_char_boundary(start)
                            && ti.surrounding_text.is_char_boundary(end)
                            && start <= end
                        {
                            ti.surrounding_text.replace_range(start..end, "");
                            ti.surrounding_cursor = start;
                        }
                        sends.push((ti_id, bb, ab, ti.commit_serial));
                        delivered = true;
                    }
                }
            }
            for (ti_id, bb, ab, serial) in sends {
                let mut del =
                    WireEncoder::new(ti_id, zwp_text_input_v3::EVT_DELETE_SURROUNDING_TEXT);
                del.u32(bb).u32(ab);
                client.send(del);

                let mut done = WireEncoder::new(ti_id, zwp_text_input_v3::EVT_DONE);
                done.u32(serial);
                client.send(done);
            }
        }
        if delivered {
            return;
        }
        // Fallback: synthesize Backspace/Delete key presses (capped to guard abusive IME counts).
        let prev_mods = self.mods;
        if prev_mods.0 != 0 {
            self.modifiers(0, prev_mods.1, prev_mods.2, prev_mods.3);
        }
        for _ in 0..before_utf16.min(MAX_FALLBACK_DELETES) {
            self.key(KEY_BACKSPACE, true, time_ms);
            self.key(KEY_BACKSPACE, false, time_ms);
        }
        for _ in 0..after_utf16.min(MAX_FALLBACK_DELETES) {
            self.key(KEY_DELETE, true, time_ms);
            self.key(KEY_DELETE, false, time_ms);
        }
        if prev_mods != self.mods {
            self.modifiers(prev_mods.0, prev_mods.1, prev_mods.2, prev_mods.3);
        }
    }

    fn synthesize_ascii_keys(&mut self, text: &str, mods_mask: u32, time_ms: u32) {
        let prev_mods = self.mods;
        for ch in text.chars() {
            let Some((keycode, needs_shift)) = ascii_char_to_evdev(ch) else {
                continue;
            };
            let depressed = mods_mask | if needs_shift { MOD_SHIFT } else { 0 };
            self.modifiers(depressed, prev_mods.1, prev_mods.2, prev_mods.3);
            self.key(keycode, true, time_ms);
            self.key(keycode, false, time_ms);
        }
        self.modifiers(prev_mods.0, prev_mods.1, prev_mods.2, prev_mods.3);
    }
}
