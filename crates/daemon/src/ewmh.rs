//! Window geometry on X11, read from the window manager through the EWMH properties that Xfce, Plasma (X11),
//! Cinnamon, MATE, LXQt, Openbox, i3 and others publish. `scene` is pure; `Desktop` does the talking.

use windfall_core::geom::Rect;
use windfall_core::sim::{Surf, SurfKind};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConfigureWindowAux, ConnectionExt, StackMode,
    Window as XWindow,
};
use x11rb::rust_connection::RustConnection;

/// One window as the window manager reports it, in root-window pixels, already including its frame.
#[derive(Clone, Debug, PartialEq)]
pub struct XWin {
    pub id: u32,
    pub rect: [i32; 4],
    /// A panel or bar.
    pub dock: bool,
    /// On the visible workspace and not minimised.
    pub shown: bool,
    pub fullscreen: bool,
    pub active: bool,
}

/// A monitor in root-window pixels, with the scale between those and the toolkit's logical pixels.
#[derive(Clone, Copy, Debug)]
pub struct Output {
    pub rect: [i32; 4],
    pub scale: f32,
}

fn overlaps(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// The surfaces on one monitor, bottom to top, and whether a fullscreen window covers it.
/// `windows` must be in stacking order, bottom first.
pub fn scene(windows: &[XWin], out: Output) -> (Vec<Surf>, bool) {
    let [mx, my, mw, mh] = out.rect;
    let scale = if out.scale > 0.0 { out.scale } else { 1.0 };
    let (width, height) = (mw as f32 / scale, mh as f32 / scale);
    let mut surfs = vec![Surf {
        id: 1,
        rect: Rect::new(0.0, height, width, 4000.0),
        z: -1,
        kind: SurfKind::Ground,
        inset: 0.0,
        group: 0,
        shown: true,
    }];
    let mut fullscreen = false;
    for (index, w) in windows.iter().enumerate() {
        let [x, y, ww, wh] = w.rect;
        if ww < 24 || wh < 8 || !overlaps(w.rect, out.rect) {
            continue;
        }
        if w.fullscreen && w.shown && w.active {
            fullscreen = true;
        }
        surfs.push(Surf {
            // 0 and 1 are never X window ids, so the ground cannot collide with a window.
            id: u64::from(w.id),
            rect: Rect::new(
                (x - mx) as f32 / scale,
                (y - my) as f32 / scale,
                ww as f32 / scale,
                wh as f32 / scale,
            ),
            // Panels sit above ordinary windows, whatever the list says.
            z: index as i32 + if w.dock { 10_000 } else { 0 },
            kind: if w.dock {
                SurfKind::Layer
            } else {
                SurfKind::Window
            },
            inset: if w.dock || w.fullscreen { 0.0 } else { 6.0 },
            group: 0,
            shown: w.shown,
        });
    }
    (surfs, fullscreen)
}

x11rb::atom_manager! {
    pub Atoms: AtomsCookie {
        _NET_CLIENT_LIST_STACKING, _NET_ACTIVE_WINDOW, _NET_CURRENT_DESKTOP, _NET_WM_DESKTOP,
        _NET_FRAME_EXTENTS, _GTK_FRAME_EXTENTS, _NET_WM_PID, _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN, _NET_WM_STATE_FULLSCREEN,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_DOCK, _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_MENU, _NET_WM_WINDOW_TYPE_DROPDOWN_MENU, _NET_WM_WINDOW_TYPE_POPUP_MENU,
        _NET_WM_WINDOW_TYPE_TOOLTIP, _NET_WM_WINDOW_TYPE_NOTIFICATION, _NET_WM_WINDOW_TYPE_SPLASH,
    }
}

pub struct Desktop {
    conn: RustConnection,
    root: XWindow,
    atoms: Atoms,
    pid: u32,
}

impl Desktop {
    pub fn connect() -> Option<Self> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
        Some(Desktop {
            conn,
            root,
            atoms,
            pid: std::process::id(),
        })
    }

    fn cardinals(&self, window: XWindow, property: u32) -> Vec<u32> {
        self.conn
            .get_property(false, window, property, AtomEnum::ANY, 0, 4096)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    pub fn pointer(&self) -> Option<(i32, i32)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some((i32::from(reply.root_x), i32::from(reply.root_y)))
    }

    fn describe(&self, id: XWindow, current: u32, active: u32) -> Option<XWin> {
        let a = &self.atoms;
        let kinds = self.cardinals(id, a._NET_WM_WINDOW_TYPE);
        let ignored = [
            a._NET_WM_WINDOW_TYPE_DESKTOP,
            a._NET_WM_WINDOW_TYPE_MENU,
            a._NET_WM_WINDOW_TYPE_DROPDOWN_MENU,
            a._NET_WM_WINDOW_TYPE_POPUP_MENU,
            a._NET_WM_WINDOW_TYPE_TOOLTIP,
            a._NET_WM_WINDOW_TYPE_NOTIFICATION,
            a._NET_WM_WINDOW_TYPE_SPLASH,
        ];
        if kinds.iter().any(|k| ignored.contains(k)) {
            return None;
        }
        let geometry = self.conn.get_geometry(id).ok()?.reply().ok()?;
        let origin = self
            .conn
            .translate_coordinates(id, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let (mut x, mut y) = (i32::from(origin.dst_x), i32::from(origin.dst_y));
        let (mut w, mut h) = (i32::from(geometry.width), i32::from(geometry.height));
        // Left, right, top, bottom. The manager's frame adds to the window; a toolkit's own shadow is inside it.
        if let [l, r, t, b] = self.cardinals(id, a._NET_FRAME_EXTENTS)[..] {
            x -= l as i32;
            y -= t as i32;
            w += (l + r) as i32;
            h += (t + b) as i32;
        }
        if let [l, r, t, b] = self.cardinals(id, a._GTK_FRAME_EXTENTS)[..] {
            x += l as i32;
            y += t as i32;
            w -= (l + r) as i32;
            h -= (t + b) as i32;
        }
        let states = self.cardinals(id, a._NET_WM_STATE);
        let dock = kinds.contains(&a._NET_WM_WINDOW_TYPE_DOCK);
        let desktop = self.cardinals(id, a._NET_WM_DESKTOP).first().copied();
        let here = dock || desktop.is_none_or(|d| d == current || d == u32::MAX);
        Some(XWin {
            id,
            rect: [x, y, w, h],
            dock,
            shown: here && !states.contains(&a._NET_WM_STATE_HIDDEN),
            fullscreen: states.contains(&a._NET_WM_STATE_FULLSCREEN),
            active: id == active,
        })
    }

    /// Every window of interest, bottom first. Our own windows are left out.
    pub fn windows(&self) -> Vec<XWin> {
        let a = &self.atoms;
        let current = self
            .cardinals(self.root, a._NET_CURRENT_DESKTOP)
            .first()
            .copied()
            .unwrap_or(0);
        let active = self
            .cardinals(self.root, a._NET_ACTIVE_WINDOW)
            .first()
            .copied()
            .unwrap_or(0);
        self.cardinals(self.root, a._NET_CLIENT_LIST_STACKING)
            .into_iter()
            .filter(|id| self.cardinals(*id, a._NET_WM_PID).first() != Some(&self.pid))
            .filter_map(|id| self.describe(id, current, active))
            .collect()
    }

    /// Take a not-yet-mapped window out of the window manager's hands (override-redirect). A managed
    /// fullscreen window gets a frame that swallows clicks, steals the focus when it is shown again and lives
    /// on one workspace; an overlay needs none of that.
    pub fn unmanage(&self, window: XWindow) {
        let attributes = ChangeWindowAttributesAux::new().override_redirect(1);
        let _ = self.conn.change_window_attributes(window, &attributes);
        self.pass_input_through(window);
        // A round trip: the change must be in force before the toolkit maps the window.
        let _ = self.conn.get_input_focus().map(|c| c.reply());
    }

    /// An empty input shape: every click and touch goes to whatever is underneath.
    fn pass_input_through(&self, window: XWindow) {
        let _ = self.conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        );
    }

    /// Keep an overlay covering its monitor, on top, and transparent to input. Toolkits reset the input
    /// shape when they lay a window out again, and newly opened windows appear above older ones, so this
    /// is repeated a few times a second.
    pub fn keep_overlay(&self, window: XWindow, [x, y, w, h]: [i32; 4]) {
        let place = ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(w.max(1) as u32)
            .height(h.max(1) as u32)
            .stack_mode(StackMode::ABOVE);
        let _ = self.conn.configure_window(window, &place);
        self.pass_input_through(window);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, rect: [i32; 4]) -> XWin {
        XWin {
            id,
            rect,
            dock: false,
            shown: true,
            fullscreen: false,
            active: false,
        }
    }

    const OUT: Output = Output {
        rect: [1920, 0, 1920, 1080],
        scale: 1.0,
    };

    #[test]
    fn windows_are_monitor_local_and_stack_in_order() {
        let (surfs, fullscreen) = scene(
            &[win(10, [2000, 100, 400, 300]), win(11, [2100, 200, 400, 300])],
            OUT,
        );
        assert!(!fullscreen);
        assert_eq!(surfs.len(), 3);
        assert_eq!(surfs[0].kind, SurfKind::Ground);
        assert_eq!((surfs[1].rect.x, surfs[1].rect.y), (80.0, 100.0));
        assert!(surfs[2].z > surfs[1].z);
    }

    #[test]
    fn other_monitors_and_tiny_windows_are_ignored() {
        let (surfs, _) = scene(&[win(10, [0, 0, 800, 600]), win(11, [2000, 10, 10, 4])], OUT);
        assert_eq!(surfs.len(), 1);
    }

    #[test]
    fn panels_are_layers_above_windows_and_hidden_windows_keep_their_surface() {
        let mut panel = win(5, [1920, 0, 1920, 28]);
        panel.dock = true;
        let mut away = win(10, [2000, 100, 400, 300]);
        away.shown = false;
        let (surfs, _) = scene(&[panel, away], OUT);
        assert_eq!(surfs[1].kind, SurfKind::Layer);
        assert!(!surfs[2].shown);
        assert!(surfs[1].z > surfs[2].z);
    }

    #[test]
    fn only_the_active_visible_fullscreen_window_pauses() {
        let mut full = win(10, [1920, 0, 1920, 1080]);
        full.fullscreen = true;
        assert!(!scene(&[full.clone()], OUT).1);
        full.active = true;
        assert!(scene(&[full.clone()], OUT).1);
        full.shown = false;
        assert!(!scene(&[full], OUT).1);
    }

    #[test]
    fn scaled_outputs_give_logical_pixels() {
        let (surfs, _) = scene(
            &[win(10, [200, 100, 400, 300])],
            Output { rect: [0, 0, 3840, 2160], scale: 2.0 },
        );
        assert_eq!((surfs[0].rect.y, surfs[1].rect.x, surfs[1].rect.w), (1080.0, 100.0, 200.0));
    }
}
