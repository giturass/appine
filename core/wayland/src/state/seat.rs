//! `wl_seat` (`wl_pointer`, `wl_keyboard`, `wl_touch`) protocol handlers, popup grab dismissal,
//! and host input injection.

use appine_kernel::display::HostFd;

use crate::keymap;
use crate::protocol::{
    WL_DISPLAY_ID, wl_display, wl_keyboard, wl_pointer, wl_seat, wl_touch, xdg_popup,
};
use crate::scene::LayerKind;
use crate::wire::{Fixed, WireEncoder};

use super::{
    CompositorEffects, CompositorState, CursorState, MAX_SUBSURFACE_DEPTH, Msg, ObjectKind,
    ProtoError, ProtoResult, SurfaceKey, SurfaceRole,
};

/// Maximum simultaneously pressed keys tracked in `wl_keyboard.enter` arrays.
const MAX_PRESSED_KEYS: usize = 256;

impl CompositorState {
    pub(super) fn handle_seat(
        &mut self,
        client_id: u64,
        seat_id: u32,
        version: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        match opcode {
            wl_seat::REQ_GET_POINTER => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(seat_id, payload, &mut client.rx_fds);
                let id = msg.new_id()?;
                msg.finish()?;
                if client.alloc_object(id, ObjectKind::Pointer { version }) {
                    client.pointers.push((id, version));
                }
                Ok(())
            }
            wl_seat::REQ_GET_KEYBOARD => {
                let serial = self.alloc_serial();
                let kb_focus = self.keyboard_focus;
                let pressed_keys = self.pressed_keys.clone();
                let mods = self.mods;
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(seat_id, payload, &mut client.rx_fds);
                let id = msg.new_id()?;
                msg.finish()?;
                if !client.alloc_object(id, ObjectKind::Keyboard { version }) {
                    return Ok(());
                }
                client.keyboards.push((id, version));

                match keymap::create_keymap_memfd() {
                    Ok((fd, size)) => {
                        let mut km = WireEncoder::new(id, wl_keyboard::EVT_KEYMAP);
                        km.u32(wl_keyboard::KEYMAP_FORMAT_XKB_V1)
                            .fd(HostFd::Memfd(fd))
                            .u32(size);
                        client.send(km);
                    }
                    Err(e) => {
                        return Err(ProtoError::new(
                            WL_DISPLAY_ID,
                            wl_display::ERR_NO_MEMORY,
                            format!("failed to create keymap memfd: {e:?}"),
                        ));
                    }
                }
                if version >= 4 {
                    let mut rep = WireEncoder::new(id, wl_keyboard::EVT_REPEAT_INFO);
                    rep.i32(25).i32(400);
                    client.send(rep);
                }
                if let Some(focus) = kb_focus
                    && focus.client_id == client_id
                {
                    let mut enter = WireEncoder::new(id, wl_keyboard::EVT_ENTER);
                    enter
                        .u32(serial)
                        .u32(focus.surface_id)
                        .u32_array(&pressed_keys);
                    client.send(enter);

                    let mut mod_ev = WireEncoder::new(id, wl_keyboard::EVT_MODIFIERS);
                    mod_ev
                        .u32(serial)
                        .u32(mods.0)
                        .u32(mods.1)
                        .u32(mods.2)
                        .u32(mods.3);
                    client.send(mod_ev);
                }
                Ok(())
            }
            wl_seat::REQ_GET_TOUCH => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(seat_id, payload, &mut client.rx_fds);
                let id = msg.new_id()?;
                msg.finish()?;
                if client.alloc_object(id, ObjectKind::Touch { version }) {
                    client.touches.push((id, version));
                }
                Ok(())
            }
            wl_seat::REQ_RELEASE => {
                let client = self.client_mut(client_id);
                Msg::new(seat_id, payload, &mut client.rx_fds).finish()?;
                client.destroy_object(seat_id);
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(seat_id, "wl_seat", opcode)),
        }
    }

    pub(super) fn handle_pointer(
        &mut self,
        client_id: u64,
        pointer_id: u32,
        opcode: u16,
        payload: &[u8],
        effects: &mut CompositorEffects,
    ) -> ProtoResult {
        match opcode {
            wl_pointer::REQ_SET_CURSOR => {
                let has_pointer_focus =
                    self.pointer_focus.is_some_and(|f| f.client_id == client_id);
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(pointer_id, payload, &mut client.rx_fds);
                let (_serial, surface_id, hotspot_x, hotspot_y) =
                    (msg.u32()?, msg.object()?, msg.i32()?, msg.i32()?);
                msg.finish()?;

                if !has_pointer_focus {
                    return Ok(());
                }
                if surface_id == 0 {
                    if self.cursor.is_some_and(|c| c.client_id == client_id) {
                        self.cursor = None;
                        effects.request_frame = true;
                    }
                    return Ok(());
                }
                let surf = client
                    .surfaces
                    .get_mut(&surface_id)
                    .ok_or_else(|| ProtoError::invalid_object("wl_surface", surface_id))?;
                if surf.role != SurfaceRole::None && surf.role != SurfaceRole::Cursor {
                    return Err(ProtoError::new(
                        pointer_id,
                        wl_pointer::ERR_ROLE,
                        "surface already has a non-cursor role",
                    ));
                }
                surf.role = SurfaceRole::Cursor;
                self.cursor = Some(CursorState {
                    client_id,
                    surface_id,
                    hotspot_x,
                    hotspot_y,
                });
                effects.request_frame = true;
                Ok(())
            }
            wl_pointer::REQ_RELEASE => {
                let client = self.client_mut(client_id);
                Msg::new(pointer_id, payload, &mut client.rx_fds).finish()?;
                client.pointers.retain(|(id, _)| *id != pointer_id);
                client.destroy_object(pointer_id);
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(pointer_id, "wl_pointer", opcode)),
        }
    }

    pub(super) fn handle_keyboard(
        &mut self,
        client_id: u64,
        kb_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        if opcode != wl_keyboard::REQ_RELEASE {
            return Err(ProtoError::unknown_opcode(kb_id, "wl_keyboard", opcode));
        }
        let client = self.client_mut(client_id);
        Msg::new(kb_id, payload, &mut client.rx_fds).finish()?;
        client.keyboards.retain(|(id, _)| *id != kb_id);
        client.destroy_object(kb_id);
        Ok(())
    }

    pub(super) fn handle_touch(
        &mut self,
        client_id: u64,
        touch_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        if opcode != wl_touch::REQ_RELEASE {
            return Err(ProtoError::unknown_opcode(touch_id, "wl_touch", opcode));
        }
        let client = self.client_mut(client_id);
        Msg::new(touch_id, payload, &mut client.rx_fds).finish()?;
        client.touches.retain(|(id, _)| *id != touch_id);
        client.destroy_object(touch_id);
        Ok(())
    }

    fn surface_belongs_to_popup(&self, skey: SurfaceKey) -> bool {
        let Some(client) = self.clients.get(&skey.client_id) else {
            return false;
        };
        let mut cur = skey.surface_id;
        for _ in 0..=MAX_SUBSURFACE_DEPTH {
            let Some(surf) = client.surfaces.get(&cur) else {
                return false;
            };
            match surf.role {
                SurfaceRole::XdgPopup { .. } => return true,
                SurfaceRole::Subsurface {
                    parent_surface_id, ..
                } => cur = parent_surface_id,
                _ => return false,
            }
        }
        false
    }

    fn hit_inside_popup(&self, hit: Option<(SurfaceKey, f64, f64, LayerKind)>) -> bool {
        hit.is_some_and(|(skey, _, _, kind)| {
            kind == LayerKind::Popup || self.surface_belongs_to_popup(skey)
        })
    }

    pub(super) fn dismiss_all_popups(&mut self, effects: &mut CompositorEffects) {
        let grabs: Vec<(u64, u32)> = self.popup_grabs.drain(..).rev().collect();
        for (cid, pid) in grabs {
            if let Some(client) = self.clients.get_mut(&cid)
                && let Some(p) = client.popups.get_mut(&pid)
            {
                p.grabbed = false;
                client.send(WireEncoder::new(pid, xdg_popup::EVT_POPUP_DONE));
                effects.request_frame = true;
            }
        }
    }

    pub(crate) fn set_cursor_visible(&mut self, visible: bool) -> CompositorEffects {
        let mut effects = CompositorEffects::default();
        if self.cursor_visible != visible {
            self.cursor_visible = visible;
            effects.request_frame = true;
        }
        effects
    }

    pub(crate) fn pointer_motion_delta(
        &mut self,
        dx: f64,
        dy: f64,
        time_ms: u32,
    ) -> CompositorEffects {
        if !dx.is_finite() || !dy.is_finite() {
            return CompositorEffects::default();
        }
        let nx = self.pointer_pos.0 + dx;
        let ny = self.pointer_pos.1 + dy;
        self.pointer_motion(nx, ny, time_ms)
    }

    pub(crate) fn pointer_motion(&mut self, x: f64, y: f64, time_ms: u32) -> CompositorEffects {
        let mut effects = CompositorEffects::default();
        if !x.is_finite() || !y.is_finite() {
            return effects;
        }
        let max_x = self.output.logical_width().saturating_sub(1).max(0) as f64;
        let max_y = self.output.logical_height().saturating_sub(1).max(0) as f64;
        let next = (x.clamp(0.0, max_x), y.clamp(0.0, max_y));
        if next != self.pointer_pos || !self.cursor_visible {
            self.pointer_pos = next;
            self.cursor_visible = true;
            effects.request_frame = true;
        }

        let hit = self.hit_test(self.pointer_pos.0, self.pointer_pos.1);
        let new_focus = hit.map(|(k, _, _, _)| k);

        if new_focus != self.pointer_focus {
            if let Some(old) = self.pointer_focus.take() {
                let serial = self.alloc_serial();
                if let Some(client) = self.clients.get(&old.client_id) {
                    for &(pid, ver) in &client.pointers {
                        let mut leave = WireEncoder::new(pid, wl_pointer::EVT_LEAVE);
                        leave.u32(serial).u32(old.surface_id);
                        client.send(leave);
                        if ver >= 5 {
                            client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
                        }
                    }
                }
            }
            if let Some((skey, lx, ly, _)) = hit {
                self.pointer_focus = Some(skey);
                let serial = self.alloc_serial();
                if let Some(client) = self.clients.get(&skey.client_id) {
                    for &(pid, ver) in &client.pointers {
                        let mut enter = WireEncoder::new(pid, wl_pointer::EVT_ENTER);
                        enter
                            .u32(serial)
                            .u32(skey.surface_id)
                            .fixed(Fixed::from_f64(lx))
                            .fixed(Fixed::from_f64(ly));
                        client.send(enter);
                        if ver >= 5 {
                            client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
                        }
                    }
                }
            }
        } else if let Some((skey, lx, ly, _)) = hit
            && let Some(client) = self.clients.get(&skey.client_id)
        {
            for &(pid, ver) in &client.pointers {
                let mut mot = WireEncoder::new(pid, wl_pointer::EVT_MOTION);
                mot.u32(time_ms)
                    .fixed(Fixed::from_f64(lx))
                    .fixed(Fixed::from_f64(ly));
                client.send(mot);
                if ver >= 5 {
                    client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
                }
            }
        }

        effects
    }

    pub(crate) fn pointer_button(
        &mut self,
        button: u32,
        pressed: bool,
        time_ms: u32,
    ) -> CompositorEffects {
        let mut effects = CompositorEffects::default();
        let hit = self.hit_test(self.pointer_pos.0, self.pointer_pos.1);

        if pressed && !self.popup_grabs.is_empty() && !self.hit_inside_popup(hit) {
            self.dismiss_all_popups(&mut effects);
        }

        if hit.map(|(k, _, _, _)| k) != self.pointer_focus {
            effects.merge(self.pointer_motion(self.pointer_pos.0, self.pointer_pos.1, time_ms));
        }

        if let Some(focus) = self.pointer_focus {
            let serial = self.alloc_serial();
            let state = if pressed {
                wl_pointer::BUTTON_PRESSED
            } else {
                wl_pointer::BUTTON_RELEASED
            };
            if let Some(client) = self.clients.get(&focus.client_id) {
                for &(pid, ver) in &client.pointers {
                    let mut btn = WireEncoder::new(pid, wl_pointer::EVT_BUTTON);
                    btn.u32(serial).u32(time_ms).u32(button).u32(state);
                    client.send(btn);
                    if ver >= 5 {
                        client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
                    }
                }
            }
        }
        effects
    }

    fn send_pointer_axis_source(client: &super::ClientState, pid: u32, ver: u32, source: u32) {
        if ver >= 5 && source <= wl_pointer::AXIS_SOURCE_WHEEL_TILT {
            let mut src = WireEncoder::new(pid, wl_pointer::EVT_AXIS_SOURCE);
            src.u32(source);
            client.send(src);
        }
    }

    fn send_pointer_axis_component(
        client: &super::ClientState,
        pid: u32,
        ver: u32,
        axis: u32,
        value: Fixed,
        discrete: i32,
        time_ms: u32,
    ) {
        if discrete != 0 {
            if ver >= 8 {
                let mut v120 = WireEncoder::new(pid, wl_pointer::EVT_AXIS_VALUE120);
                v120.u32(axis).i32(discrete.saturating_mul(120));
                client.send(v120);
            } else if ver >= 5 {
                let mut disc = WireEncoder::new(pid, wl_pointer::EVT_AXIS_DISCRETE);
                disc.u32(axis).i32(discrete);
                client.send(disc);
            }
        }
        let mut ax = WireEncoder::new(pid, wl_pointer::EVT_AXIS);
        ax.u32(time_ms).u32(axis).fixed(value);
        client.send(ax);
    }

    pub(crate) fn pointer_axis(
        &mut self,
        horizontal: bool,
        value: f64,
        discrete: i32,
        source: u32,
        time_ms: u32,
    ) -> CompositorEffects {
        if horizontal {
            self.pointer_axis_frame(value, 0.0, discrete, 0, source, time_ms)
        } else {
            self.pointer_axis_frame(0.0, value, 0, discrete, source, time_ms)
        }
    }

    pub(crate) fn pointer_axis_frame(
        &mut self,
        dx: f64,
        dy: f64,
        discrete_x: i32,
        discrete_y: i32,
        source: u32,
        time_ms: u32,
    ) -> CompositorEffects {
        let mut effects = CompositorEffects::default();
        let axis_value = |v: f64, discrete: i32| {
            v.is_finite()
                .then(|| Fixed::from_f64(v))
                .filter(|&f| f != Fixed::ZERO || discrete != 0)
        };
        let x = axis_value(dx, discrete_x);
        let y = axis_value(dy, discrete_y);
        if x.is_none() && y.is_none() {
            return effects;
        }
        let hit = self.hit_test(self.pointer_pos.0, self.pointer_pos.1);
        if hit.map(|(k, _, _, _)| k) != self.pointer_focus {
            effects.merge(self.pointer_motion(self.pointer_pos.0, self.pointer_pos.1, time_ms));
        }
        let Some(focus) = self.pointer_focus else {
            return effects;
        };
        if let Some(client) = self.clients.get(&focus.client_id) {
            let axes = [
                (wl_pointer::AXIS_VERTICAL_SCROLL, y, discrete_y),
                (wl_pointer::AXIS_HORIZONTAL_SCROLL, x, discrete_x),
            ];
            for &(pid, ver) in &client.pointers {
                Self::send_pointer_axis_source(client, pid, ver, source);
                for (axis, value, discrete) in axes {
                    if let Some(val) = value {
                        Self::send_pointer_axis_component(
                            client, pid, ver, axis, val, discrete, time_ms,
                        );
                    }
                }
                if ver >= 5 {
                    client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
                }
            }
        }
        effects
    }

    pub(crate) fn pointer_axis_stop(
        &mut self,
        stop_x: bool,
        stop_y: bool,
        source: u32,
        time_ms: u32,
    ) {
        if !stop_x && !stop_y {
            return;
        }
        let Some(focus) = self.pointer_focus else {
            return;
        };
        if let Some(client) = self.clients.get(&focus.client_id) {
            let stops = [
                (wl_pointer::AXIS_VERTICAL_SCROLL, stop_y),
                (wl_pointer::AXIS_HORIZONTAL_SCROLL, stop_x),
            ];
            for &(pid, ver) in &client.pointers {
                if ver < 5 {
                    continue;
                }
                Self::send_pointer_axis_source(client, pid, ver, source);
                for (axis, active) in stops {
                    if active {
                        let mut stop = WireEncoder::new(pid, wl_pointer::EVT_AXIS_STOP);
                        stop.u32(time_ms).u32(axis);
                        client.send(stop);
                    }
                }
                client.send(WireEncoder::new(pid, wl_pointer::EVT_FRAME));
            }
        }
    }

    pub(crate) fn key(&mut self, linux_keycode: u32, pressed: bool, time_ms: u32) {
        if pressed {
            if !self.pressed_keys.contains(&linux_keycode)
                && self.pressed_keys.len() < MAX_PRESSED_KEYS
            {
                self.pressed_keys.push(linux_keycode);
            }
        } else {
            self.pressed_keys.retain(|&k| k != linux_keycode);
        }
        let Some(focus) = self.keyboard_focus else {
            return;
        };
        let serial = self.alloc_serial();
        let state = if pressed {
            wl_keyboard::KEY_STATE_PRESSED
        } else {
            wl_keyboard::KEY_STATE_RELEASED
        };
        if let Some(client) = self.clients.get(&focus.client_id) {
            for &(kb_id, _) in &client.keyboards {
                let mut ev = WireEncoder::new(kb_id, wl_keyboard::EVT_KEY);
                ev.u32(serial).u32(time_ms).u32(linux_keycode).u32(state);
                client.send(ev);
            }
        }
    }

    pub(crate) fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        let new_mods = (depressed, latched, locked, group);
        if new_mods == self.mods {
            return;
        }
        self.mods = new_mods;
        let Some(focus) = self.keyboard_focus else {
            return;
        };
        let serial = self.alloc_serial();
        if let Some(client) = self.clients.get(&focus.client_id) {
            for &(kb_id, _) in &client.keyboards {
                let mut ev = WireEncoder::new(kb_id, wl_keyboard::EVT_MODIFIERS);
                ev.u32(serial)
                    .u32(depressed)
                    .u32(latched)
                    .u32(locked)
                    .u32(group);
                client.send(ev);
            }
        }
    }

    pub(crate) fn touch_down(
        &mut self,
        id: i32,
        x: f64,
        y: f64,
        time_ms: u32,
    ) -> CompositorEffects {
        let mut effects = CompositorEffects::default();
        if !x.is_finite() || !y.is_finite() {
            return effects;
        }
        let hit = self.hit_test(x, y);
        if !self.popup_grabs.is_empty() && !self.hit_inside_popup(hit) {
            self.dismiss_all_popups(&mut effects);
        }
        let Some((skey, lx, ly, _)) = hit else {
            return effects;
        };
        self.touch_points.insert(id, skey);
        let serial = self.alloc_serial();
        if let Some(client) = self.clients.get(&skey.client_id) {
            for &(tid, _) in &client.touches {
                let mut ev = WireEncoder::new(tid, wl_touch::EVT_DOWN);
                ev.u32(serial)
                    .u32(time_ms)
                    .u32(skey.surface_id)
                    .i32(id)
                    .fixed(Fixed::from_f64(lx))
                    .fixed(Fixed::from_f64(ly));
                client.send(ev);
            }
        }
        effects
    }

    pub(crate) fn touch_motion(&mut self, id: i32, x: f64, y: f64, time_ms: u32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let Some(&skey) = self.touch_points.get(&id) else {
            return;
        };
        let layers = self.build_layers_with_keys();
        let origin = layers
            .iter()
            .find(|(k, _)| *k == skey)
            .map(|(_, l)| (l.dst_rect.x, l.dst_rect.y))
            .unwrap_or((0, 0));
        let (lx, ly) = (x - origin.0 as f64, y - origin.1 as f64);
        if let Some(client) = self.clients.get(&skey.client_id) {
            for &(tid, _) in &client.touches {
                let mut ev = WireEncoder::new(tid, wl_touch::EVT_MOTION);
                ev.u32(time_ms)
                    .i32(id)
                    .fixed(Fixed::from_f64(lx))
                    .fixed(Fixed::from_f64(ly));
                client.send(ev);
            }
        }
    }

    pub(crate) fn touch_up(&mut self, id: i32, time_ms: u32) {
        let Some(skey) = self.touch_points.remove(&id) else {
            return;
        };
        let serial = self.alloc_serial();
        if let Some(client) = self.clients.get(&skey.client_id) {
            for &(tid, _) in &client.touches {
                let mut ev = WireEncoder::new(tid, wl_touch::EVT_UP);
                ev.u32(serial).u32(time_ms).i32(id);
                client.send(ev);
            }
        }
    }

    pub(crate) fn touch_frame(&mut self) {
        for client in self.clients.values() {
            for &(tid, _) in &client.touches {
                client.send(WireEncoder::new(tid, wl_touch::EVT_FRAME));
            }
        }
    }

    pub(crate) fn touch_cancel(&mut self) {
        let mut cids = Vec::new();
        for (_, skey) in self.touch_points.drain() {
            if !cids.contains(&skey.client_id) {
                cids.push(skey.client_id);
            }
        }
        for cid in cids {
            if let Some(client) = self.clients.get(&cid) {
                for &(tid, _) in &client.touches {
                    client.send(WireEncoder::new(tid, wl_touch::EVT_CANCEL));
                }
            }
        }
    }
}
