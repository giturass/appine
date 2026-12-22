//! `xdg-shell` (`xdg_wm_base`, `xdg_positioner`, `xdg_surface`, `xdg_toplevel`, `xdg_popup`) and
//! `zxdg_decoration_manager_v1` state, constraint positioning, protocol handlers, and configure
//! emitters.

use std::collections::VecDeque;

use crate::protocol::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base, zxdg_decoration_manager_v1,
    zxdg_toplevel_decoration_v1,
};
use crate::scene::Rect;
use crate::wire::WireEncoder;

use super::{
    CompositorEffects, CompositorState, Msg, ObjectKind, ProtoError, ProtoResult, SurfaceRole,
};

#[derive(Default, Clone, Copy)]
pub(super) struct PositionerState {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) anchor_rect: Rect,
    pub(super) anchor: u32,
    pub(super) gravity: u32,
    pub(super) constraint_adjustment: u32,
    pub(super) offset_x: i32,
    pub(super) offset_y: i32,
    pub(super) reactive: bool,
}

impl PositionerState {
    pub(super) fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.anchor_rect.width >= 0
            && self.anchor_rect.height >= 0
    }

    fn place_raw(&self, anchor: u32, gravity: u32, offset_x: i64, offset_y: i64) -> (i64, i64) {
        let ar_x = self.anchor_rect.x as i64;
        let ar_y = self.anchor_rect.y as i64;
        let ar_w = self.anchor_rect.width as i64;
        let ar_h = self.anchor_rect.height as i64;
        let w = self.width as i64;
        let h = self.height as i64;

        let ax = match anchor {
            xdg_positioner::ANCHOR_LEFT
            | xdg_positioner::ANCHOR_TOP_LEFT
            | xdg_positioner::ANCHOR_BOTTOM_LEFT => ar_x,
            xdg_positioner::ANCHOR_RIGHT
            | xdg_positioner::ANCHOR_TOP_RIGHT
            | xdg_positioner::ANCHOR_BOTTOM_RIGHT => ar_x + ar_w,
            _ => ar_x + ar_w / 2,
        };
        let ay = match anchor {
            xdg_positioner::ANCHOR_TOP
            | xdg_positioner::ANCHOR_TOP_LEFT
            | xdg_positioner::ANCHOR_TOP_RIGHT => ar_y,
            xdg_positioner::ANCHOR_BOTTOM
            | xdg_positioner::ANCHOR_BOTTOM_LEFT
            | xdg_positioner::ANCHOR_BOTTOM_RIGHT => ar_y + ar_h,
            _ => ar_y + ar_h / 2,
        };

        let gx = match gravity {
            xdg_positioner::GRAVITY_LEFT
            | xdg_positioner::GRAVITY_TOP_LEFT
            | xdg_positioner::GRAVITY_BOTTOM_LEFT => ax - w,
            xdg_positioner::GRAVITY_RIGHT
            | xdg_positioner::GRAVITY_TOP_RIGHT
            | xdg_positioner::GRAVITY_BOTTOM_RIGHT => ax,
            _ => ax - w / 2,
        };
        let gy = match gravity {
            xdg_positioner::GRAVITY_TOP
            | xdg_positioner::GRAVITY_TOP_LEFT
            | xdg_positioner::GRAVITY_TOP_RIGHT => ay - h,
            xdg_positioner::GRAVITY_BOTTOM
            | xdg_positioner::GRAVITY_BOTTOM_LEFT
            | xdg_positioner::GRAVITY_BOTTOM_RIGHT => ay,
            _ => ay - h / 2,
        };

        (gx + offset_x, gy + offset_y)
    }

    /// Computes popup geometry relative to parent's window geometry origin, constrained to output
    /// logical bounds `(0, 0, out_w, out_h)`.
    pub(super) fn compute_rect(
        &self,
        parent_geo_origin: (i32, i32),
        out_w: i32,
        out_h: i32,
    ) -> Rect {
        let px = parent_geo_origin.0 as i64;
        let py = parent_geo_origin.1 as i64;
        let ow = out_w as i64;
        let oh = out_h as i64;
        let ox = self.offset_x as i64;
        let oy = self.offset_y as i64;

        let (rx, ry) = self.place_raw(self.anchor, self.gravity, ox, oy);
        let mut gx = px + rx;
        let mut gy = py + ry;
        let mut w = self.width as i64;
        let mut h = self.height as i64;

        constrain_axis(
            &mut gx,
            &mut w,
            ow,
            self.constraint_adjustment,
            [
                xdg_positioner::CONSTRAINT_FLIP_X,
                xdg_positioner::CONSTRAINT_SLIDE_X,
                xdg_positioner::CONSTRAINT_RESIZE_X,
            ],
            || {
                px + self
                    .place_raw(flip_x(self.anchor), flip_x(self.gravity), -ox, oy)
                    .0
            },
        );
        constrain_axis(
            &mut gy,
            &mut h,
            oh,
            self.constraint_adjustment,
            [
                xdg_positioner::CONSTRAINT_FLIP_Y,
                xdg_positioner::CONSTRAINT_SLIDE_Y,
                xdg_positioner::CONSTRAINT_RESIZE_Y,
            ],
            || {
                py + self
                    .place_raw(flip_y(self.anchor), flip_y(self.gravity), ox, -oy)
                    .1
            },
        );

        Rect::new(
            (gx - px).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            (gy - py).clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            w.clamp(1, i32::MAX as i64) as i32,
            h.clamp(1, i32::MAX as i64) as i32,
        )
    }
}

fn constrain_axis(
    pos: &mut i64,
    size: &mut i64,
    bound: i64,
    adj: u32,
    [flip_bit, slide_bit, resize_bit]: [u32; 3],
    flipped_pos: impl FnOnce() -> i64,
) {
    if *pos >= 0 && *pos + *size <= bound {
        return;
    }
    if (adj & flip_bit) != 0 {
        let cand = flipped_pos();
        if cand >= 0 && cand + *size <= bound {
            *pos = cand;
        }
    }
    if (*pos < 0 || *pos + *size > bound) && (adj & slide_bit) != 0 {
        if *pos + *size > bound {
            *pos = bound - *size;
        }
        if *pos < 0 {
            *pos = 0;
        }
    }
    if (*pos < 0 || *pos + *size > bound) && (adj & resize_bit) != 0 {
        let start = (*pos).max(0);
        let end = (*pos + *size).min(bound);
        *pos = start;
        *size = (end - start).max(1);
    }
}

/// Flips horizontal component of `xdg_positioner` anchor/gravity enums (which share identical numbering).
fn flip_x(v: u32) -> u32 {
    match v {
        xdg_positioner::ANCHOR_LEFT => xdg_positioner::ANCHOR_RIGHT,
        xdg_positioner::ANCHOR_RIGHT => xdg_positioner::ANCHOR_LEFT,
        xdg_positioner::ANCHOR_TOP_LEFT => xdg_positioner::ANCHOR_TOP_RIGHT,
        xdg_positioner::ANCHOR_TOP_RIGHT => xdg_positioner::ANCHOR_TOP_LEFT,
        xdg_positioner::ANCHOR_BOTTOM_LEFT => xdg_positioner::ANCHOR_BOTTOM_RIGHT,
        xdg_positioner::ANCHOR_BOTTOM_RIGHT => xdg_positioner::ANCHOR_BOTTOM_LEFT,
        other => other,
    }
}

fn flip_y(v: u32) -> u32 {
    match v {
        xdg_positioner::ANCHOR_TOP => xdg_positioner::ANCHOR_BOTTOM,
        xdg_positioner::ANCHOR_BOTTOM => xdg_positioner::ANCHOR_TOP,
        xdg_positioner::ANCHOR_TOP_LEFT => xdg_positioner::ANCHOR_BOTTOM_LEFT,
        xdg_positioner::ANCHOR_BOTTOM_LEFT => xdg_positioner::ANCHOR_TOP_LEFT,
        xdg_positioner::ANCHOR_TOP_RIGHT => xdg_positioner::ANCHOR_BOTTOM_RIGHT,
        xdg_positioner::ANCHOR_BOTTOM_RIGHT => xdg_positioner::ANCHOR_TOP_RIGHT,
        other => other,
    }
}

/// Maximum unacknowledged `xdg_surface.configure` serials retained per surface.
const MAX_PENDING_SERIALS: usize = 256;

fn send_xdg_configure(client: &mut super::ClientState, xdg_id: u32, serial: u32) {
    if let Some(xs) = client.xdg_surfaces.get_mut(&xdg_id) {
        if xs.pending_serials.len() >= MAX_PENDING_SERIALS {
            xs.pending_serials.pop_front();
        }
        xs.pending_serials.push_back(serial);
    }
    let mut xcfg = WireEncoder::new(xdg_id, xdg_surface::EVT_CONFIGURE);
    xcfg.u32(serial);
    client.send(xcfg);
}

/// Validates that `xdg_id` and its underlying `wl_surface` have no assigned role yet and returns
/// the underlying `wl_surface` ID.
fn ensure_xdg_surface_unroled(client: &super::ClientState, xdg_id: u32) -> ProtoResult<u32> {
    let xs = client
        .xdg_surfaces
        .get(&xdg_id)
        .ok_or_else(|| ProtoError::invalid_object("xdg_surface", xdg_id))?;
    if xs.role_obj_id.is_some() {
        return Err(ProtoError::new(
            xdg_id,
            xdg_surface::ERR_ALREADY_CONSTRUCTED,
            "xdg_surface already has a role",
        ));
    }
    if client
        .surfaces
        .get(&xs.surface_id)
        .is_some_and(|s| s.role != SurfaceRole::None)
    {
        return Err(ProtoError::new(
            xdg_id,
            xdg_surface::ERR_ALREADY_CONSTRUCTED,
            "surface already has a role",
        ));
    }
    Ok(xs.surface_id)
}

pub(super) struct XdgSurfaceState {
    pub(super) surface_id: u32,
    pub(super) role_obj_id: Option<u32>,
    pub(super) initial_configure_sent: bool,
    pub(super) configured: bool,
    pub(super) pending_serials: VecDeque<u32>,
}

pub(super) struct ToplevelState {
    pub(super) window_id: u64,
    pub(super) xdg_surface_id: u32,
    pub(super) surface_id: u32,
    pub(super) version: u32,
    pub(super) title: String,
    pub(super) app_id: String,
    pub(super) parent_toplevel_id: Option<u32>,
    pub(super) decoration_id: Option<u32>,
    pub(super) fullscreen: bool,
    pub(super) mapped: bool,
}

pub(super) struct PopupState {
    pub(super) xdg_surface_id: u32,
    pub(super) surface_id: u32,
    pub(super) parent_xdg_surface_id: u32,
    pub(super) version: u32,
    pub(super) geometry_rel_parent: Rect,
    pub(super) positioner: PositionerState,
    pub(super) grabbed: bool,
    pub(super) mapped: bool,
}

impl CompositorState {
    pub(super) fn handle_xdg_wm_base(
        &mut self,
        client_id: u64,
        wm_id: u32,
        version: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        let client = self.client_mut(client_id);
        let mut msg = Msg::new(wm_id, payload, &mut client.rx_fds);
        match opcode {
            xdg_wm_base::REQ_DESTROY => {
                msg.finish()?;
                if !client.xdg_surfaces.is_empty() {
                    return Err(ProtoError::new(
                        wm_id,
                        xdg_wm_base::ERR_DEFUNCT_SURFACES,
                        "xdg_wm_base destroyed while xdg_surfaces remain",
                    ));
                }
                client.destroy_object(wm_id);
                Ok(())
            }
            xdg_wm_base::REQ_CREATE_POSITIONER => {
                let pos_id = msg.new_id()?;
                msg.finish()?;
                if client.alloc_object(pos_id, ObjectKind::XdgPositioner) {
                    client
                        .positioners
                        .insert(pos_id, PositionerState::default());
                }
                Ok(())
            }
            xdg_wm_base::REQ_GET_XDG_SURFACE => {
                let (xdg_id, surface_id) = (msg.new_id()?, msg.object()?);
                msg.finish()?;

                let surf = client
                    .surfaces
                    .get(&surface_id)
                    .ok_or_else(|| ProtoError::invalid_object("wl_surface", surface_id))?;
                if surf.role != SurfaceRole::None
                    || client
                        .xdg_surfaces
                        .values()
                        .any(|x| x.surface_id == surface_id)
                {
                    return Err(ProtoError::new(
                        wm_id,
                        xdg_wm_base::ERR_ROLE,
                        "surface already has a role",
                    ));
                }
                if surf.committed.buffer.is_some() || matches!(surf.pending.buffer, Some(Some(_))) {
                    return Err(ProtoError::new(
                        wm_id,
                        xdg_wm_base::ERR_INVALID_SURFACE_STATE,
                        "surface already has an attached or committed buffer",
                    ));
                }
                if client.alloc_object(xdg_id, ObjectKind::XdgSurface { version }) {
                    client.xdg_surfaces.insert(
                        xdg_id,
                        XdgSurfaceState {
                            surface_id,
                            role_obj_id: None,
                            initial_configure_sent: false,
                            configured: false,
                            pending_serials: VecDeque::new(),
                        },
                    );
                }
                Ok(())
            }
            xdg_wm_base::REQ_PONG => {
                let _serial = msg.u32()?;
                msg.finish()?;
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(wm_id, "xdg_wm_base", opcode)),
        }
    }

    pub(super) fn handle_xdg_positioner(
        &mut self,
        client_id: u64,
        pos_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        let client = self.client_mut(client_id);
        let mut msg = Msg::new(pos_id, payload, &mut client.rx_fds);
        match opcode {
            xdg_positioner::REQ_DESTROY => {
                msg.finish()?;
                client.positioners.remove(&pos_id);
                client.destroy_object(pos_id);
                Ok(())
            }
            xdg_positioner::REQ_SET_SIZE => {
                let (w, h) = (msg.i32()?, msg.i32()?);
                msg.finish()?;
                if w <= 0 || h <= 0 {
                    return Err(ProtoError::new(
                        pos_id,
                        xdg_positioner::ERR_INVALID_INPUT,
                        "xdg_positioner size must be > 0",
                    ));
                }
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.width = w;
                    p.height = h;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_ANCHOR_RECT => {
                let (x, y, w, h) = (msg.i32()?, msg.i32()?, msg.i32()?, msg.i32()?);
                msg.finish()?;
                if w < 0 || h < 0 {
                    return Err(ProtoError::new(
                        pos_id,
                        xdg_positioner::ERR_INVALID_INPUT,
                        "xdg_positioner anchor rect size must be >= 0",
                    ));
                }
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.anchor_rect = Rect::new(x, y, w, h);
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_ANCHOR => {
                let anchor = msg.u32()?;
                msg.finish()?;
                if anchor > xdg_positioner::ANCHOR_BOTTOM_RIGHT {
                    return Err(ProtoError::new(
                        pos_id,
                        xdg_positioner::ERR_INVALID_INPUT,
                        "invalid xdg_positioner anchor",
                    ));
                }
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.anchor = anchor;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_GRAVITY => {
                let gravity = msg.u32()?;
                msg.finish()?;
                if gravity > xdg_positioner::GRAVITY_BOTTOM_RIGHT {
                    return Err(ProtoError::new(
                        pos_id,
                        xdg_positioner::ERR_INVALID_INPUT,
                        "invalid xdg_positioner gravity",
                    ));
                }
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.gravity = gravity;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_CONSTRAINT_ADJUSTMENT => {
                let adj = msg.u32()?;
                msg.finish()?;
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.constraint_adjustment = adj;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_OFFSET => {
                let (x, y) = (msg.i32()?, msg.i32()?);
                msg.finish()?;
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.offset_x = x;
                    p.offset_y = y;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_REACTIVE => {
                msg.finish()?;
                if let Some(p) = client.positioners.get_mut(&pos_id) {
                    p.reactive = true;
                }
                Ok(())
            }
            xdg_positioner::REQ_SET_PARENT_SIZE => {
                let (_w, _h) = (msg.i32()?, msg.i32()?);
                msg.finish()?;
                Ok(())
            }
            xdg_positioner::REQ_SET_PARENT_CONFIGURE => {
                let _serial = msg.u32()?;
                msg.finish()?;
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(pos_id, "xdg_positioner", opcode)),
        }
    }

    pub(super) fn handle_xdg_surface(
        &mut self,
        client_id: u64,
        xdg_id: u32,
        version: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        match opcode {
            xdg_surface::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(xdg_id, payload, &mut client.rx_fds).finish()?;
                if client
                    .xdg_surfaces
                    .get(&xdg_id)
                    .is_some_and(|xs| xs.role_obj_id.is_some())
                {
                    return Err(ProtoError::new(
                        xdg_id,
                        xdg_surface::ERR_DEFUNCT_ROLE_OBJECT,
                        "xdg_surface destroyed before its role object",
                    ));
                }
                client.xdg_surfaces.remove(&xdg_id);
                client.destroy_object(xdg_id);
                Ok(())
            }
            xdg_surface::REQ_GET_TOPLEVEL => {
                let window_id = self.alloc_window_id();
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(xdg_id, payload, &mut client.rx_fds);
                let tl_id = msg.new_id()?;
                msg.finish()?;

                let surface_id = ensure_xdg_surface_unroled(client, xdg_id)?;
                client.xdg_surfaces.get_mut(&xdg_id).unwrap().role_obj_id = Some(tl_id);

                if client.alloc_object(tl_id, ObjectKind::XdgToplevel { version }) {
                    if let Some(surf) = client.surfaces.get_mut(&surface_id) {
                        surf.role = SurfaceRole::XdgToplevel {
                            xdg_surface_id: xdg_id,
                            toplevel_id: tl_id,
                        };
                    }
                    client.toplevels.insert(
                        tl_id,
                        ToplevelState {
                            window_id,
                            xdg_surface_id: xdg_id,
                            surface_id,
                            version,
                            title: String::new(),
                            app_id: String::new(),
                            parent_toplevel_id: None,
                            decoration_id: None,
                            fullscreen: false,
                            mapped: false,
                        },
                    );
                }
                Ok(())
            }
            xdg_surface::REQ_GET_POPUP => {
                let out_w = self.output.logical_width();
                let out_h = self.output.logical_height();
                let (popup_id, parent_xdg_id, positioner, surface_id) = {
                    let client = self.client_mut(client_id);
                    let mut msg = Msg::new(xdg_id, payload, &mut client.rx_fds);
                    let (popup_id, parent_xdg_id, pos_id) =
                        (msg.new_id()?, msg.object()?, msg.object()?);
                    msg.finish()?;

                    let &positioner = client
                        .positioners
                        .get(&pos_id)
                        .ok_or_else(|| ProtoError::invalid_object("xdg_positioner", pos_id))?;
                    if !positioner.is_valid() {
                        return Err(ProtoError::new(
                            xdg_id,
                            xdg_wm_base::ERR_INVALID_POSITIONER,
                            "incomplete xdg_positioner",
                        ));
                    }
                    if parent_xdg_id == 0
                        || parent_xdg_id == xdg_id
                        || client
                            .xdg_surfaces
                            .get(&parent_xdg_id)
                            .is_none_or(|px| px.role_obj_id.is_none())
                    {
                        return Err(ProtoError::new(
                            xdg_id,
                            xdg_wm_base::ERR_INVALID_POPUP_PARENT,
                            "xdg_popup requires a valid parent xdg_surface with an existing role",
                        ));
                    }
                    let surface_id = ensure_xdg_surface_unroled(client, xdg_id)?;
                    (popup_id, parent_xdg_id, positioner, surface_id)
                };

                let parent_geo_origin =
                    self.xdg_surface_global_geo_origin(client_id, parent_xdg_id);
                let rel_rect = positioner.compute_rect(parent_geo_origin, out_w, out_h);

                let client = self.client_mut(client_id);
                if let Some(xs) = client.xdg_surfaces.get_mut(&xdg_id) {
                    xs.role_obj_id = Some(popup_id);
                }
                if client.alloc_object(popup_id, ObjectKind::XdgPopup { version }) {
                    if let Some(surf) = client.surfaces.get_mut(&surface_id) {
                        surf.role = SurfaceRole::XdgPopup {
                            xdg_surface_id: xdg_id,
                            popup_id,
                        };
                    }
                    client.popups.insert(
                        popup_id,
                        PopupState {
                            xdg_surface_id: xdg_id,
                            surface_id,
                            parent_xdg_surface_id: parent_xdg_id,
                            version,
                            geometry_rel_parent: rel_rect,
                            positioner,
                            grabbed: false,
                            mapped: false,
                        },
                    );
                }
                Ok(())
            }
            xdg_surface::REQ_SET_WINDOW_GEOMETRY => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(xdg_id, payload, &mut client.rx_fds);
                let (x, y, w, h) = (msg.i32()?, msg.i32()?, msg.i32()?, msg.i32()?);
                msg.finish()?;
                if w <= 0 || h <= 0 {
                    return Err(ProtoError::new(
                        xdg_id,
                        xdg_surface::ERR_INVALID_SIZE,
                        "xdg_surface window geometry must have width > 0 and height > 0",
                    ));
                }
                if let Some(surface_id) = client.xdg_surfaces.get(&xdg_id).map(|x| x.surface_id)
                    && let Some(surf) = client.surfaces.get_mut(&surface_id)
                {
                    surf.pending.xdg_window_geometry = Some(Rect::new(x, y, w, h));
                }
                Ok(())
            }
            xdg_surface::REQ_ACK_CONFIGURE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(xdg_id, payload, &mut client.rx_fds);
                let serial = msg.u32()?;
                msg.finish()?;

                let Some(xs) = client.xdg_surfaces.get_mut(&xdg_id) else {
                    return Ok(());
                };
                let Some(pos) = xs.pending_serials.iter().position(|&s| s == serial) else {
                    return Err(ProtoError::new(
                        xdg_id,
                        xdg_surface::ERR_INVALID_SERIAL,
                        format!("unknown xdg_surface.ack_configure serial {serial}"),
                    ));
                };
                xs.pending_serials.drain(..=pos);
                xs.configured = true;
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(xdg_id, "xdg_surface", opcode)),
        }
    }

    pub(super) fn handle_xdg_toplevel(
        &mut self,
        client_id: u64,
        tl_id: u32,
        opcode: u16,
        payload: &[u8],
        effects: &mut CompositorEffects,
    ) -> ProtoResult {
        match opcode {
            xdg_toplevel::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(tl_id, payload, &mut client.rx_fds).finish()?;

                if let Some(tl) = client.toplevels.remove(&tl_id) {
                    if let Some(xs) = client.xdg_surfaces.get_mut(&tl.xdg_surface_id) {
                        xs.role_obj_id = None;
                        xs.initial_configure_sent = false;
                        xs.configured = false;
                        xs.pending_serials.clear();
                    }
                    if let Some(surf) = client.surfaces.get_mut(&tl.surface_id)
                        && surf.role
                            == (SurfaceRole::XdgToplevel {
                                xdg_surface_id: tl.xdg_surface_id,
                                toplevel_id: tl_id,
                            })
                    {
                        surf.role = SurfaceRole::None;
                    }
                    for other in client.toplevels.values_mut() {
                        if other.parent_toplevel_id == Some(tl_id) {
                            other.parent_toplevel_id = None;
                        }
                    }
                }
                client.destroy_object(tl_id);

                let prev = self.window_stack.len();
                self.window_stack
                    .retain(|w| !(w.client_id == client_id && w.toplevel_id == tl_id));
                if self.window_stack.len() != prev {
                    self.reconcile_focus(effects);
                    self.record_windows_change(effects);
                    effects.request_frame = true;
                }
                Ok(())
            }
            xdg_toplevel::REQ_SET_PARENT => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let parent_id = msg.object()?;
                msg.finish()?;

                let parent = if parent_id == 0 {
                    None
                } else {
                    if !client.toplevels.contains_key(&parent_id) {
                        return Err(ProtoError::invalid_object("xdg_toplevel", parent_id));
                    }
                    let mut cur = Some(parent_id);
                    for _ in 0..=client.toplevels.len() {
                        let Some(anc) = cur else {
                            break;
                        };
                        if anc == tl_id {
                            return Err(ProtoError::new(
                                tl_id,
                                xdg_toplevel::ERR_INVALID_PARENT,
                                "xdg_toplevel parent cannot be self or a descendant",
                            ));
                        }
                        cur = client
                            .toplevels
                            .get(&anc)
                            .and_then(|p| p.parent_toplevel_id);
                    }
                    Some(parent_id)
                };
                if let Some(tl) = client.toplevels.get_mut(&tl_id) {
                    tl.parent_toplevel_id = parent;
                }
                Ok(())
            }
            xdg_toplevel::REQ_SET_TITLE | xdg_toplevel::REQ_SET_APP_ID => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let text = msg.string()?;
                msg.finish()?;

                let mut changed = false;
                if let Some(tl) = client.toplevels.get_mut(&tl_id) {
                    let field = if opcode == xdg_toplevel::REQ_SET_TITLE {
                        &mut tl.title
                    } else {
                        &mut tl.app_id
                    };
                    if *field != text {
                        *field = text;
                        changed = tl.mapped;
                    }
                }
                if changed {
                    self.record_windows_change(effects);
                }
                Ok(())
            }
            xdg_toplevel::REQ_SHOW_WINDOW_MENU => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let _ = (msg.object()?, msg.u32()?, msg.i32()?, msg.i32()?);
                msg.finish()
            }
            xdg_toplevel::REQ_MOVE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let _ = (msg.object()?, msg.u32()?);
                msg.finish()
            }
            xdg_toplevel::REQ_RESIZE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let _ = (msg.object()?, msg.u32()?, msg.u32()?);
                msg.finish()
            }
            xdg_toplevel::REQ_SET_MAX_SIZE | xdg_toplevel::REQ_SET_MIN_SIZE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let _ = (msg.i32()?, msg.i32()?);
                msg.finish()
            }
            xdg_toplevel::REQ_SET_MAXIMIZED | xdg_toplevel::REQ_UNSET_MAXIMIZED => {
                let client = self.client_mut(client_id);
                Msg::new(tl_id, payload, &mut client.rx_fds).finish()?;
                if client.toplevel_initial_configured(tl_id) {
                    self.send_toplevel_configure(client_id, tl_id);
                }
                Ok(())
            }
            xdg_toplevel::REQ_SET_FULLSCREEN => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(tl_id, payload, &mut client.rx_fds);
                let _output = msg.object()?;
                msg.finish()?;
                if let Some(tl) = client.toplevels.get_mut(&tl_id) {
                    tl.fullscreen = true;
                }
                if client.toplevel_initial_configured(tl_id) {
                    self.send_toplevel_configure(client_id, tl_id);
                }
                Ok(())
            }
            xdg_toplevel::REQ_UNSET_FULLSCREEN => {
                let client = self.client_mut(client_id);
                Msg::new(tl_id, payload, &mut client.rx_fds).finish()?;
                if let Some(tl) = client.toplevels.get_mut(&tl_id) {
                    tl.fullscreen = false;
                }
                if client.toplevel_initial_configured(tl_id) {
                    self.send_toplevel_configure(client_id, tl_id);
                }
                Ok(())
            }
            xdg_toplevel::REQ_SET_MINIMIZED => {
                let client = self.client_mut(client_id);
                Msg::new(tl_id, payload, &mut client.rx_fds).finish()
            }
            _ => Err(ProtoError::unknown_opcode(tl_id, "xdg_toplevel", opcode)),
        }
    }

    pub(super) fn handle_xdg_popup(
        &mut self,
        client_id: u64,
        popup_id: u32,
        opcode: u16,
        payload: &[u8],
        effects: &mut CompositorEffects,
    ) -> ProtoResult {
        match opcode {
            xdg_popup::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(popup_id, payload, &mut client.rx_fds).finish()?;

                if let Some(p) = client.popups.get(&popup_id)
                    && client
                        .popups
                        .values()
                        .any(|other| other.parent_xdg_surface_id == p.xdg_surface_id)
                {
                    return Err(ProtoError::new(
                        popup_id,
                        xdg_wm_base::ERR_NOT_THE_TOPMOST_POPUP,
                        "cannot destroy xdg_popup while child popups exist",
                    ));
                }
                if let Some(p) = client.popups.remove(&popup_id) {
                    if let Some(xs) = client.xdg_surfaces.get_mut(&p.xdg_surface_id) {
                        xs.role_obj_id = None;
                        xs.initial_configure_sent = false;
                        xs.configured = false;
                        xs.pending_serials.clear();
                    }
                    if let Some(surf) = client.surfaces.get_mut(&p.surface_id)
                        && surf.role
                            == (SurfaceRole::XdgPopup {
                                xdg_surface_id: p.xdg_surface_id,
                                popup_id,
                            })
                    {
                        surf.role = SurfaceRole::None;
                    }
                    if p.mapped {
                        effects.request_frame = true;
                    }
                }
                self.popup_grabs
                    .retain(|&(cid, pid)| !(cid == client_id && pid == popup_id));
                self.client_mut(client_id).destroy_object(popup_id);
                Ok(())
            }
            xdg_popup::REQ_GRAB => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(popup_id, payload, &mut client.rx_fds);
                let _ = (msg.object()?, msg.u32()?);
                msg.finish()?;

                if let Some(p) = client.popups.get_mut(&popup_id) {
                    p.grabbed = true;
                    if !self.popup_grabs.contains(&(client_id, popup_id)) {
                        self.popup_grabs.push((client_id, popup_id));
                    }
                }
                Ok(())
            }
            xdg_popup::REQ_REPOSITION => {
                let out_w = self.output.logical_width();
                let out_h = self.output.logical_height();
                let (positioner, token, parent_xdg_id, version) = {
                    let client = self.client_mut(client_id);
                    let mut msg = Msg::new(popup_id, payload, &mut client.rx_fds);
                    let (pos_id, token) = (msg.object()?, msg.u32()?);
                    msg.finish()?;

                    let &positioner = client
                        .positioners
                        .get(&pos_id)
                        .ok_or_else(|| ProtoError::invalid_object("xdg_positioner", pos_id))?;
                    if !positioner.is_valid() {
                        return Err(ProtoError::new(
                            popup_id,
                            xdg_wm_base::ERR_INVALID_POSITIONER,
                            "incomplete xdg_positioner",
                        ));
                    }
                    let Some(p) = client.popups.get(&popup_id) else {
                        return Ok(());
                    };
                    (positioner, token, p.parent_xdg_surface_id, p.version)
                };

                let parent_origin = self.xdg_surface_global_geo_origin(client_id, parent_xdg_id);
                let rect = positioner.compute_rect(parent_origin, out_w, out_h);
                let serial = self.alloc_serial();
                let client = self.client_mut(client_id);
                let Some(p) = client.popups.get_mut(&popup_id) else {
                    return Ok(());
                };
                p.positioner = positioner;
                p.geometry_rel_parent = rect;
                let xdg_id = p.xdg_surface_id;
                if version >= 3 {
                    let mut rep = WireEncoder::new(popup_id, xdg_popup::EVT_REPOSITIONED);
                    rep.u32(token);
                    client.send(rep);
                }
                let mut cfg = WireEncoder::new(popup_id, xdg_popup::EVT_CONFIGURE);
                cfg.i32(rect.x).i32(rect.y).i32(rect.width).i32(rect.height);
                client.send(cfg);

                send_xdg_configure(client, xdg_id, serial);
                effects.request_frame = true;
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(popup_id, "xdg_popup", opcode)),
        }
    }

    pub(super) fn handle_decoration_manager(
        &mut self,
        client_id: u64,
        mgr_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        let client = self.client_mut(client_id);
        let mut msg = Msg::new(mgr_id, payload, &mut client.rx_fds);
        match opcode {
            zxdg_decoration_manager_v1::REQ_DESTROY => {
                msg.finish()?;
                client.destroy_object(mgr_id);
                Ok(())
            }
            zxdg_decoration_manager_v1::REQ_GET_TOPLEVEL_DECORATION => {
                let (dec_id, tl_id) = (msg.new_id()?, msg.object()?);
                msg.finish()?;

                let tl = client
                    .toplevels
                    .get_mut(&tl_id)
                    .ok_or_else(|| ProtoError::invalid_object("xdg_toplevel", tl_id))?;
                if tl.decoration_id.is_some() {
                    return Err(ProtoError::new(
                        mgr_id,
                        zxdg_toplevel_decoration_v1::ERR_ALREADY_CONSTRUCTED,
                        "toplevel already has a decoration object",
                    ));
                }
                let surface_id = tl.surface_id;
                if client
                    .surfaces
                    .get(&surface_id)
                    .is_some_and(|s| s.is_mapped())
                {
                    return Err(ProtoError::new(
                        mgr_id,
                        zxdg_toplevel_decoration_v1::ERR_UNCONFIGURED_BUFFER,
                        "toplevel already has a committed buffer",
                    ));
                }
                tl.decoration_id = Some(dec_id);
                client.alloc_object(
                    dec_id,
                    ObjectKind::ToplevelDecoration { toplevel_id: tl_id },
                );
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(
                mgr_id,
                "zxdg_decoration_manager_v1",
                opcode,
            )),
        }
    }

    pub(super) fn handle_toplevel_decoration(
        &mut self,
        client_id: u64,
        dec_id: u32,
        toplevel_id: u32,
        opcode: u16,
        payload: &[u8],
    ) -> ProtoResult {
        match opcode {
            zxdg_toplevel_decoration_v1::REQ_DESTROY => {
                let client = self.client_mut(client_id);
                Msg::new(dec_id, payload, &mut client.rx_fds).finish()?;
                if let Some(tl) = client.toplevels.get_mut(&toplevel_id) {
                    tl.decoration_id = None;
                }
                client.destroy_object(dec_id);
                Ok(())
            }
            zxdg_toplevel_decoration_v1::REQ_SET_MODE => {
                let client = self.client_mut(client_id);
                let mut msg = Msg::new(dec_id, payload, &mut client.rx_fds);
                let mode = msg.u32()?;
                msg.finish()?;
                if mode != zxdg_toplevel_decoration_v1::MODE_CLIENT_SIDE
                    && mode != zxdg_toplevel_decoration_v1::MODE_SERVER_SIDE
                {
                    return Err(ProtoError::new(
                        dec_id,
                        zxdg_toplevel_decoration_v1::ERR_INVALID_MODE,
                        format!("invalid decoration mode {mode}"),
                    ));
                }
                if client.toplevel_initial_configured(toplevel_id) {
                    self.send_toplevel_configure(client_id, toplevel_id);
                }
                Ok(())
            }
            zxdg_toplevel_decoration_v1::REQ_UNSET_MODE => {
                let client = self.client_mut(client_id);
                Msg::new(dec_id, payload, &mut client.rx_fds).finish()?;
                if client.toplevel_initial_configured(toplevel_id) {
                    self.send_toplevel_configure(client_id, toplevel_id);
                }
                Ok(())
            }
            _ => Err(ProtoError::unknown_opcode(
                dec_id,
                "zxdg_toplevel_decoration_v1",
                opcode,
            )),
        }
    }

    pub(super) fn send_toplevel_configure(&mut self, client_id: u64, toplevel_id: u32) {
        let out_w = self.output.logical_width();
        let out_h = self.output.logical_height();
        let is_active = self
            .window_stack
            .last()
            .is_none_or(|w| w.client_id == client_id && w.toplevel_id == toplevel_id)
            || self
                .clients
                .get(&client_id)
                .and_then(|c| c.toplevels.get(&toplevel_id))
                .is_some_and(|tl| !tl.mapped);

        let serial = self.alloc_serial();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        let Some(tl) = client.toplevels.get(&toplevel_id) else {
            return;
        };
        let (xdg_id, version, is_dialog, fullscreen, decoration_id) = (
            tl.xdg_surface_id,
            tl.version,
            tl.parent_toplevel_id.is_some(),
            tl.fullscreen,
            tl.decoration_id,
        );

        // Negotiate SERVER_SIDE decoration so clients suppress titlebars on mobile screens.
        if let Some(dec_id) = decoration_id {
            let mut dec_cfg = WireEncoder::new(dec_id, zxdg_toplevel_decoration_v1::EVT_CONFIGURE);
            dec_cfg.u32(zxdg_toplevel_decoration_v1::MODE_SERVER_SIDE);
            client.send(dec_cfg);
        }

        if version >= 4 {
            let mut bounds = WireEncoder::new(toplevel_id, xdg_toplevel::EVT_CONFIGURE_BOUNDS);
            bounds.i32(out_w).i32(out_h);
            client.send(bounds);
        }
        if version >= 5 {
            let mut caps = WireEncoder::new(toplevel_id, xdg_toplevel::EVT_WM_CAPABILITIES);
            caps.u32_array(&[
                xdg_toplevel::WM_CAP_MAXIMIZE,
                xdg_toplevel::WM_CAP_FULLSCREEN,
            ]);
            client.send(caps);
        }

        let mut states = Vec::with_capacity(3);
        let (cfg_w, cfg_h) = if is_dialog && !fullscreen {
            (0, 0)
        } else {
            states.push(if fullscreen {
                xdg_toplevel::STATE_FULLSCREEN
            } else {
                xdg_toplevel::STATE_MAXIMIZED
            });
            (out_w, out_h)
        };
        if is_active {
            states.push(xdg_toplevel::STATE_ACTIVATED);
        }

        let mut tl_cfg = WireEncoder::new(toplevel_id, xdg_toplevel::EVT_CONFIGURE);
        tl_cfg.i32(cfg_w).i32(cfg_h).u32_array(&states);
        client.send(tl_cfg);

        send_xdg_configure(client, xdg_id, serial);
    }

    pub(super) fn send_popup_configure(&mut self, client_id: u64, popup_id: u32) {
        let serial = self.alloc_serial();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        let Some(p) = client.popups.get(&popup_id) else {
            return;
        };
        let (rect, xdg_id) = (p.geometry_rel_parent, p.xdg_surface_id);

        let mut pcfg = WireEncoder::new(popup_id, xdg_popup::EVT_CONFIGURE);
        pcfg.i32(rect.x)
            .i32(rect.y)
            .i32(rect.width)
            .i32(rect.height);
        client.send(pcfg);

        send_xdg_configure(client, xdg_id, serial);
    }
}
