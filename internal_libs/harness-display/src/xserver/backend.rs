//! A framebuffer `Backend` for the vendored `yserver` core: our X server's drawing goes into
//! memory we own (`specs/harness-display.md` §4.3, §4.7).
//!
//! Every method the trait requires is implemented. What is real so far:
//!
//! * identity and geometry (`window_id`, `root_visual_xid`, `fb_dimensions`, the opcodes), the RANDR
//!   topology, the xid map the core shares with the backend, pointer queries;
//! * the window scene — create/configure/reparent/destroy/map/unmap and the background pixel — kept
//!   in this backend because the core asks the backend to own window geometry;
//! * the solid drawing ops: `fill_rectangle`, `poly_fill_rectangle`, `copy_area`, `put_image`,
//!   `clear_area` and `paint_window_background_rect`, all landing in the session's frame
//!   (`tests/xserver_draw.rs` proves an `xsetroot` fill reaches both the screen and the publisher).
//!
//! Still stubs, honestly: stipples/tiles/planes, lines/arcs, core-font text and RENDER composites
//! (S2 — the KMS backend upstream answers those with freetype/fontconfig glyphs and a software
//! compositor, which is where the next milestone takes its lead), and every host/hardware op.

#![allow(unused_imports, dead_code, clippy::too_many_arguments)]

use std::any::Any;
use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
use std::sync::MutexGuard;

use crate::xserver::canvas::Canvas;
use crate::xserver::draw::{self, ArcClosure, Coordinates, FillRule};
use crate::xserver::xkb::XkbRmlvo;
use crate::xserver::fonts::{Catalogue, Font, Glyph};
use crate::xserver::frame::{Screen, SharedScreen, SCREEN_DEPTH};

use yserver_core::backend::*;
use yserver_core::host_x11::*;

/// The major opcode the core's extension table gives XKEYBOARD.
const XKB_MAJOR_OPCODE: u8 = 136;
/// The event base we advertise for XKB (see `xkb_info`).
const XKB_FIRST_EVENT: u8 = 97;
/// The error base we advertise for XKB (it sends none, but the number has to be free).
const XKB_FIRST_ERROR: u8 = 183;

/// The server's keyboard: one compiled keymap, the state it evolves through, and the RMLVO it came
/// from (what `XkbGetNames` reports as `_XKB_RULES_NAMES`).
struct XkbState {
    keymap: xkbcommon::xkb::Keymap,
    state: xkbcommon::xkb::State,
    rmlvo: XkbRmlvo,
    locked_group: u8,
}

impl XkbState {
    /// The keysyms a range of keycodes produces, `keysyms_per_keycode` wide — `GetKeyboardMapping`.
    ///
    /// X11's layout: for each keycode, every group's levels in order, all rows padded to the same
    /// width. That width is the widest key in the range, which is what Xorg reports too.
    fn keysyms(&self, first_keycode: u8, count: u8) -> (u8, Vec<u32>) {
        let first = u32::from(first_keycode);
        let last = first + u32::from(count);
        let mut width = 0u8;
        let mut rows: Vec<Vec<u32>> = Vec::new();
        for raw in first..last.min(256) {
            let key = xkbcommon::xkb::Keycode::new(raw);
            let layouts = self.keymap.num_layouts_for_key(key).max(1);
            let mut row = Vec::new();
            for layout in 0..layouts {
                let levels = self.keymap.num_levels_for_key(key, layout).max(1);
                for level in 0..levels {
                    let syms = self.keymap.key_get_syms_by_level(key, layout, level);
                    // A level with several keysyms (a ligature) is reported by its first: the core
                    // protocol has one slot per level.
                    row.push(syms.first().map_or(0, |sym| sym.raw()));
                }
            }
            width = width.max(row.len().min(255) as u8);
            rows.push(row);
        }
        let width = width.max(1);
        let mut out = Vec::with_capacity(rows.len() * usize::from(width));
        for row in rows {
            for level in 0..usize::from(width) {
                out.push(row.get(level).copied().unwrap_or(0));
            }
        }
        (width, out)
    }

    /// Compile this machine's layout from the system's `xkb-data` (the same source `Xvfb` uses).
    ///
    /// `None` when there is no keymap to be had — a machine without `xkb-data`, or a context that
    /// cannot be created — which leaves XKB unadvertised rather than answered with a lie.
    fn load() -> Option<XkbState> {
        let rmlvo = XkbRmlvo::default();
        let context = xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_FLAGS);
        let keymap = xkbcommon::xkb::Keymap::new_from_names(
            &context,
            &rmlvo.rules,
            &rmlvo.model,
            &rmlvo.layout,
            &rmlvo.variant,
            Some(rmlvo.options.clone()),
            xkbcommon::xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        let state = xkbcommon::xkb::State::new(&keymap);
        Some(XkbState { keymap, state, rmlvo, locked_group: 0 })
    }
}

/// The clip a GC's state asks for, in the drawable's own coordinates, or `None` for no clip.
///
/// X states the clip as rectangles offset by the GC's clip origin, so that is applied here once and
/// the drawing ops do not have to know about it. A clip *pixmap* (a mask by shape) is not expressible
/// in this backend's canvases and is reported as no clip, which is what it was before this existed.
fn clip_from_state(state: &yserver_core::backend::ClipState) -> Option<Vec<crate::frame::Rect>> {
    use yserver_core::backend::ClipState;
    let ClipState::Rectangles { origin, rects } = state else {
        return None;
    };
    let (ox, oy) = *origin;
    let mut out = Vec::new();
    for rect in rects.rectangles.chunks_exact(8) {
        let x = i16::from_le_bytes([rect[0], rect[1]]).saturating_add(ox);
        let y = i16::from_le_bytes([rect[2], rect[3]]).saturating_add(oy);
        let width = u16::from_le_bytes([rect[4], rect[5]]);
        let height = u16::from_le_bytes([rect[6], rect[7]]);
        let left = i32::from(x).max(0);
        let top = i32::from(y).max(0);
        let right = i32::from(x) + i32::from(width);
        let bottom = i32::from(y) + i32::from(height);
        if right <= left || bottom <= top {
            continue;
        }
        out.push(crate::frame::Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        ));
    }
    // An empty rectangle list is not "no clip": it is a clip that allows nothing at all.
    Some(out)
}

/// The backend's handle for the root window (there is no host X server: we are the server).
pub const ROOT_HOST_XID: u32 = 0x7fff_0001;
/// The backend's visual id for the root visual — opaque to us, recorded by the core.
pub const ROOT_VISUAL_XID: u32 = 0x0021;

/// A rectangle in a drawable's own coordinates, already clipped to it.
struct Region {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

/// One window in the backend's scene: the position is *relative to its parent*, because that is
/// what the core tells us (`create_subwindow`, `configure_subwindow`, `reparent_subwindow`); the
/// absolute position is derived by walking up to the root when something is drawn.
struct Window {
    parent: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    mapped: bool,
    background: u32,
    /// The window's own pixels, and the whole point of a *backing store*: a window is composited
    /// onto the screen from here, so moving it, covering it or unmapping it does not lose what the
    /// client drew. Drawing straight onto the screen (the shortcut this replaces) did exactly that:
    /// dragging a window left a hole where the window had been.
    canvas: Canvas,
}

pub struct FramebufferBackend {
    width: u16,
    height: u16,
    next_xid: u32,
    xid_map: HostXidMap,
    pointer_x: i16,
    pointer_y: i16,
    pointer_mask: u16,
    /// The frame every drawing op lands in (shared with the publisher).
    screen: SharedScreen,
    /// The backend's scene: the root plus every sub-window the core created.
    windows: HashMap<u32, Window>,
    /// Offscreen drawables. Toolkits draw into these and blit the result to a window, so this map
    /// is what turns "the client connected and asked" into pixels (S2).
    pixmaps: HashMap<u32, Canvas>,
    /// The core-font catalogue, resolved once from this machine's fonts.
    fonts: Catalogue,
    /// The fonts clients have opened, by the host xid the core hands around.
    open_fonts: HashMap<u32, Font>,
    /// The GC's current font (from `apply_draw_state`): what `ImageText` draws with. A `GC`'s font is
    /// the one piece of drawing state the text ops need and do not get as an argument.
    current_font: Option<u32>,
    /// The GC's line width, fill rule and arc mode: the drawing primitives need them and the
    /// requests that use them do not carry them.
    current_line_width: u16,
    current_fill_rule: FillRule,
    current_arc_mode: ArcClosure,
    /// The compiled keymap and its live state: what `XkbGetMap`/`XkbGetState` describe and where the
    /// modifier masks in a key event come from.
    xkb: Option<XkbState>,
    /// Which windows are mapped, in mapping order: the last one over a point is the one that gets
    /// its events (there is no stacking order to consult yet).
    mapped_order: Vec<u32>,
    /// The clip of the GC in force, in the target drawable's own coordinates, from the last
    /// `apply_draw_state`. `None` is no clip: the whole drawable.
    ///
    /// A clip belongs to the request. A client that sets one is asking for a part of a picture to
    /// change — a video player clips a frame update to the rectangle that changed, a toolkit clips
    /// a widget to its edges — and drawing outside it puts pixels on the screen the client never
    /// asked for, which its next frame paints over again. That is what a small region alternating
    /// between two pictures *is*.
    current_clip: Option<Vec<crate::frame::Rect>>,
}

impl FramebufferBackend {
    pub fn new(width: u16, height: u16, screen: SharedScreen) -> Self {
        let mut windows = HashMap::new();
        windows.insert(
            ROOT_HOST_XID,
            Window {
                parent: ROOT_HOST_XID,
                x: 0,
                y: 0,
                width,
                height,
                mapped: true,
                background: 0,
                // The root has a canvas like every other window: it is the bottom layer the
                // compositor blits first. (A *screenshot* of the root reads the composited screen
                // instead — see `get_image` — because that is what a client asking for the root
                // window means, and what `Xvfb`'s framebuffer holds.)
                canvas: Canvas::new(width, height, SCREEN_DEPTH),
            },
        );
        FramebufferBackend {
            width,
            height,
            next_xid: 0x0100_0000,
            xid_map: HostXidMap::new(),
            pointer_x: 0,
            pointer_y: 0,
            pointer_mask: 0,
            screen,
            windows,
            pixmaps: HashMap::new(),
            fonts: Catalogue::new(),
            open_fonts: HashMap::new(),
            current_font: None,
            current_line_width: 0,
            current_fill_rule: FillRule::EvenOdd,
            current_arc_mode: ArcClosure::PieSlice,
            xkb: XkbState::load(),
            mapped_order: Vec::new(),
            current_clip: None,
        }
    }

    /// The coordinates a window event reports: relative to the window the pointer is over.
    fn event_coordinates(&self, host_xid: u32) -> (i16, i16) {
        let (wx, wy, _, _) = self.window_rect(host_xid).unwrap_or((0, 0, 0, 0));
        (
            self.pointer_x.saturating_sub(wx),
            self.pointer_y.saturating_sub(wy),
        )
    }

    /// Fan one pointer event out to the clients that selected for it.
    ///
    /// The xid map is the translation between our host windows and the clients' resource ids, and the
    /// fan-out needs it while it also holds the backend — hence the clone (the same shape upstream's
    /// KMS backend uses).
    fn fanout_pointer(&mut self, state: &mut yserver_core::server::ServerState, event: HostPointerEvent) {
        // Where the pointer is now, for the cursor a viewer sees: the frame carries the arrow, and a
        // move damages the two places it covers (`Screen::set_pointer`).
        self.track_pointer(event.root_x, event.root_y);
        let xid_map = self.xid_map.clone();
        let _dropped = yserver_core::core_loop::pointer_fanout::pointer_event_fanout_to_state(
            state, self, &xid_map, event, true, false,
        );
    }

    /// Remember where the pointer is: ours (what `QueryPointer` answers) and the screen's (what a
    /// viewer's frame draws).
    fn track_pointer(&mut self, x: i16, y: i16) {
        self.pointer_x = x;
        self.pointer_y = y;
        self.screen.lock().expect("screen poisoned").set_pointer(x, y);
    }

    /// The topmost mapped window containing a point, or the root.
    fn deepest_window_at(&self, x: i32, y: i32) -> u32 {
        for host_xid in self.mapped_order.iter().rev() {
            let Some((wx, wy, ww, wh)) = self.window_rect(*host_xid) else { continue };
            if x >= i32::from(wx) && y >= i32::from(wy) && x < i32::from(wx) + i32::from(ww) && y < i32::from(wy) + i32::from(wh) {
                return *host_xid;
            }
        }
        ROOT_HOST_XID
    }

    /// The absolute position of a window: relative positions up the parent chain to the root.
    fn absolute(&self, host_xid: u32) -> (i16, i16) {
        let (mut x, mut y) = (0i32, 0i32);
        let mut at = host_xid;
        for _ in 0..64 {
            let Some(window) = self.windows.get(&at) else { break };
            x += i32::from(window.x);
            y += i32::from(window.y);
            if window.parent == at {
                break; // the root is its own parent
            }
            at = window.parent;
        }
        (x as i16, y as i16)
    }

    /// A window's rectangle in screen coordinates, clipped to the screen.
    fn window_rect(&self, host_xid: u32) -> Option<(i16, i16, u16, u16)> {
        let window = self.windows.get(&host_xid)?;
        let (x, y) = self.absolute(host_xid);
        Some((x, y, window.width, window.height))
    }

    /// Whether this host xid is an offscreen drawable.
    fn is_pixmap(&self, host_xid: u32) -> bool {
        self.pixmaps.contains_key(&host_xid)
    }

    /// Whether this host xid is one of our windows (the root included).
    fn is_window(&self, host_xid: u32) -> bool {
        self.windows.contains_key(&host_xid)
    }

    /// The canvas a drawable draws into: a window's or a pixmap's. The root has none — its pixels
    /// are the screen, which is the composited result a client reads back.
    fn canvas_of(&self, host_xid: u32) -> Option<&Canvas> {
        self.pixmaps.get(&host_xid).or_else(|| self.windows.get(&host_xid).map(|window| &window.canvas))
    }

    /// The drawable's canvas with the GC's clip in force: what every drawing op uses.
    ///
    /// The clip is installed here rather than held by the drawable because it belongs to the
    /// request: the same window is drawn into clipped and unclipped from one op to the next.
    fn canvas_for_drawing(&mut self, host_xid: u32) -> Option<&mut Canvas> {
        let clip = self.current_clip.clone();
        let canvas = self.canvas_of_mut(host_xid)?;
        canvas.set_clip(clip);
        Some(canvas)
    }

    fn canvas_of_mut(&mut self, host_xid: u32) -> Option<&mut Canvas> {
        if self.pixmaps.contains_key(&host_xid) {
            return self.pixmaps.get_mut(&host_xid);
        }
        self.windows.get_mut(&host_xid).map(|window| &mut window.canvas)
    }

    /// A drawable's own size (a window's, or a pixmap's).
    fn drawable_size(&self, host_xid: u32) -> Option<(u16, u16)> {
        if let Some(pixmap) = self.pixmaps.get(&host_xid) {
            return Some((pixmap.width, pixmap.height));
        }
        self.window_rect(host_xid).map(|(_, _, width, height)| (width, height))
    }

    /// A rectangle in a drawable's own coordinates, clipped to that drawable.
    ///
    /// The returned [`Region`] starts at the visible part's own origin; the caller moves the other
    /// end of a copy by the difference, which is how X's "clip both ends, copy the overlap" works.
    fn clip_region(&self, host_xid: u32, x: i16, y: i16, width: u16, height: u16) -> Option<Region> {
        let (drawable_width, drawable_height) = self.drawable_size(host_xid)?;
        if width == 0 || height == 0 {
            return None;
        }
        let left = i32::from(x).max(0);
        let top = i32::from(y).max(0);
        let right = (i32::from(x) + i32::from(width)).min(i32::from(drawable_width));
        let bottom = (i32::from(y) + i32::from(height)).min(i32::from(drawable_height));
        if right <= left || bottom <= top {
            return None;
        }
        Some(Region {
            x: left as i16,
            y: top as i16,
            width: (right - left) as u16,
            height: (bottom - top) as u16,
        })
    }

    /// Translate a point in a drawable's coordinates into screen coordinates.
    fn to_screen(&self, host_xid: u32, x: i16, y: i16) -> (i16, i16) {
        match self.window_rect(host_xid) {
            Some((wx, wy, _, _)) => (wx.saturating_add(x), wy.saturating_add(y)),
            None => (x, y),
        }
    }

    /// The children of a window, in mapping order.
    fn children_of(&self, host_xid: u32) -> Vec<u32> {
        self.mapped_order
            .iter()
            .copied()
            .filter(|child| self.windows.get(child).is_some_and(|window| window.parent == host_xid))
            .collect()
    }

    /// Composite the scene onto the screen: the root's background, then every mapped window (and its
    /// children) in mapping order, clipped to `clip`.
    ///
    /// This is the whole compositor. It runs after a drawing op (`present`), and whenever geometry
    /// changes — a move, a map, an unmap, a destroy — because those change what belongs where.
    fn composite(&mut self, clip: Option<crate::frame::Rect>) {
        let clip = clip.unwrap_or_else(|| crate::frame::Rect::new(0, 0, self.width, self.height));
        let screen = std::sync::Arc::clone(&self.screen);
        let mut screen = screen.lock().expect("screen poisoned");
        if let Some(root) = self.windows.get(&ROOT_HOST_XID) {
            screen.blit_from(
                &root.canvas,
                clip.x as i16,
                clip.y as i16,
                clip.x as i16,
                clip.y as i16,
                clip.width,
                clip.height,
            );
        }
        // Only the top-level windows start a paint. A child is painted with its parent, and
        // starting from every mapped window instead would paint a child again *after* whatever is
        // stacked above its parent — the child of a window below, drawn on top of the window above.
        for top in self.tops() {
            self.paint_tree(&mut screen, top, clip);
        }
    }

    /// The top-level windows, in mapping order: the last one mapped is the one on top.
    fn tops(&self) -> Vec<u32> {
        self.mapped_order
            .iter()
            .copied()
            .filter(|xid| {
                *xid != ROOT_HOST_XID
                    && self.windows.get(xid).is_some_and(|window| window.parent == ROOT_HOST_XID)
            })
            .collect()
    }

    /// Paint one window and its descendants, clipped to `clip` (screen coordinates).
    ///
    /// Two rules of X's own are what make this a compositor rather than a pile of pictures:
    ///
    /// * an unmapped window is not on the screen, and **neither is anything inside it** — a client
    ///   hides a toolbar by unmapping it and leaves its children mapped, and painting them anyway
    ///   puts an interface on the screen that the program believes it has hidden;
    /// * a child is **clipped to its parent**: a window cannot draw outside the window it is in. A
    ///   compositor that lets it shows pixels the client never asked for, and the client's next
    ///   frame paints over them again — so the region alternates between two pictures for as long
    ///   as both keep drawing, which is exactly what a fast flicker in a small area looks like.
    fn paint_tree(&self, screen: &mut Screen, host_xid: u32, clip: crate::frame::Rect) {
        let Some(window) = self.windows.get(&host_xid) else { return };
        if !window.mapped {
            return;
        }
        let (wx, wy) = self.absolute(host_xid);
        let left = i32::from(wx).max(0);
        let top = i32::from(wy).max(0);
        let right = (i32::from(wx) + i32::from(window.width)).max(left);
        let bottom = (i32::from(wy) + i32::from(window.height)).max(top);
        let placed = crate::frame::Rect::new(
            left as u16,
            top as u16,
            (right - left) as u16,
            (bottom - top) as u16,
        );
        let Some(visible) = placed.intersect(&clip) else { return };
        let source_x = (i32::from(visible.x) - i32::from(wx)) as i16;
        let source_y = (i32::from(visible.y) - i32::from(wy)) as i16;
        screen.blit_from(
            &window.canvas,
            source_x,
            source_y,
            visible.x as i16,
            visible.y as i16,
            visible.width,
            visible.height,
        );
        // The children get the parent's *visible* rectangle as their clip: what they draw beyond it
        // is not on the screen.
        for child in self.children_of(host_xid) {
            self.paint_tree(screen, child, visible);
        }
    }

    /// Recomposite the rectangle a drawing op just changed, given in the window's own coordinates.
    fn present(&mut self, host_xid: u32, x: i16, y: i16, width: u16, height: u16) {
        let Some((wx, wy, _, _)) = self.window_rect(host_xid) else { return };
        let left = i32::from(wx) + i32::from(x);
        let top = i32::from(wy) + i32::from(y);
        let clip = crate::frame::Rect::new(
            left.max(0) as u16,
            top.max(0) as u16,
            width,
            height,
        );
        self.composite(Some(clip));
    }

    /// Recomposite everything (geometry changed: a move, a map, an unmap).
    fn present_all(&mut self) {
        self.composite(None);
    }

    /// Fill a rectangle of one drawable with a canonical pixel — a window's fill lands in the
    /// window's own pixels and is composited from there, a pixmap's in its own buffer.
    fn fill_at(&mut self, host_xid: u32, x: i16, y: i16, width: u16, height: u16, value: u32) {
        let is_window = self.is_window(host_xid);
        if let Some(canvas) = self.canvas_for_drawing(host_xid) {
            canvas.fill(x, y, width, height, value);
        }
        if is_window {
            self.present(host_xid, x, y, width, height);
        }
    }

    /// Copy a composed box into a drawable, clipping to it exactly as the drawing ops do.
    fn blit_canvas(&mut self, host_xid: u32, canvas: &Canvas, x: i16, y: i16) {
        let is_window = self.is_window(host_xid);
        if let Some(target) = self.canvas_for_drawing(host_xid) {
            target.copy(canvas, 0, 0, x, y, canvas.width, canvas.height);
        }
        if is_window {
            self.present(host_xid, x, y, canvas.width, canvas.height);
        }
    }

    /// `ImageText8`/`ImageText16`: a string at the drawable's `(x, y)`, which is the **baseline** of
    /// the first character, with a background box around it.
    fn draw_image_text(&mut self, host_xid: u32, body: &[u8], chars: &[u16], foreground: u32, background: u32) {
        let (x, baseline) = request_origin(body);
        self.draw_text_at(host_xid, chars, foreground, x, baseline, Some(background));
    }

    /// `PolyText8`/`PolyText16`: a list of text runs and font changes, each drawn at the running pen.
    ///
    /// The core has already translated the font ids in the list to **host** xids (and written them
    /// big-endian), so a font a run names is one of ours.
    fn draw_poly_text(&mut self, host_xid: u32, foreground: u32, body: &[u8], two_byte: bool) {
        if body.len() < 12 {
            return;
        }
        let (mut pen_x, baseline) = request_origin(body);
        let mut font_xid = self.current_font;
        let mut offset = 12usize;
        while offset < body.len() {
            let length = usize::from(body[offset]);
            if length == 0 {
                break; // the list's terminator
            }
            if length == 255 {
                if offset + 5 > body.len() {
                    break;
                }
                font_xid = Some(u32::from_be_bytes([
                    body[offset + 1],
                    body[offset + 2],
                    body[offset + 3],
                    body[offset + 4],
                ]));
                offset += 5;
                continue;
            }
            let step = if two_byte { 2 * length } else { length };
            if offset + 1 + step > body.len() {
                break;
            }
            let chars: Vec<u16> = if two_byte {
                body[offset + 1..offset + 1 + step]
                    .chunks_exact(2)
                    .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                    .collect()
            } else {
                body[offset + 1..offset + 1 + step].iter().map(|byte| u16::from(*byte)).collect()
            };
            let previous = self.current_font;
            self.current_font = font_xid;
            let advance = self.draw_text_at(host_xid, &chars, foreground, pen_x, baseline, None);
            self.current_font = previous;
            pen_x = pen_x.saturating_add(advance);
            offset += 1 + step;
            // Every item is padded so the next one starts on a four-byte boundary.
            offset += (4 - (offset % 4)) % 4;
        }
    }

    /// Compose a run of characters into a box and blit it at `(x, baseline)`; returns the advance
    /// drawn. `background` is the box `ImageText` paints and `PolyText` does not.
    fn draw_text_at(
        &mut self,
        host_xid: u32,
        chars: &[u16],
        foreground: u32,
        x: i16,
        baseline: i16,
        background: Option<u32>,
    ) -> i16 {
        let Some(font_xid) = self.current_font else { return 0 };
        let Some(mut font) = self.open_fonts.remove(&font_xid) else { return 0 };
        let ascent = font.metrics.font_ascent;
        let box_canvas = text_box(&mut font, chars, foreground, background);
        self.open_fonts.insert(font_xid, font);
        let Some(box_canvas) = box_canvas else { return 0 };
        let advance = box_canvas.width as i16;
        // The box's top is one ascent above the baseline.
        let top = baseline.saturating_sub(ascent);
        self.blit_canvas(host_xid, &box_canvas, x, top);
        advance
    }

    /// Run a primitive over a drawable's canvas, then recomposite it if the drawable is a window.
    ///
    /// The primitives work on a [`Canvas`], so this is the one place that decides *which* canvas —
    /// which is also why the root stopped being a special case: it has one like everything else.
    fn draw_on<F>(&mut self, host_xid: u32, clip: crate::frame::Rect, primitive: F)
    where
        F: FnOnce(&mut Canvas),
    {
        let is_window = self.is_window(host_xid);
        if let Some(canvas) = self.canvas_for_drawing(host_xid) {
            primitive(canvas);
        }
        if is_window {
            self.present(host_xid, clip.x as i16, clip.y as i16, clip.width, clip.height);
        }
    }

    /// The screen, locked: the drawing ops that write to the *root* go through it.
    fn windows_guard(&self) -> MutexGuard<'_, Screen> {
        self.screen.lock().expect("screen poisoned")
    }

    fn next_xid(&mut self) -> u32 {
        let xid = self.next_xid;
        self.next_xid += 1;
        if self.next_xid == 0 {
            self.next_xid = 0x0100_0000;
        }
        xid
    }
}

/// A `ListFonts` reply (X11 §ListFonts): the 32-byte header, then the names, each as
/// `length:u8 name`, padded to a multiple of four. `reply_length` counts the bytes after the header.
///
/// Built here rather than in `yserver-protocol` because the protocol crate has no writer for this
/// one reply, and the layout is small enough to state exactly: type 1, pad, sequence (filled in by
/// the core), `reply_length` in 4-byte units, then `numberOfNames`.
pub fn list_fonts_reply(names: &[&str]) -> Vec<u8> {
    let mut data = Vec::new();
    for name in names {
        let len = u8::try_from(name.len()).unwrap_or(u8::MAX);
        data.push(len);
        data.extend_from_slice(&name.as_bytes()[..usize::from(len)]);
    }
    let pad = (4 - (data.len() % 4)) % 4;
    data.resize(data.len() + pad, 0);

    let mut reply = vec![0u8; 32 + data.len()];
    reply[0] = 1;
    reply[4..8].copy_from_slice(&u32::try_from(data.len() / 4).unwrap_or(0).to_le_bytes());
    reply[8..10].copy_from_slice(&u16::try_from(names.len()).unwrap_or(u16::MAX).to_le_bytes());
    reply[32..].copy_from_slice(&data);
    reply
}

impl Backend for FramebufferBackend {
    #[allow(unused_variables)]
    fn apply_clip_state( &mut self, origin: Option<OriginContext>, clip: &ClipState, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn apply_draw_state( &mut self, origin: Option<OriginContext>, state: &DrawState, ) -> io::Result<()> {
        // The font is the one piece of GC state the text requests need and are not given: `ImageText8`
        // says "draw this string", and the font comes from the GC the core already resolved.
        self.current_font = state.font.map(|font| font.as_raw());
        self.current_line_width = state.line_width;
        self.current_fill_rule = match state.fill_rule {
            yserver_core::backend::FillRule::Winding => FillRule::Winding,
            _ => FillRule::EvenOdd,
        };
        self.current_arc_mode = match state.arc_mode {
            yserver_core::backend::ArcMode::Chord => ArcClosure::Chord,
            _ => ArcClosure::PieSlice,
        };
        self.current_clip = clip_from_state(&state.clip);
        Ok(())
    }

    #[allow(unused_variables)]
    fn apply_fill_state( &mut self, origin: Option<OriginContext>, fill: &FillState, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn argb_colormap_xid(&self) -> Option<u32> {
        None
    }

    #[allow(unused_variables)]
    fn argb_visual_xid(&self) -> Option<u32> {
        None
    }

    #[allow(unused_variables)]
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[allow(unused_variables)]
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    #[allow(unused_variables)]
    fn change_subwindow_attributes( &mut self, origin: Option<OriginContext>, host_xid: u32, value_mask: u32, values: &[u32], ) -> io::Result<()> {
        // CWBackPixel is the one attribute that changes what we draw (a background to paint);
        // everything else (cursor, event mask, border, …) is the core's business.
        const CW_BACK_PIXEL: u32 = 0x0000_0002;
        if value_mask & CW_BACK_PIXEL != 0 {
            if let (Some(window), Some(pixel)) = (self.windows.get_mut(&host_xid), values.first()) {
                window.background = *pixel;
            }
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn clear_clip_rectangles(&mut self, origin: Option<OriginContext>) -> io::Result<()> {
        self.current_clip = None;
        Ok(())
    }

    #[allow(unused_variables)]
    fn close_font(&mut self, origin: Option<OriginContext>, host_xid: u32) -> io::Result<()> {
        self.open_fonts.remove(&host_xid);
        if self.current_font == Some(host_xid) {
            self.current_font = None;
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn composite_opcode(&self) -> Option<u8> {
        None
    }

    #[allow(unused_variables)]
    fn configure_subwindow( &mut self, origin: Option<OriginContext>, host_xid: u32, config: HostSubwindowConfig, ) -> io::Result<()> {
        let before = self.window_rect(host_xid);
        if let Some(window) = self.windows.get_mut(&host_xid) {
            if let Some(x) = config.x { window.x = x }
            if let Some(y) = config.y { window.y = y }
            if let Some(width) = config.width {
                window.width = width;
                window.canvas = Canvas::new(width, window.height, SCREEN_DEPTH);
            }
            if let Some(height) = config.height {
                window.height = height;
                window.canvas = Canvas::new(window.width, height, SCREEN_DEPTH);
            }
        }
        // A moved or resized window changes what belongs where: recomposite the whole scene. This is
        // the step the "draw straight onto the screen" shortcut could not do, and the reason dragging
        // a window used to leave a hole.
        if before != self.window_rect(host_xid) {
            self.present_all();
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn copy_area( &mut self, origin: Option<OriginContext>, src_host_xid: u32, dst_host_xid: u32, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16, ) -> io::Result<()> {
        // Clip both ends to their own drawable, then copy the overlap: the source supplies what it
        // has, the destination shifts by however much was cut off at the start.
        let Some(source) = self.clip_region(src_host_xid, src_x, src_y, width, height) else { return Ok(()) };
        let (dx, dy) = (
            dst_x.saturating_add(source.x.saturating_sub(src_x)),
            dst_y.saturating_add(source.y.saturating_sub(src_y)),
        );
        let Some(destination) = self.clip_region(dst_host_xid, dx, dy, source.width, source.height) else {
            return Ok(());
        };
        let (sx, sy) = (
            source.x.saturating_add(destination.x.saturating_sub(dx)),
            source.y.saturating_add(destination.y.saturating_sub(dy)),
        );
        let (width, height) = (destination.width, destination.height);
        let (dx, dy) = (destination.x, destination.y);

        // Every drawable is a canvas (a window's, the root's, or a pixmap's), so this is a plain
        // buffer-to-buffer copy. The source is taken out of its map for the duration so both ends
        // can be borrowed at once.
        if src_host_xid == dst_host_xid {
            if let Some(canvas) = self.canvas_for_drawing(dst_host_xid) {
                canvas.copy_self(sx, sy, dx, dy, width, height);
            }
        } else {
            let mut taken = None;
            if self.is_window(src_host_xid) {
                if let Some(window) = self.windows.get_mut(&src_host_xid) {
                    taken = Some(std::mem::replace(&mut window.canvas, Canvas::new(0, 0, SCREEN_DEPTH)));
                }
            } else {
                taken = self.pixmaps.remove(&src_host_xid);
            }
            if let (Some(source_canvas), Some(destination_canvas)) =
                (taken.as_ref(), self.canvas_for_drawing(dst_host_xid))
            {
                destination_canvas.copy(source_canvas, sx, sy, dx, dy, width, height);
            }
            if let Some(source_canvas) = taken {
                if self.is_window(src_host_xid) {
                    if let Some(window) = self.windows.get_mut(&src_host_xid) {
                        window.canvas = source_canvas;
                    }
                } else {
                    self.pixmaps.insert(src_host_xid, source_canvas);
                }
            }
        }
        if self.is_window(dst_host_xid) {
            self.present(dst_host_xid, dx, dy, width, height);
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn copy_plane( &mut self, origin: Option<OriginContext>, src_host_xid: u32, dst_host_xid: u32, src_x: i16, src_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16, plane: u32, ) -> io::Result<()> {
        // The source plane's bits become the destination's pixels, 0 or 1. That is what a client
        // wants from a *mask* (shapes, stipples, glyph bitmaps); a coloured pattern through
        // `CopyPlane` needs the GC's foreground, which this backend does not track yet.
        let Some(bit) = (0..32).find(|bit| plane & (1 << bit) != 0) else { return Ok(()) };
        let Some(region) = self.clip_region(src_host_xid, src_x, src_y, width, height) else { return Ok(()) };
        let mut mask = Canvas::new(region.width, region.height, 1);
        let mut read_from = Canvas::new(region.width, region.height, 24);
        if let Some(pixmap) = self.pixmaps.get(&src_host_xid) {
            let single = pixmap.get_image(2, region.x, region.y, region.width, region.height, 1 << bit);
            // A depth-1 source reads back as a bitmap; put it into the mask's pixels.
            put_plane_bits(&mut mask, &single, region.width, region.height);
        } else {
            let (wx, wy) = self.to_screen(src_host_xid, region.x, region.y);
            let screen = std::sync::Arc::clone(&self.screen);
            let screen = screen.lock().expect("screen poisoned");
            screen.read_into(&mut read_from, wx, wy, 0, 0, region.width, region.height);
            put_plane_bits(&mut mask, &read_from.get_image(2, 0, 0, region.width, region.height, 1 << bit), region.width, region.height);
        }
        let (dx, dy) = (
            dst_x.saturating_add(region.x.saturating_sub(src_x)),
            dst_y.saturating_add(region.y.saturating_sub(src_y)),
        );
        if let Some(destination) = self.pixmaps.get_mut(&dst_host_xid) {
            for row in 0..region.height {
                for column in 0..region.width {
                    destination.set(dx.saturating_add(column as i16) as u16, dy.saturating_add(row as i16) as u16, mask.pixel(column, row));
                }
            }
            return Ok(());
        }
        let Some(destination) = self.clip_region(dst_host_xid, dx, dy, region.width, region.height) else { return Ok(()) };
        let (wx, wy) = self.to_screen(dst_host_xid, destination.x, destination.y);
        let mut screen = self.windows_guard();
        for row in 0..destination.height {
            for column in 0..destination.width {
                screen.fill(wx + column as i16, wy + row as i16, 1, 1, mask.pixel(column, row));
            }
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn create_cursor( &mut self, origin: Option<OriginContext>, source_pixmap: PixmapHandle, mask_pixmap: Option<PixmapHandle>, fore: (u16, u16, u16), back: (u16, u16, u16), hot_x: u16, hot_y: u16, ) -> io::Result<CursorHandle> {
        Ok(CursorHandle::from_raw_panicking(self.next_xid()))
    }

    #[allow(unused_variables)]
    fn create_glyph_cursor( &mut self, origin: Option<OriginContext>, source_font: FontHandle, mask_font: Option<FontHandle>, source_char: u16, mask_char: u16, fore: (u16, u16, u16), back: (u16, u16, u16), ) -> io::Result<CursorHandle> {
        Ok(CursorHandle::from_raw_panicking(self.next_xid()))
    }

    #[allow(unused_variables)]
    fn create_pixmap( &mut self, origin: Option<OriginContext>, depth: u8, width: u16, height: u16, ) -> io::Result<PixmapHandle> {
        let xid = self.next_xid();
        self.pixmaps.insert(xid, Canvas::new(width, height, depth));
        Ok(PixmapHandle::from_raw_panicking(xid))
    }

    #[allow(unused_variables)]
    fn create_subwindow( &mut self, origin: Option<OriginContext>, host_parent: WindowHandle, x: i16, y: i16, width: u16, height: u16, border_width: u16, visual: HostSubwindowVisual, background_pixel: Option<u32>, background_pixmap: Option<u32>, ) -> io::Result<WindowHandle> {
        let xid = self.next_xid();
        let parent = host_parent.as_raw();
        self.windows.insert(
            xid,
            Window {
                parent,
                x,
                y,
                width,
                height,
                mapped: false,
                background: background_pixel.unwrap_or(0),
                canvas: {
                    let mut canvas = Canvas::new(width, height, SCREEN_DEPTH);
                    if let Some(background) = background_pixel {
                        canvas.fill(0, 0, width, height, background);
                    }
                    canvas
                },
            },
        );
        if let Some(background) = background_pixel {
            self.fill_at(xid, 0, 0, width, height, background);
        }
        Ok(WindowHandle::from_raw_panicking(xid))
    }

    #[allow(unused_variables)]
    fn define_cursor( &mut self, origin: Option<OriginContext>, host_window_xid: u32, cursor_host_xid: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn destroy_subwindow(&mut self, origin: Option<OriginContext>, host_xid: u32) -> io::Result<()> {
        // A destroyed window takes its descendants with it (X11 does the same).
        let mut removed = vec![host_xid];
        while let Some(xid) = removed.pop() {
            self.windows.remove(&xid);
            self.mapped_order.retain(|mapped| *mapped != xid);
            let children: Vec<u32> = self
                .windows
                .iter()
                .filter(|(_, window)| window.parent == xid)
                .map(|(xid, _)| *xid)
                .collect();
            removed.extend(children);
        }
        self.present_all();
        Ok(())
    }

    #[allow(unused_variables)]
    fn fb_dimensions(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    #[allow(unused_variables)]
    fn fill_poly( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, coord_mode: u8, points: &[u8], ) -> io::Result<()> {
        let mode = Coordinates::from_protocol(coord_mode);
        let path = draw::points(points, mode, (0, 0));
        let Some(bounds) = draw::bounds(&path) else { return Ok(()) };
        let rule = self.current_fill_rule;
        self.draw_on(host_xid, bounds, |canvas| draw::fill_polygon(canvas, &path, rule, foreground));
        Ok(())
    }

    #[allow(unused_variables)]
    fn fill_rectangle( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, x: i16, y: i16, width: u16, height: u16, ) -> io::Result<()> {
        self.fill_at(host_xid, x, y, width, height, foreground);
        Ok(())
    }

    #[allow(unused_variables)]
    fn free_pixmap(&mut self, origin: Option<OriginContext>, host_xid: u32) -> io::Result<()> {
        self.pixmaps.remove(&host_xid);
        Ok(())
    }

    #[allow(unused_variables)]
    fn get_atom_name( &mut self, origin: Option<OriginContext>, atom: u32, ) -> io::Result<Option<String>> {
        let _ = (origin, atom);
        Ok(None)
    }

    #[allow(unused_variables)]
    fn get_image( &mut self, origin: Option<OriginContext>, host_xid: u32, format: u8, x: i16, y: i16, width: u16, height: u16, plane_mask: u32, ) -> io::Result<Option<Vec<u8>>> {
        if host_xid == ROOT_HOST_XID {
            let Some(region) = self.clip_region(host_xid, x, y, width, height) else {
                return Ok(Some(get_image_reply(SCREEN_DEPTH, &[])));
            };
            let mut root = Canvas::new(region.width, region.height, SCREEN_DEPTH);
            {
                let screen = std::sync::Arc::clone(&self.screen);
                let screen = screen.lock().expect("screen poisoned");
                screen.read_into(&mut root, region.x, region.y, 0, 0, region.width, region.height);
            }
            let data = root.get_image(format, 0, 0, region.width, region.height, plane_mask);
            return Ok(Some(get_image_reply(SCREEN_DEPTH, &data)));
        }
        let Some((data, depth)) = self.canvas_of(host_xid).map(|canvas| {
            (canvas.get_image(format, x, y, width, height, plane_mask), canvas.depth)
        }) else {
            return Ok(None);
        };
        Ok(Some(get_image_reply(depth, &data)))
    }

    #[allow(unused_variables)]
    fn get_keyboard_mapping( &mut self, origin: Option<OriginContext>, first_keycode: u8, count: u8, ) -> io::Result<(u8, Vec<u32>)> {
        let _ = origin;
        // What a client needs to turn the keycode in an event into a character: the *compiled*
        // keymap when there is one, so a client and the server agree about the layout. (Viewer input
        // is cooked by `xserver/input`, which carries the standard US layout; making that read the
        // same keymap is the follow-up that removes the second source of truth.)
        if let Some(xkb) = self.xkb.as_ref() {
            let (keysyms_per_keycode, keysyms) = xkb.keysyms(first_keycode, count);
            if !keysyms.is_empty() {
                return Ok((keysyms_per_keycode, keysyms));
            }
        }
        // No keymap to consult (a machine without `xkb-data`): answer from the built-in layout. An
        // empty keymap — which this used to answer — still delivers *events*, but every client
        // reports `NoSymbol` for them.
        Ok(crate::xserver::input::keyboard_mapping(first_keycode, count))
    }

    #[allow(unused_variables)]
    fn get_modifier_mapping(&mut self, origin: Option<OriginContext>) -> io::Result<(u8, Vec<u8>)> {
        // Eight modifier groups, two keycodes each, in X11's order:
        // Shift, Lock, Control, Mod1 (Alt), Mod2 (NumLock), Mod3, Mod4 (Super), Mod5. The reply the
        // core builds asserts `len == 8 * keycodes_per_modifier`, so a short answer panics the whole
        // core loop — this used to answer 0 and took the session's screen with it the first time a
        // client asked (`xterm` does, at startup).
        const KEYCODES_PER_MODIFIER: u8 = 2;
        let mapping: [u8; 16] = [
            50, 62, // Shift_L, Shift_R
            66, 0,  // Caps_Lock, (none)
            37, 105, // Control_L, Control_R
            64, 108, // Alt_L, Alt_R
            77, 0,  // Num_Lock, (none)
            0, 0,   // Mod3
            133, 134, // Super_L, Super_R
            0, 0,   // Mod5
        ];
        Ok((KEYCODES_PER_MODIFIER, mapping.to_vec()))
    }

    #[allow(unused_variables)]
    fn image_text16( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, background: u32, text_len: u8, body: &[u8], ) -> io::Result<()> {
        // The string is `text_len` 16-bit codes in the client's byte order. Every client this server
        // serves so far is little-endian (the setup's image byte order is LSBFirst); a big-endian
        // client would need the swap the core does not do for this request.
        let chars: Vec<u16> = body[12.min(body.len())..]
            .chunks_exact(2)
            .take(usize::from(text_len))
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        self.draw_image_text(host_xid, body, &chars, foreground, background);
        Ok(())
    }

    #[allow(unused_variables)]
    fn image_text8( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, background: u32, text_len: u8, body: &[u8], ) -> io::Result<()> {
        // The text starts after the drawable, the GC and the origin: `ImageText8`'s wire layout.
        let chars: Vec<u16> = body[12.min(body.len())..]
            .iter()
            .take(usize::from(text_len))
            .map(|byte| u16::from(*byte))
            .collect();
        self.draw_image_text(host_xid, body, &chars, foreground, background);
        Ok(())
    }

    #[allow(unused_variables)]
    fn list_fonts_proxy( &mut self, origin: Option<OriginContext>, max_names: u16, pattern: &str, ) -> io::Result<Vec<u8>> {
        // The catalogue is the *whole* answer, in both directions: every name reported here is one
        // `open_font` can resolve, which is what libX11's `XCreateFontSet` depends on when it
        // re-opens the `XA_FONT` property we handed it.
        let names = self.fonts.names(pattern, usize::from(max_names));
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        Ok(list_fonts_reply(&refs))
    }

    #[allow(unused_variables)]
    fn list_fonts_with_info_proxy( &mut self, origin: Option<OriginContext>, max_names: u16, pattern: &str, intern_atom: &mut dyn FnMut(&str) -> u32, ) -> io::Result<Vec<Vec<u8>>> {
        let names = self.fonts.names(pattern, usize::from(max_names));
        let total = names.len();
        let mut replies = Vec::with_capacity(total + 1);
        for (index, name) in names.iter().enumerate() {
            let Ok(font) = self.fonts.open(name) else { continue };
            let mut metrics = font.metrics.clone();
            let wire_name = font.name.clone();
            // Properties travel as (atom, value) pairs. A string value becomes an atom; the `FONT`
            // property must be the name this server can re-open, which is what libX11's
            // `XCreateFontSet` reads back when it resolves a bare name like `fixed`.
            let mut properties = Vec::with_capacity(metrics.named_properties.len() * 8 + 8);
            for (name, value) in std::mem::take(&mut metrics.named_properties) {
                if name == "FONT" {
                    continue;
                }
                let atom = intern_atom(&name);
                let value = match value {
                    yserver_protocol::x11::FontPropValue::Card(card) => card,
                    yserver_protocol::x11::FontPropValue::Int(int) => int as u32,
                    yserver_protocol::x11::FontPropValue::Str(text) => intern_atom(&text),
                };
                properties.extend_from_slice(&atom.to_le_bytes());
                properties.extend_from_slice(&value.to_le_bytes());
            }
            let font_atom = intern_atom(&wire_name);
            properties.extend_from_slice(&18u32.to_le_bytes());
            properties.extend_from_slice(&font_atom.to_le_bytes());
            metrics.properties = properties;
            let mut reply = Vec::new();
            yserver_protocol::x11::write_list_fonts_with_info_reply(
                &mut reply,
                yserver_protocol::x11::ClientByteOrder::LittleEndian,
                yserver_protocol::x11::SequenceNumber(0),
                &metrics,
                &wire_name,
                u32::try_from(total - index - 1).unwrap_or(0),
            )?;
            replies.push(reply);
        }
        // The stream always ends with the terminator, even when nothing matched: a client like
        // `xlsfonts` waits for it.
        let mut terminator = Vec::new();
        yserver_protocol::x11::write_list_fonts_with_info_terminator(
            &mut terminator,
            yserver_protocol::x11::ClientByteOrder::LittleEndian,
            yserver_protocol::x11::SequenceNumber(0),
        )?;
        replies.push(terminator);
        Ok(replies)
    }

    #[allow(unused_variables)]
    fn map_subwindow(&mut self, origin: Option<OriginContext>, host_xid: u32) -> io::Result<()> {
        if let Some(window) = self.windows.get_mut(&host_xid) {
            window.mapped = true;
        }
        // Input hit-tests the last-mapped window (there is no stacking order to consult yet).
        if !self.mapped_order.contains(&host_xid) {
            self.mapped_order.push(host_xid);
        }
        self.present_all();
        Ok(())
    }

    #[allow(unused_variables)]
    fn name_window_pixmap( &mut self, origin: Option<OriginContext>, host_window: WindowHandle, ) -> io::Result<PixmapHandle> {
        Ok(PixmapHandle::from_raw_panicking(self.next_xid()))
    }

    #[allow(unused_variables)]
    fn on_host_input(&mut self, state: &mut yserver_core::server::ServerState, ev: yserver_core::core_loop::HostInputEvent) {
        // The core hands input to the backend, and the backend fans it out to the clients that
        // selected for it. Our producer is a viewer (see `xserver::input`), so the events arrive
        // already in X's terms: the pointer in framebuffer coordinates, keys as X keycodes.
        use yserver_core::core_loop::message::HostInputEvent;
        match ev {
            HostInputEvent::PointerMotion { x, y, time, relative, dx, dy } => {
                self.pointer_x = x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                self.pointer_y = y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                let host_xid = self.deepest_window_at(x, y);
                let (event_x, event_y) = self.event_coordinates(host_xid);
                let event = HostPointerEvent {
                    kind: PointerEventKind::MotionNotify,
                    host_xid,
                    detail: 0,
                    time,
                    root_x: self.pointer_x,
                    root_y: self.pointer_y,
                    event_x,
                    event_y,
                    state: self.pointer_mask,
                    crossing_mode: 0,
                    child: 0,
                    raw_dx: dx,
                    raw_dy: dy,
                };
                let _ = relative;
                self.fanout_pointer(state, event);
            }
            HostInputEvent::PointerButton { button, pressed, time } => {
                let Some(detail) = x_button_number(button) else {
                    harness_log::debug(
                        "harness-display",
                        format!("input: unmapped button code 0x{button:x}, dropping it"),
                    );
                    return;
                };
                let bit = x_button_mask(detail);
                // X11's `state` is the button state *immediately before* the event takes effect: a
                // press reports the mask without its own bit, a release with it.
                let state_bits = if pressed { self.pointer_mask } else { self.pointer_mask | bit };
                if pressed {
                    self.pointer_mask |= bit;
                } else {
                    self.pointer_mask &= !bit;
                }
                let host_xid = self.deepest_window_at(i32::from(self.pointer_x), i32::from(self.pointer_y));
                let (event_x, event_y) = self.event_coordinates(host_xid);
                let event = HostPointerEvent {
                    kind: if pressed { PointerEventKind::ButtonPress } else { PointerEventKind::ButtonRelease },
                    host_xid,
                    detail,
                    time,
                    root_x: self.pointer_x,
                    root_y: self.pointer_y,
                    event_x,
                    event_y,
                    state: state_bits,
                    crossing_mode: 0,
                    child: 0,
                    raw_dx: 0,
                    raw_dy: 0,
                };
                self.fanout_pointer(state, event);
            }
            HostInputEvent::Key(key) => {
                log::debug!(
                    "key input: keycode={} pressed={} focus_raw={} pointer_root=({},{})",
                    key.keycode, key.pressed, state.core_focus.raw, state.pointer_root.0, state.pointer_root.1
                );
                // The keys' modifier state is cooked by the producer (it is the side that knows the
                // keysyms), so this is the fan-out and nothing else.
                let _dropped = yserver_core::core_loop::key_fanout::key_event_fanout_to_state(state, self, key);
            }
            _ => {}
        }
    }

    #[allow(unused_variables)]
    fn on_page_flip_ready(&mut self, state: &mut yserver_core::server::ServerState, drm_fd: std::os::fd::RawFd) {
        let _ = (state, drm_fd);
    }

    #[allow(unused_variables)]
    fn open_font( &mut self, origin: Option<OriginContext>, name: &str, ) -> io::Result<(FontHandle, yserver_protocol::x11::FontMetrics)> {
        let font = match self.fonts.open(name) {
            Ok(font) => font,
            Err(err) => {
                harness_log::debug(
                    "harness-display",
                    format!("open_font: {name:?} is not in the catalogue ({err})"),
                );
                return Err(err);
            }
        };
        let xid = self.next_xid();
        let metrics = font.metrics.clone();
        self.open_fonts.insert(xid, font);
        Ok((FontHandle::from_raw_panicking(xid), metrics))
    }

    #[allow(unused_variables)]
    fn ping(&mut self, origin: Option<OriginContext>) -> io::Result<()> {
        let _ = origin;
        Ok(())
    }

    #[allow(unused_variables)]
    fn poll_fds(&self) -> Vec<(std::os::fd::RawFd, BackendFdKind)> {
        Vec::new()
    }

    #[allow(unused_variables)]
    fn poly_arc( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, arcs: &[u8], ) -> io::Result<()> {
        let list = draw::arcs(arcs);
        let Some(first) = list.first().copied() else { return Ok(()) };
        let mut clip = crate::frame::Rect::new(
            first.x.max(0) as u16,
            first.y.max(0) as u16,
            first.width,
            first.height,
        );
        for arc in &list[1..] {
            clip = clip.union(&crate::frame::Rect::new(
                arc.x.max(0) as u16,
                arc.y.max(0) as u16,
                arc.width,
                arc.height,
            ));
        }
        let width = self.current_line_width.max(1);
        self.draw_on(host_xid, clip, |canvas| {
            for arc in &list {
                draw::arc(canvas, arc, width, foreground);
            }
        });
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_fill_arc( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, arcs: &[u8], ) -> io::Result<()> {
        let list = draw::arcs(arcs);
        let Some(first) = list.first().copied() else { return Ok(()) };
        let mut clip = crate::frame::Rect::new(
            first.x.max(0) as u16,
            first.y.max(0) as u16,
            first.width,
            first.height,
        );
        for arc in &list[1..] {
            clip = clip.union(&crate::frame::Rect::new(
                arc.x.max(0) as u16,
                arc.y.max(0) as u16,
                arc.width,
                arc.height,
            ));
        }
        let closure = self.current_arc_mode;
        self.draw_on(host_xid, clip, |canvas| {
            for arc in &list {
                draw::fill_arc(canvas, arc, closure, foreground);
            }
        });
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_fill_rectangle( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, rectangles: &[u8], ) -> io::Result<()> {
        // The wire form is a run of `x:i16, y:i16, width:u16, height:u16` records.
        for record in rectangles.chunks_exact(8) {
            let x = i16::from_le_bytes([record[0], record[1]]);
            let y = i16::from_le_bytes([record[2], record[3]]);
            let width = u16::from_le_bytes([record[4], record[5]]);
            let height = u16::from_le_bytes([record[6], record[7]]);
            self.fill_at(host_xid, x, y, width, height, foreground);
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_line( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, coordinate_mode: u8, points: &[u8], ) -> io::Result<()> {
        let mode = Coordinates::from_protocol(coordinate_mode);
        // A `PolyLine` in `Previous` mode starts from the request's origin, which the core has
        // already turned into absolute coordinates for the first point.
        let path = draw::points(points, mode, (0, 0));
        let Some(bounds) = draw::bounds(&path) else { return Ok(()) };
        let width = self.current_line_width;
        self.draw_on(host_xid, bounds, |canvas| draw::polyline(canvas, &path, width.max(1), foreground));
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_point( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, coordinate_mode: u8, points: &[u8], ) -> io::Result<()> {
        let mode = Coordinates::from_protocol(coordinate_mode);
        let path = draw::points(points, mode, (0, 0));
        let Some(bounds) = draw::bounds(&path) else { return Ok(()) };
        self.draw_on(host_xid, bounds, |canvas| {
            for point in &path {
                draw::point(canvas, *point, foreground);
            }
        });
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_rectangle( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, rectangles: &[u8], ) -> io::Result<()> {
        // A run of `x:i16, y:i16, width:u16, height:u16` records, outlined.
        let width = self.current_line_width.max(1);
        let mut records = Vec::with_capacity(rectangles.len() / 8);
        for record in rectangles.chunks_exact(8) {
            records.push((
                i16::from_le_bytes([record[0], record[1]]),
                i16::from_le_bytes([record[2], record[3]]),
                u16::from_le_bytes([record[4], record[5]]),
                u16::from_le_bytes([record[6], record[7]]),
            ));
        }
        let Some(first) = records.first().copied() else { return Ok(()) };
        let mut clip = rectangle_clip(first);
        for record in records.iter().skip(1) {
            clip = clip.union(&rectangle_clip(*record));
        }
        self.draw_on(host_xid, clip, |canvas| {
            for (x, y, w, h) in &records {
                draw::rectangle(canvas, *x, *y, *w, *h, width, foreground);
            }
        });
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_segment( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, segments: &[u8], ) -> io::Result<()> {
        // Four i16 per segment: two independent endpoints.
        let width = self.current_line_width.max(1);
        let mut list = Vec::with_capacity(segments.len() / 8);
        for segment in segments.chunks_exact(8) {
            let from = (
                i16::from_le_bytes([segment[0], segment[1]]),
                i16::from_le_bytes([segment[2], segment[3]]),
            );
            let to = (
                i16::from_le_bytes([segment[4], segment[5]]),
                i16::from_le_bytes([segment[6], segment[7]]),
            );
            list.push((from, to));
        }
        let Some((from, to)) = list.first().copied() else { return Ok(()) };
        let mut clip = draw::bounds(&[from, to]).unwrap_or_else(|| crate::frame::Rect::new(0, 0, 0, 0));
        for (from, to) in list.iter().skip(1) {
            if let Some(bounds) = draw::bounds(&[*from, *to]) {
                clip = clip.union(&bounds);
            }
        }
        self.draw_on(host_xid, clip, |canvas| {
            for (from, to) in &list {
                draw::line(canvas, *from, *to, width, foreground);
            }
        });
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_text16( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, body: &[u8], ) -> io::Result<()> {
        self.draw_poly_text(host_xid, foreground, body, true);
        Ok(())
    }

    #[allow(unused_variables)]
    fn poly_text8( &mut self, origin: Option<OriginContext>, host_xid: u32, foreground: u32, body: &[u8], ) -> io::Result<()> {
        self.draw_poly_text(host_xid, foreground, body, false);
        Ok(())
    }

    #[allow(unused_variables)]
    fn put_image( &mut self, origin: Option<OriginContext>, host_xid: u32, depth: u8, width: u16, height: u16, dst_x: i16, dst_y: i16, data: &[u8], ) -> io::Result<()> {
        let is_window = self.is_window(host_xid);
        if let Some(canvas) = self.canvas_for_drawing(host_xid) {
            canvas.put_image(data, depth, width, height, dst_x, dst_y);
        }
        if is_window {
            self.present(host_xid, dst_x, dst_y, width, height);
        }
        Ok(())
    }

    #[allow(unused_variables)]
    fn query_pointer(&mut self, origin: Option<OriginContext>) -> io::Result<PointerPosition> {
        let _ = origin;
        Ok(PointerPosition { same_screen: true, win_x: self.pointer_x, win_y: self.pointer_y, mask: self.pointer_mask })
    }

    #[allow(unused_variables)]
    fn randr_outputs_and_modes( &mut self, ) -> (Vec<yserver_core::randr::RandrOutput>, Vec<yserver_core::randr::RandrMode>) {
        // One synthetic output describing our own screen, exactly as the nested backend does for
        // its host window. RANDR is how clients (and `xdpyinfo`) learn the screen extent.
        let outputs = vec![yserver_core::randr::RandrOutput {
            name: "harness-0".to_string(),
            output_id: 1,
            crtc_id: 2,
            mode_id: 3,
            connected: true,
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
            vrefresh: 60,
            timing: None,
            mm_width: 0,
            mm_height: 0,
            mode_ids: vec![3],
            num_preferred: 1,
        }];
        let modes = yserver_core::randr::RandrState::from_outputs(0, outputs.clone()).mode_table;
        (outputs, modes)
    }

    #[allow(unused_variables)]
    fn randr_providers(&mut self) -> Vec<yserver_core::randr::RandrProvider> {
        Vec::new()
    }

    #[allow(unused_variables)]
    fn register_subwindow( &mut self, origin: Option<OriginContext>, nested_id: yserver_protocol::x11::ResourceId, host_xid: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn register_top_level( &mut self, origin: Option<OriginContext>, nested_id: yserver_protocol::x11::ResourceId, host_xid: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_add_glyphs( &mut self, origin: Option<OriginContext>, host_gs: u32, body_tail: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_change_picture( &mut self, origin: Option<OriginContext>, host_pic: u32, body: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_composite( &mut self, origin: Option<OriginContext>, op: u8, host_src: u32, host_mask: u32, host_dst: u32, src_x: i16, src_y: i16, mask_x: i16, mask_y: i16, dst_x: i16, dst_y: i16, width: u16, height: u16, ) -> io::Result<Vec<yserver_protocol::x11::xfixes::RegionRect>> {
        Ok(Vec::new())
    }

    #[allow(unused_variables)]
    fn render_composite_glyphs( &mut self, origin: Option<OriginContext>, minor: u8, op: u8, host_src: u32, host_dst: u32, mask_fmt: u32, host_gs: u32, src_x: i16, src_y: i16, items: &[u8], x_off: i16, y_off: i16, ) -> io::Result<Vec<yserver_protocol::x11::xfixes::RegionRect>> {
        Ok(Vec::new())
    }

    #[allow(unused_variables)]
    fn render_create_cursor( &mut self, origin: Option<OriginContext>, host_src_pic: PictureHandle, x: u16, y: u16, ) -> io::Result<Option<CursorHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_create_glyphset( &mut self, origin: Option<OriginContext>, ynest_format: u32, ) -> io::Result<Option<GlyphSetHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_create_linear_gradient( &mut self, origin: Option<OriginContext>, body: &[u8], ) -> io::Result<Option<PictureHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_create_picture( &mut self, origin: Option<OriginContext>, host_drawable: AnyHandle, ynest_format: u32, value_mask: u32, values: &[u8], ) -> io::Result<Option<PictureHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_create_radial_gradient( &mut self, origin: Option<OriginContext>, body: &[u8], ) -> io::Result<Option<PictureHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_create_solid_fill( &mut self, origin: Option<OriginContext>, color: [u8; 8], ) -> io::Result<Option<PictureHandle>> {
        Ok(None)
    }

    #[allow(unused_variables)]
    fn render_fill_rectangles( &mut self, origin: Option<OriginContext>, host_dst: u32, op: u8, color: [u8; 8], rects: &[u8], x_off: i16, y_off: i16, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_format_for_ynest_id(&self, ynest_fmt: u32) -> Option<u32> {
        let _ = ynest_fmt;
        None
    }

    #[allow(unused_variables)]
    fn render_free_glyphs( &mut self, origin: Option<OriginContext>, host_gs: u32, glyph_ids: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_free_glyphset( &mut self, origin: Option<OriginContext>, host_gs: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_free_picture( &mut self, origin: Option<OriginContext>, host_pic: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_opcode(&self) -> Option<u8> {
        None
    }

    #[allow(unused_variables)]
    fn render_query_version(&mut self, origin: Option<OriginContext>) -> io::Result<(u32, u32)> {
        // RENDER 0.11: the core serves the version query; the drawing side follows in S2.
        Ok((0, 11))
    }

    #[allow(unused_variables)]
    fn render_set_picture_clip_rectangles( &mut self, origin: Option<OriginContext>, host_pic: u32, body: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_set_picture_filter( &mut self, origin: Option<OriginContext>, host_pic: u32, body: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_set_picture_transform( &mut self, origin: Option<OriginContext>, host_pic: u32, body: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn render_trapezoids( &mut self, origin: Option<OriginContext>, op: u8, host_src: u32, host_dst: u32, host_mask_format: u32, src_x: i16, src_y: i16, traps: &[u8], x_off: i16, y_off: i16, ) -> io::Result<Vec<yserver_protocol::x11::xfixes::RegionRect>> {
        Ok(Vec::new())
    }

    #[allow(unused_variables)]
    fn reparent_subwindow( &mut self, origin: Option<OriginContext>, host_xid: u32, host_parent: u32, x: i16, y: i16, ) -> io::Result<()> {
        if let Some(window) = self.windows.get_mut(&host_xid) {
            window.parent = host_parent;
            window.x = x;
            window.y = y;
        }
        self.present_all();
        Ok(())
    }

    #[allow(unused_variables)]
    fn root_visual_xid(&self) -> u32 {
        ROOT_VISUAL_XID
    }

    #[allow(unused_variables)]
    fn set_clip_pixmap( &mut self, origin: Option<OriginContext>, host_pixmap: u32, clip_x_origin: i16, clip_y_origin: i16, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_clip_rectangles( &mut self, origin: Option<OriginContext>, clip: Option<yserver_protocol::x11::ClipRectangles>, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_container_background_pixel( &mut self, origin: Option<OriginContext>, pixel: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_container_background_pixmap( &mut self, origin: Option<OriginContext>, host_pixmap_xid: u32, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_gc_fill_solid(&mut self, origin: Option<OriginContext>) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_gc_fill_tiled( &mut self, origin: Option<OriginContext>, host_pixmap: u32, tile_x_origin: i16, tile_y_origin: i16, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn set_shape_rectangles( &mut self, origin: Option<OriginContext>, host_xid: u32, kind: u8, rects: Option<&[yserver_protocol::x11::xfixes::RegionRect]>, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn unmap_subwindow(&mut self, origin: Option<OriginContext>, host_xid: u32) -> io::Result<()> {
        if let Some(window) = self.windows.get_mut(&host_xid) {
            window.mapped = false;
        }
        self.mapped_order.retain(|xid| *xid != host_xid);
        self.present_all();
        Ok(())
    }

    #[allow(unused_variables)]
    fn unregister_host_window(&mut self, host_xid: u32) {
        let _ = host_xid;
    }

    #[allow(unused_variables)]
    fn update_host_event_mask( &mut self, origin: Option<OriginContext>, host_xid: u32, mask: u32, enabled: bool, ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn warp_pointer( &mut self, origin: Option<OriginContext>, dst_host_xid: u32, dst_x: i16, dst_y: i16, ) -> io::Result<()> {
        let _ = origin;
        // `WarpPointer` to a window: move the pointer to that window's coordinates. The core also
        // calls `warp_pointer_root` with the absolute position, which is what the tracking uses.
        let (wx, wy) = self.to_screen(dst_host_xid, dst_x, dst_y);
        log::debug!("warp_pointer: to ({wx},{wy})");
        self.track_pointer(wx, wy);
        Ok(())
    }

    fn warp_pointer_root(&mut self, state: &mut yserver_core::server::ServerState, x: i32, y: i32) {
        // Where the pointer is, for everyone who asks afterwards: `XQueryPointer`, the window under
        // it, and the coordinates a later button event reports. `WarpPointer` (which is what
        // `xdotool mousemove` sends) reaches us through here — and without it `getmouselocation`
        // answered 0,0 forever.
        let _ = state;
        log::debug!("warp_pointer_root: to ({x},{y})");
        self.track_pointer(
            x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
        );
    }

    #[allow(unused_variables)]
    fn window_id(&self) -> u32 {
        ROOT_HOST_XID
    }

    #[allow(unused_variables)]
    fn xfixes_change_cursor_by_name( &mut self, origin: Option<OriginContext>, host_cursor_xid: u32, name_bytes: &[u8], ) -> io::Result<()> {
        Ok(())
    }

    #[allow(unused_variables)]
    fn xid_map(&self) -> &HostXidMap {
        &self.xid_map
    }

    #[allow(unused_variables)]
    fn xkb_info(&self) -> Option<(u8, u8, u8)> {
        // (major, first event, first error). The event base is ours to choose — clients read it from
        // the extension query — and 97 is the first free block of twelve (Shape 64, MIT-SHM 65, XI2
        // 66..82, SYNC 83, XFIXES 87, RANDR 89, DAMAGE 91, MIT-SCREEN-SAVER 92, GLX 95). The error
        // base sits above the ones already taken (GLX 169..181, XF86VidMode 182).
        self.xkb.as_ref().map(|_| (XKB_MAJOR_OPCODE, XKB_FIRST_EVENT, XKB_FIRST_ERROR))
    }

    fn set_locked_group(&mut self, group: u8) {
        // The locked keyboard group (what `XkbLatchLockState` changes). The core fans out the
        // `XkbStateNotify` that tells subscribers; this is the state it reads back.
        if let Some(xkb) = self.xkb.as_mut() {
            xkb.locked_group = group;
        }
    }

    fn current_xkb_mods(&self) -> (u8, u8, u8, u8) {
        // (see below)
        // `(effective, base, latched, locked)` — the four masks an `XkbStateNotify` carries, taken
        // from the live xkbcommon state rather than tracked by hand.
        use xkbcommon::xkb::{STATE_MODS_EFFECTIVE, STATE_MODS_LATCHED, STATE_MODS_LOCKED};
        let Some(xkb) = self.xkb.as_ref() else { return (0, 0, 0, 0) };
        let mask = |component: u32| xkb.state.serialize_mods(component) as u8;
        let effective = mask(STATE_MODS_EFFECTIVE);
        let latched = mask(STATE_MODS_LATCHED);
        let locked = mask(STATE_MODS_LOCKED);
        // The "base" mask is what would be depressed with nothing latched or locked.
        let base = effective & !latched & !locked;
        (effective, base, latched, locked)
    }

    #[allow(unused_variables)]
    fn xkb_opcode(&self) -> Option<u8> {
        // The core's extension table puts XKEYBOARD at 136; advertising it is what makes clients
        // that require XKB (xdotool, GTK's keymap queries) able to talk to us at all.
        self.xkb.as_ref().map(|_| XKB_MAJOR_OPCODE)
    }

    #[allow(unused_variables)]
    fn xkb_proxy( &mut self, origin: Option<OriginContext>, minor: u8, body: &[u8], intern_atom: &mut dyn FnMut(&str) -> u32, ) -> io::Result<Option<Vec<u8>>> {
        // XKB is a proxy: the core forwards the request and writes back whatever we return. The
        // replies come from the compiled keymap (`xserver/xkb.rs`), which is what a client needs to
        // know the layout — and their absence is why `xdotool` crashed the moment it asked.
        let _ = origin;
        let Some(xkb) = self.xkb.as_ref() else { return Ok(None) };
        let reply = match minor {
            0 => Some(crate::xserver::xkb::reply_use_extension()),
            4 => Some(crate::xserver::xkb::reply_get_state(&xkb.state, xkb.locked_group)),
            6 => Some(crate::xserver::xkb::reply_get_controls(&xkb.keymap)),
            8 => Some(crate::xserver::xkb::reply_get_map_for_request(&xkb.keymap, body)),
            10 => Some(crate::xserver::xkb::reply_get_compat_map()),
            13 => Some(crate::xserver::xkb::reply_get_indicator_map(&xkb.keymap)),
            15 => Some(crate::xserver::xkb::reply_get_named_indicator(&xkb.keymap, &xkb.state, body, intern_atom)),
            17 => Some(crate::xserver::xkb::reply_get_names(&xkb.keymap, &xkb.rmlvo, intern_atom)),
            21 => Some(crate::xserver::xkb::reply_per_client_flags(body)),
            24 => Some(crate::xserver::xkb::reply_get_device_info()),
            12 | 19 | 22 | 23 | 101 => Some(crate::xserver::xkb::reply_minimal(minor)),
            // Void requests: SelectEvents (1, the core tracks it), Bell (3), LatchLockState (5, the
            // core handles the group switch), SetControls (7), SetMap (9), SetCompatMap (11),
            // SetIndicatorMap (14), SetNames (16), SetGeometry (18), SetDebuggingFlags (20),
            // SetDeviceInfo (25), and anything newer than this protocol.
            _ => None,
        };
        Ok(reply)
    }

    fn clear_area(
        &mut self,
        origin: Option<OriginContext>,
        host_xid: u32,
        background_pixel: u32,
        background_pixmap_host_xid: Option<u32>,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        tile_origin: (i32, i32),
    ) -> io::Result<()> {
        let _ = (origin, background_pixmap_host_xid, tile_origin);
        // A tiled (pixmap) background is not supported yet; the solid colour is what `xsetroot
        // -solid` and every window background in practice use. Painting the solid colour is the
        // honest approximation, and the tile case is logged once by the core's own debug tracing.
        //
        // The pixel the core passes *is* the window's background, and the compositor repaints from
        // that field: recording it here is what makes `xsetroot -solid` survive the next window move
        // (the root has no `ChangeWindowAttributes` path of its own).
        if let Some(window) = self.windows.get_mut(&host_xid) {
            window.background = background_pixel;
        }
        self.fill_at(host_xid, x, y, width, height, background_pixel);
        Ok(())
    }

    fn paint_window_background_rect(
        &mut self,
        _origin: Option<OriginContext>,
        host_xid: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        let background = self.windows.get(&host_xid).map(|window| window.background).unwrap_or(0);
        self.fill_at(host_xid, x, y, width, height, background);
        Ok(())
    }
}

/// The X11 button number for a Linux input button code (what a device producer sends).
fn x_button_number(code: u16) -> Option<u8> {
    Some(match code {
        0x110 => 1, // BTN_LEFT
        0x112 => 2, // BTN_MIDDLE
        0x111 => 3, // BTN_RIGHT
        0x113 => 8, // BTN_SIDE
        0x114 => 9, // BTN_EXTRA
        0x180 => 4, // scroll up
        0x181 => 5, // scroll down
        0x182 => 6, // scroll left
        0x183 => 7, // scroll right
        _ => return None,
    })
}

/// The button's bit in an event's `state` field (`Button1Mask` = 0x100).
fn x_button_mask(detail: u8) -> u16 {
    match detail {
        1..=5 => 0x100u16 << (detail - 1),
        8 => 0x0080,
        9 => 0x0100,
        _ => 0,
    }
}

/// The screen-space box of an `(x, y, width, height)` record, clipped at the top-left.
fn rectangle_clip((x, y, width, height): (i16, i16, u16, u16)) -> crate::frame::Rect {
    crate::frame::Rect::new(x.max(0) as u16, y.max(0) as u16, width, height)
}

/// The origin a text request names: bytes 8..12 of the body (`x`, `y`), where `y` is the baseline.
fn request_origin(body: &[u8]) -> (i16, i16) {
    let x = body.get(8..10).map_or(0, |pair| i16::from_le_bytes([pair[0], pair[1]]));
    let y = body.get(10..12).map_or(0, |pair| i16::from_le_bytes([pair[0], pair[1]]));
    (x, y)
}

/// The font ascent of an open font (0 when it has gone away).
fn font_ascent_of(fonts: &HashMap<u32, Font>, xid: u32) -> i16 {
    fonts.get(&xid).map_or(0, |font| font.metrics.font_ascent)
}

/// Compose a run of characters into the box `ImageText` would paint: the total advance wide, one
/// ascent plus one descent tall, with each glyph's ink stamped in the foreground.
///
/// `None` when the run has no font or nothing to draw.
fn text_box(font: &mut Font, chars: &[u16], foreground: u32, background: Option<u32>) -> Option<Canvas> {
    let ascent = font.metrics.font_ascent.max(0);
    let descent = font.metrics.font_descent.max(0);
    let mut advance = 0i32;
    for ch in chars {
        advance += i32::from(font.glyph(*ch).map_or(0, |glyph| glyph.advance));
    }
    let width = advance.max(1);
    let height = i32::from(ascent) + i32::from(descent);
    if height <= 0 {
        return None;
    }
    let mut canvas = Canvas::new(width as u16, height as u16, SCREEN_DEPTH);
    if let Some(background) = background {
        canvas.fill(0, 0, canvas.width, canvas.height, background);
    }
    let mut pen = 0i32;
    for ch in chars {
        let Some(glyph) = font.glyph(*ch) else { continue };
        stamp_glyph(&mut canvas, glyph, pen, i32::from(ascent), foreground);
        pen += i32::from(glyph.advance);
    }
    Some(canvas)
}

/// Paint one monochrome glyph into a box: the ink is `foreground`, everything else is left alone
/// (the box's background was already filled).
///
/// Freetype's mono bitmaps are most-significant-bit first within each row byte.
fn stamp_glyph(canvas: &mut Canvas, glyph: &Glyph, pen_x: i32, baseline: i32, foreground: u32) {
    if glyph.width == 0 || glyph.height == 0 {
        return;
    }
    let row_bytes = usize::from(glyph.width.div_ceil(8));
    let origin_x = pen_x + i32::from(glyph.left);
    let origin_y = baseline - i32::from(glyph.top);
    for row in 0..glyph.height {
        for column in 0..glyph.width {
            let byte = glyph.rows[usize::from(row) * row_bytes + usize::from(column) / 8];
            if (byte >> (7 - (column % 8))) & 1 == 0 {
                continue;
            }
            let (x, y) = (origin_x + i32::from(column), origin_y + i32::from(row));
            if x < 0 || y < 0 {
                continue;
            }
            canvas.set(x as u16, y as u16, foreground);
        }
    }
}

/// A `GetImage` reply (X11 §GetImage): 32-byte header then the pixels. The core rewrites the
/// sequence number, the visual and the length; the depth and the data are ours.
fn get_image_reply(depth: u8, data: &[u8]) -> Vec<u8> {
    let mut reply = vec![0u8; 32];
    reply[0] = 1;
    reply[1] = depth;
    reply[4..8].copy_from_slice(&u32::try_from(data.len() / 4).unwrap_or(u32::MAX).to_le_bytes());
    reply[8..12].copy_from_slice(&ROOT_VISUAL_XID.to_le_bytes());
    reply.extend_from_slice(data);
    reply
}

/// Turn a wire bitmap (rows padded to 32 bits) into 0/1 pixels in a canvas.
fn put_plane_bits(canvas: &mut Canvas, bits: &[u8], width: u16, height: u16) {
    let row_bytes = usize::from(width).div_ceil(32) * 4;
    for row in 0..height {
        for column in 0..usize::from(width) {
            let at = usize::from(row) * row_bytes + column / 8;
            let on = bits.get(at).map(|byte| (byte >> (column % 8)) & 1).unwrap_or(0);
            canvas.set(column as u16, row, u32::from(on));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A backend drawing into a screen the test can read back.
    fn backend_with_screen(width: u16, height: u16) -> (FramebufferBackend, SharedScreen) {
        let screen: SharedScreen = Arc::new(Mutex::new(Screen::new(width, height)));
        let backend = FramebufferBackend::new(width, height, Arc::clone(&screen));
        (backend, screen)
    }

    fn screen_pixel(screen: &SharedScreen, x: u16, y: u16) -> u32 {
        screen.lock().expect("screen").pixel(x, y)
    }

    /// The shape cairo draws with: render into a pixmap, `PutImage` it, `CopyArea` it onto the
    /// window.
    ///
    /// Regression: with no pixmap storage every one of those calls was answered and dropped, and a
    /// GTK application's screen stayed black (611 `PutImage`, 115 `CopyArea`, 0 lit pixels), while
    /// `xsetroot` — which draws straight onto the root — worked. That contrast is what hid it.
    #[test]
    fn a_pixmap_copied_onto_a_window_reaches_the_screen() {
        let (mut backend, screen) = backend_with_screen(64, 48);

        // A window at (10, 5), mapped, and a pixmap the size of its content.
        let window = backend
            .create_subwindow(None, WindowHandle::from_raw_panicking(ROOT_HOST_XID), 10, 5, 20, 20, 0, HostSubwindowVisual::CopyFromParent, None, None)
            .expect("a window");
        backend.map_subwindow(None, window.as_raw()).expect("mapped");

        let pixmap = backend.create_pixmap(None, 24, 4, 4).expect("a pixmap");
        let red = 0x00ff_0000u32.to_le_bytes();
        let mut image = Vec::new();
        for _ in 0..16 {
            image.extend_from_slice(&red);
        }
        backend
            .put_image(None, pixmap.as_raw(), 24, 4, 4, 0, 0, &image)
            .expect("PutImage into the pixmap");
        backend
            .copy_area(None, pixmap.as_raw(), window.as_raw(), 0, 0, 2, 3, 4, 4)
            .expect("CopyArea onto the window");

        assert_eq!(screen_pixel(&screen, 12, 8), 0x00ff_0000, "the copy landed at the window's position");
        assert_eq!(screen_pixel(&screen, 15, 11), 0x00ff_0000);
        assert_eq!(screen_pixel(&screen, 11, 8), 0, "and only there");

        // The window can be read back, which is what a client asking `GetImage` sees.
        let reply = backend
            .get_image(None, window.as_raw(), 2, 2, 3, 2, 2, !0)
            .expect("GetImage")
            .expect("a reply");
        assert_eq!(reply[0], 1, "a reply, not an error");
        assert_eq!(reply[1], 24, "the screen's depth");
        assert_eq!(u32::from_le_bytes([reply[32], reply[33], reply[34], reply[35]]), 0x00ff_0000);

        // …and so can the pixmap.
        let pixmap_reply = backend
            .get_image(None, pixmap.as_raw(), 2, 0, 0, 1, 1, !0)
            .expect("GetImage")
            .expect("a reply");
        assert_eq!(pixmap_reply[1], 24);
        assert_eq!(u32::from_le_bytes([pixmap_reply[32], pixmap_reply[33], pixmap_reply[34], pixmap_reply[35]]), 0x00ff_0000);

        // Freeing it takes the storage with it (and a later draw into it is a no-op, not a panic).
        backend.free_pixmap(None, pixmap.as_raw()).expect("freed");
        assert!(!backend.is_pixmap(pixmap.as_raw()));
        backend.fill_rectangle(None, pixmap.as_raw(), 0x00ff_ffff, 0, 0, 4, 4).expect("a fill on a freed pixmap");
    }

    #[test]
    fn a_copy_stays_inside_the_window_it_is_drawn_into() {
        // A window is drawn onto the screen in place, so a fill or a copy that reaches past its own
        // edge must not paint the parent — that is what `xsetroot`'s clear and a client's oversize
        // put would otherwise do.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let window = backend
            .create_subwindow(None, WindowHandle::from_raw_panicking(ROOT_HOST_XID), 10, 10, 8, 8, 0, HostSubwindowVisual::CopyFromParent, None, None)
            .expect("a window");
        backend.map_subwindow(None, window.as_raw()).expect("mapped");
        backend
            .fill_rectangle(None, window.as_raw(), 0x0000_00ff, -4, -4, 100, 100)
            .expect("an oversize fill");
        assert_eq!(screen_pixel(&screen, 10, 10), 0x0000_00ff);
        assert_eq!(screen_pixel(&screen, 17, 17), 0x0000_00ff);
        assert_eq!(screen_pixel(&screen, 9, 10), 0, "left of the window");
        assert_eq!(screen_pixel(&screen, 18, 10), 0, "right of the window");
        assert_eq!(screen_pixel(&screen, 10, 18), 0, "below the window");
    }

    #[test]
    fn the_modifier_mapping_has_exactly_the_bytes_the_reply_asserts() {
        // Regression: this answered `(0, [0; 8])`, and the core's reply writer panics unless the
        // payload is `8 * keycodes_per_modifier` — the first client to ask (`xterm`, at startup)
        // killed the session's screen. The core is behind a `catch_unwind` now, but the reply still
        // has to be well formed.
        let (mut backend, _screen) = backend_with_screen(8, 8);
        let (per_modifier, keys) = backend.get_modifier_mapping(None).expect("mapping");
        assert_eq!(keys.len(), 8 * usize::from(per_modifier), "the payload matches the count");
        assert!(per_modifier > 0, "and there is at least one keycode per modifier");
        // Eight groups of two: Shift, Lock, Control, Mod1 (Alt), Mod2 (NumLock), Mod3, Mod4, Mod5.
        assert_eq!((keys[0], keys[1]), (50, 62), "Shift_L, Shift_R first");
        assert_eq!((keys[2], keys[3]), (66, 0), "then Caps_Lock");
        assert_eq!((keys[4], keys[5]), (37, 105), "then Control_L, Control_R");
        assert_eq!((keys[6], keys[7]), (64, 108), "then Alt_L, Alt_R");
        assert_eq!((keys[12], keys[13]), (133, 134), "and Mod4 is Super_L, Super_R");
    }

    #[test]
    fn moving_a_window_keeps_what_was_drawn_in_it() {
        // Regression, from the live screen: windows used to be drawn straight onto the screen, so a
        // move left the old pixels behind and the new position empty — dragging gnome-calculator
        // blanked its interface. A window has a backing store now, and the compositor repaints both
        // the place it left and the place it arrived at.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let window = backend
            .create_subwindow(None, WindowHandle::from_raw_panicking(ROOT_HOST_XID), 4, 4, 10, 10, 0, HostSubwindowVisual::CopyFromParent, None, None)
            .expect("a window");
        backend.map_subwindow(None, window.as_raw()).expect("mapped");
        backend.fill_rectangle(None, window.as_raw(), 0x0000_ff00, 0, 0, 10, 10).expect("drawn");
        assert_eq!(screen_pixel(&screen, 5, 5), 0x0000_ff00);

        let moved = HostSubwindowConfig { x: Some(40), y: Some(30), ..HostSubwindowConfig::default() };
        backend.configure_subwindow(None, window.as_raw(), moved).expect("moved");
        assert_eq!(screen_pixel(&screen, 41, 31), 0x0000_ff00, "the content moved with the window");
        assert_eq!(screen_pixel(&screen, 5, 5), 0, "and the place it left is repainted");
        assert_eq!(screen_pixel(&screen, 10, 10), 0, "with nothing of it left behind");

        // The same for unmapping: what was under the window comes back.
        backend.unmap_subwindow(None, window.as_raw()).expect("unmapped");
        assert_eq!(screen_pixel(&screen, 41, 31), 0, "an unmapped window is gone");
    }

    /// A window of the given size at the given place, mapped, filled with `colour`.
    fn mapped_window(
        backend: &mut FramebufferBackend,
        parent: u32,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
        colour: u32,
    ) -> u32 {
        let window = backend
            .create_subwindow(
                None,
                WindowHandle::from_raw_panicking(parent),
                x,
                y,
                width,
                height,
                0,
                HostSubwindowVisual::CopyFromParent,
                None,
                None,
            )
            .expect("a window");
        backend.map_subwindow(None, window.as_raw()).expect("mapped");
        backend
            .fill_rectangle(None, window.as_raw(), colour, 0, 0, width, height)
            .expect("drawn");
        window.as_raw()
    }

    #[test]
    fn a_child_of_an_unmapped_window_is_not_on_the_screen() {
        // Regression, from the live screen: a toolbar hidden by unmapping it left its children
        // painted, so an interface the program believed it had hidden stayed visible — a region
        // flickering between two pictures as the program and the compositor took turns drawing it.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let frame = mapped_window(&mut backend, ROOT_HOST_XID, 4, 4, 30, 30, 0x0000_00ff);
        mapped_window(&mut backend, frame, 2, 2, 20, 20, 0x0000_ff00);
        assert_eq!(screen_pixel(&screen, 10, 10), 0x0000_ff00, "the child is inside the frame");

        backend.unmap_subwindow(None, frame).expect("unmapped");
        assert_eq!(screen_pixel(&screen, 10, 10), 0, "and goes with the window it is inside");

        backend.map_subwindow(None, frame).expect("mapped again");
        assert_eq!(screen_pixel(&screen, 10, 10), 0x0000_ff00, "and comes back with it");
    }

    #[test]
    fn a_child_drawing_outside_its_parent_is_clipped_to_it() {
        // X clips a child to its parent: a window cannot draw outside the window it is inside. From
        // the live screen this showed as small regions flickering, because the compositor drew
        // pixels the client had not asked for and the client then painted over them.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let parent = mapped_window(&mut backend, ROOT_HOST_XID, 20, 20, 10, 10, 0x0000_00ff);
        // A child that sticks out of the parent's right and bottom edges.
        mapped_window(&mut backend, parent, 5, 5, 30, 30, 0x0000_ff00);

        // The parent covers [20,30) and the child starts at (25, 25) inside it, so the part of the
        // child that may show is [25, 30) — and no more.
        assert_eq!(screen_pixel(&screen, 22, 22), 0x0000_00ff, "the parent, where the child is not");
        assert_eq!(screen_pixel(&screen, 26, 26), 0x0000_ff00, "the child, inside the parent");
        assert_eq!(screen_pixel(&screen, 29, 29), 0x0000_ff00, "right up to the parent's edge");
        assert_eq!(screen_pixel(&screen, 31, 31), 0, "past the parent's edge, nothing of it");
        assert_eq!(screen_pixel(&screen, 40, 40), 0, "however far it reaches");

        let original = screen.lock().expect("screen").canvas_signature();
        backend.present_all();
        assert_eq!(
            screen.lock().expect("screen").canvas_signature(),
            original,
            "and compositing again draws the same picture, not a second version of it"
        );
    }

    #[test]
    fn a_child_is_not_painted_over_the_window_above_its_parent() {
        // Stacking counts for children too: the child of a window belongs under whatever is above
        // that window. Painting every mapped window as a top-level did the opposite — the child was
        // painted last, over the window that should cover it.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let below = mapped_window(&mut backend, ROOT_HOST_XID, 10, 10, 40, 40, 0x0000_00ff);
        mapped_window(&mut backend, below, 0, 0, 40, 40, 0x0000_ff00);
        // Mapped after both, so it is above them both.
        mapped_window(&mut backend, ROOT_HOST_XID, 10, 10, 40, 40, 0x00ff_0000);

        assert_eq!(screen_pixel(&screen, 30, 30), 0x00ff_0000, "the window above stays above");
        assert_eq!(screen_pixel(&screen, 12, 12), 0x00ff_0000, "all over it");
    }

    /// A GC state whose only interesting part is a clip of one rectangle.
    fn state_with_clip(origin: (i16, i16), x: i16, y: i16, width: u16, height: u16) -> DrawState {
        let mut rectangles = Vec::new();
        rectangles.extend_from_slice(&x.to_le_bytes());
        rectangles.extend_from_slice(&y.to_le_bytes());
        rectangles.extend_from_slice(&width.to_le_bytes());
        rectangles.extend_from_slice(&height.to_le_bytes());
        DrawState {
            clip: ClipState::Rectangles {
                origin,
                rects: yserver_protocol::x11::ClipRectangles {
                    ordering: 0,
                    x_origin: 0,
                    y_origin: 0,
                    rectangles,
                },
            },
            ..DrawState::default()
        }
    }

    #[test]
    fn a_gc_clip_confines_a_fill_to_its_rectangle() {
        // Regression, from the live screen: clips were dropped, so a client that asked for a part
        // of a picture to change got the whole primitive — a video player's frame update and a
        // toolkit's widget both draw outside the rectangle they clipped to, and the next frame
        // paints over the extra pixels, which is a small region alternating between two pictures.
        let (mut backend, screen) = backend_with_screen(64, 48);
        let window = backend
            .create_subwindow(None, WindowHandle::from_raw_panicking(ROOT_HOST_XID), 0, 0, 32, 32, 0, HostSubwindowVisual::CopyFromParent, None, None)
            .expect("a window");
        backend.map_subwindow(None, window.as_raw()).expect("mapped");

        backend
            .apply_draw_state(None, &state_with_clip((0, 0), 10, 10, 4, 4))
            .expect("the GC state");
        backend
            .fill_rectangle(None, window.as_raw(), 0x0000_ff00, 0, 0, 20, 20)
            .expect("filled");

        assert_eq!(screen_pixel(&screen, 10, 10), 0x0000_ff00, "inside the clip");
        assert_eq!(screen_pixel(&screen, 13, 13), 0x0000_ff00, "to its far corner");
        assert_eq!(screen_pixel(&screen, 9, 9), 0, "and not one pixel outside it");
        assert_eq!(screen_pixel(&screen, 14, 14), 0);
        assert_eq!(screen_pixel(&screen, 0, 0), 0);

        // The clip's origin moves it, as X says it does.
        backend
            .apply_draw_state(None, &state_with_clip((5, 5), 10, 10, 4, 4))
            .expect("a clip with an origin");
        backend
            .fill_rectangle(None, window.as_raw(), 0x0000_00ff, 0, 0, 32, 32)
            .expect("filled");
        assert_eq!(screen_pixel(&screen, 15, 15), 0x0000_00ff, "origin plus rectangle");
        assert_eq!(screen_pixel(&screen, 10, 10), 0x0000_ff00, "the first clip's pixel stays");

        // Clearing the clip is what lets a later op draw where it asks.
        backend.clear_clip_rectangles(None).expect("cleared");
        backend
            .fill_rectangle(None, window.as_raw(), 0x00ff_0000, 0, 0, 32, 32)
            .expect("filled");
        assert_eq!(screen_pixel(&screen, 0, 0), 0x00ff_0000, "unclipped again");
        assert_eq!(screen_pixel(&screen, 31, 31), 0x00ff_0000);
    }

    #[test]
    fn a_get_image_reply_carries_the_image_and_its_depth() {
        let (mut backend, _screen) = backend_with_screen(8, 8);
        backend.fill_rectangle(None, ROOT_HOST_XID, 0x0012_3456, 1, 2, 3, 4).expect("fill");
        let reply = backend
            .get_image(None, ROOT_HOST_XID, 2, 1, 2, 3, 4, !0)
            .expect("GetImage")
            .expect("a reply");
        assert_eq!(reply.len(), 32 + 3 * 4 * 4, "header and pixels");
        assert_eq!(u32::from_le_bytes([reply[32], reply[33], reply[34], reply[35]]), 0x0012_3456);
    }


    #[test]
    fn a_list_fonts_reply_is_well_formed_even_with_no_names() {
        // Regression: this used to return an empty buffer, and the core's `handle_list_fonts`
        // indexes bytes 8..10 of whatever the backend returns — an empty reply panicked the whole
        // core loop and killed the session's screen the first time a client (xclock, xterm) asked
        // for fonts.
        let reply = list_fonts_reply(&[]);
        assert_eq!(reply.len(), 32, "the header alone is 32 bytes");
        assert_eq!(reply[0], 1, "reply type");
        assert_eq!(u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]), 0);
        assert_eq!(u16::from_le_bytes([reply[8], reply[9]]), 0, "no names");
    }

    #[test]
    fn a_list_fonts_reply_carries_names_and_is_word_aligned() {
        let reply = list_fonts_reply(&["fixed", "9x15"]);
        assert_eq!(u16::from_le_bytes([reply[8], reply[9]]), 2);
        assert_eq!(reply.len() % 4, 0);
        let data = &reply[32..];
        assert_eq!(data[0], 5);
        assert_eq!(&data[1..6], b"fixed");
        assert_eq!(data[6], 4);
        assert_eq!(&data[7..11], b"9x15");
        assert_eq!(u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]), 3);
        assert_eq!(&data[11..], &[0], "padded to a word (11 → 12 bytes)");
    }
}
