//! X11 backend: core GetImage on the root window, RandR for monitors,
//! a pointer grab + live outline for interactive picking.
use crate::{Colors, Image, Mode, Result};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: i16,
    y: i16,
    w: u16,
    h: u16,
}

pub fn capture(mode: Mode, colors: &Colors) -> Result<Image> {
    let (conn, screen_num) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let full = Rect { x: 0, y: 0, w: screen.width_in_pixels, h: screen.height_in_pixels };

    let rect = match mode {
        Mode::Desktop => full,
        Mode::Monitor | Mode::Selection => {
            let monitors = match mode {
                Mode::Monitor => Some(monitors(&conn, root)?),
                _ => None,
            };
            select_area(&conn, screen_num, screen, colors, monitors.as_deref())?
        }
        Mode::Window => pick_window(&conn, screen_num, screen, colors)?,
    };
    if !matches!(mode, Mode::Desktop) {
        // The overlay is gone now; let a compositor repaint before reading the screen.
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    grab(&conn, root, clip(rect, full).ok_or("selection is off-screen")?)
}

fn grab(conn: &RustConnection, root: Window, r: Rect) -> Result<Image> {
    Ok(Image::from_bgrx(r.w as u32, r.h as u32, r.w as usize * 4, &grab_raw(conn, root, r)?))
}

/// Root pixels in the server's 32bpp ZPixmap layout (BGRX), stride = w * 4.
fn grab_raw(conn: &RustConnection, root: Window, r: Rect) -> Result<Vec<u8>> {
    // shortcut: core GetImage copies the pixels through the socket (~0.1 GB for 11520x2160);
    // switch to MIT-SHM if capture latency matters.
    let reply = conn.get_image(ImageFormat::Z_PIXMAP, root, r.x, r.y, r.w, r.h, !0)?.reply()?;
    if reply.depth != 24 && reply.depth != 32 {
        return Err(format!("unsupported root depth {}", reply.depth).into());
    }
    Ok(reply.data)
}

fn monitors(conn: &RustConnection, root: Window) -> Result<Vec<Rect>> {
    let mons = conn.randr_get_monitors(root, true)?.reply()?.monitors;
    Ok(mons.iter().map(|m| Rect { x: m.x, y: m.y, w: m.width, h: m.height }).collect())
}

/// Window geometry in root coordinates. `w` is the top-level child of root (the WM frame),
/// which is what maim -i captures too.
fn window_rect(conn: &RustConnection, root: Window, w: Window) -> Result<Rect> {
    let g = conn.get_geometry(w)?.reply()?;
    let t = conn.translate_coordinates(w, root, 0, 0)?.reply()?;
    let b = g.border_width;
    Ok(Rect { x: t.dst_x - b as i16, y: t.dst_y - b as i16, w: g.width + 2 * b, h: g.height + 2 * b })
}

/// Four thin override-redirect windows forming a rectangle outline, and one window shading
/// everything outside the selection. Real windows instead of drawing on the root, so both show up
/// under a compositor (picom) too.
struct Frame {
    sides: [Window; 4],
    shade: Option<Window>,
    full: Rect,
    shown: Option<Rect>,
    shaded: bool,
}

const FRAME_PX: u16 = 3;

impl Frame {
    fn new(conn: &RustConnection, screen_num: usize, screen: &Screen, full: Rect, colors: &Colors) -> Result<Frame> {
        // TrueColor pixel values (the 24/32-bit root visual omnishot already requires).
        let pixel = u32::from_be_bytes([0, colors.border[0], colors.border[1], colors.border[2]]);
        let aux = CreateWindowAux::new().background_pixel(pixel).override_redirect(1);
        let mut sides = [0; 4];
        for side in &mut sides {
            *side = conn.generate_id()?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, *side, screen.root, 0, 0, 1, 1, 0,
                WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &aux,
            )?;
        }
        // shortcut: without a compositor the shade is dropped, since only it can blend the alpha
        // and a frozen screen is not an option; upgrade: dither it through a shaped window.
        let shade = if composited(conn, screen_num)? {
            let [r, g, b, a] = colors.dim;
            let win = conn.generate_id()?;
            let shade_aux = CreateWindowAux::new().background_pixel(u32::from_be_bytes([0, r, g, b])).override_redirect(1);
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, win, screen.root, full.x, full.y, full.w, full.h, 0,
                WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &shade_aux,
            )?;
            // EWMH opacity: picom and friends multiply the window's alpha by it.
            let opacity = conn.intern_atom(false, b"_NET_WM_WINDOW_OPACITY")?.reply()?.atom;
            conn.change_property32(PropMode::REPLACE, win, opacity, AtomEnum::CARDINAL, &[a as u32 * 0x0101_0101])?;
            Some(win)
        } else {
            None
        };
        Ok(Frame { sides, shade, full, shown: None, shaded: false })
    }

    /// Outline `r` and shade the rest of the screen, leaving the selection live. Maps both on first
    /// use; the shade goes first, so the outline ends up above it.
    fn select(&mut self, conn: &RustConnection, r: Rect) -> Result<()> {
        if self.shown == Some(r) {
            return Ok(());
        }
        if let Some(shade) = self.shade {
            // The shade is a full-screen window; its shape is the screen minus the selection.
            let bands: Vec<Rectangle> = subtract(self.full, r)
                .iter()
                .map(|b| Rectangle { x: b.x, y: b.y, width: b.w, height: b.h })
                .collect();
            conn.shape_rectangles(shape::SO::SET, shape::SK::BOUNDING, ClipOrdering::UNSORTED, shade, 0, 0, &bands)?;
            if !self.shaded {
                self.shaded = true;
                conn.map_window(shade)?;
            }
        }
        self.show(conn, r)
    }

    /// Outline drawn just inside `r`, so it stays visible for fullscreen windows and screen edges.
    fn show(&mut self, conn: &RustConnection, r: Rect) -> Result<()> {
        if self.shown == Some(r) {
            return Ok(());
        }
        for (side, (x, y, w, h)) in self.sides.iter().zip(outline(r, FRAME_PX)) {
            let aux = ConfigureWindowAux::new()
                .x(x as i32).y(y as i32).width(w as u32).height(h as u32)
                .stack_mode(StackMode::ABOVE);
            conn.configure_window(*side, &aux)?;
            if self.shown.is_none() {
                conn.map_window(*side)?;
            }
        }
        self.shown = Some(r);
        Ok(())
    }

    fn hide(&mut self, conn: &RustConnection) -> Result<()> {
        if self.shown.take().is_some() {
            for side in self.sides {
                conn.unmap_window(side)?;
            }
        }
        if std::mem::take(&mut self.shaded) {
            if let Some(shade) = self.shade {
                conn.unmap_window(shade)?;
            }
        }
        Ok(())
    }

    fn is_part(&self, w: Window) -> bool {
        self.sides.contains(&w) || self.shade == Some(w)
    }

    fn destroy(self, conn: &RustConnection) -> Result<()> {
        for side in self.sides {
            conn.destroy_window(side)?;
        }
        if let Some(shade) = self.shade {
            conn.destroy_window(shade)?;
        }
        Ok(())
    }
}

/// A compositing manager (picom, xcompmgr, ...) owns `_NET_WM_CM_S<n>` while it runs.
fn composited(conn: &RustConnection, screen_num: usize) -> Result<bool> {
    let atom = conn.intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes())?.reply()?.atom;
    Ok(conn.get_selection_owner(atom)?.reply()?.owner != x11rb::NONE)
}

/// Top, bottom, left, right bars of thickness `t` inside `r`, as (x, y, w, h); never zero-sized.
fn outline(r: Rect, t: u16) -> [(i16, i16, u16, u16); 4] {
    let t = t.min(r.w / 2).min(r.h / 2).max(1);
    let (w, h) = (r.w.max(1), r.h.max(1));
    let side_h = h.saturating_sub(2 * t).max(1);
    [
        (r.x, r.y, w, t),
        (r.x, r.y + h as i16 - t as i16, w, t),
        (r.x, r.y + t as i16, t, side_h),
        (r.x + w as i16 - t as i16, r.y + t as i16, t, side_h),
    ]
}

/// Crosshair cursor + pointer and keyboard grab, released on drop.
struct Grab<'a> {
    conn: &'a RustConnection,
    font: Font,
    cursor: Cursor,
}

impl<'a> Grab<'a> {
    fn new(conn: &'a RustConnection, root: Window) -> Result<Grab<'a>> {
        let font = conn.generate_id()?;
        conn.open_font(font, b"cursor")?;
        let cursor = conn.generate_id()?;
        // 34 = XC_crosshair in the standard cursor font
        conn.create_glyph_cursor(cursor, font, font, 34, 35, 0, 0, 0, 0xffff, 0xffff, 0xffff)?;
        let g = Grab { conn, font, cursor };
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        // Launched from a WM key/mouse binding, the trigger may still be held (and grabbed by the WM)
        // for a moment: retry for up to a second, like slop does.
        let mut pointer = false;
        let mut keyboard = false;
        for _ in 0..100 {
            pointer = pointer
                || conn
                    .grab_pointer(false, root, mask, GrabMode::ASYNC, GrabMode::ASYNC, x11rb::NONE, cursor, x11rb::CURRENT_TIME)?
                    .reply()?
                    .status
                    == GrabStatus::SUCCESS;
            keyboard = keyboard
                || conn.grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?.reply()?.status
                    == GrabStatus::SUCCESS;
            if pointer && keyboard {
                return Ok(g);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(if pointer { "could not grab keyboard" } else { "could not grab pointer" }.into())
    }
}

impl Drop for Grab<'_> {
    fn drop(&mut self) {
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.free_cursor(self.cursor);
        let _ = self.conn.close_font(self.font);
        let _ = self.conn.sync();
    }
}

/// Pick live on the screen: the outline follows the pointer, and the rest of the screen is shaded
/// when a compositor is there to blend it.
/// No `monitors`: drag an area; a plain click cancels.
/// With `monitors`: the monitor under the pointer is lit; a click picks it.
/// Esc or right click cancels. Pure core X + SHAPE, no compositor needed.
fn select_area(conn: &RustConnection, screen_num: usize, screen: &Screen, colors: &Colors, monitors: Option<&[Rect]>) -> Result<Rect> {
    let root = screen.root;
    let full = Rect { x: 0, y: 0, w: screen.width_in_pixels, h: screen.height_in_pixels };
    let mut frame = Frame::new(conn, screen_num, screen, full, colors)?;
    let grab = Grab::new(conn, root)?;

    let monitor_at = |x: i16, y: i16| monitors.and_then(|ms| ms.iter().copied().find(|m| contains(*m, x, y)));
    if monitors.is_some() {
        let p = conn.query_pointer(root)?.reply()?;
        if let Some(m) = monitor_at(p.root_x, p.root_y) {
            frame.select(conn, m)?;
        }
    }

    let mut start: Option<(i16, i16)> = None;
    let result = loop {
        conn.flush()?;
        match conn.wait_for_event()? {
            Event::ButtonPress(e) if e.detail == 1 => start = Some((e.root_x, e.root_y)),
            Event::ButtonPress(e) => break Err(format!("cancelled (button {})", e.detail).into()),
            Event::KeyPress(e) => break Err(format!("cancelled (keycode {})", e.detail).into()),
            Event::MotionNotify(e) if monitors.is_some() => {
                if let Some(m) = monitor_at(e.root_x, e.root_y) {
                    frame.select(conn, m)?;
                }
            }
            Event::MotionNotify(e) => {
                let Some((x, y)) = start else { continue };
                frame.select(conn, span(x, y, e.root_x, e.root_y))?;
            }
            Event::ButtonRelease(e) if e.detail == 1 => {
                let Some((x, y)) = start else { continue };
                if monitors.is_some() {
                    break monitor_at(e.root_x, e.root_y).ok_or_else(|| "pointer is not on any monitor".into());
                }
                let r = span(x, y, e.root_x, e.root_y);
                break if r.w > 4 && r.h > 4 { Ok(r) } else { Err("no area selected".into()) };
            }
            _ => {}
        }
    };
    drop(grab);
    frame.destroy(conn)?;
    conn.sync()?;
    result
}

/// The window under the pointer is outlined; a click captures it. Esc / right click cancels.
fn pick_window(conn: &RustConnection, screen_num: usize, screen: &Screen, colors: &Colors) -> Result<Rect> {
    let root = screen.root;
    let full = Rect { x: 0, y: 0, w: screen.width_in_pixels, h: screen.height_in_pixels };
    let mut frame = Frame::new(conn, screen_num, screen, full, colors)?;
    let grab = Grab::new(conn, root)?;

    let mut hover: Option<Rect> = None;
    let mut hover_at = |frame: &mut Frame, child: Window| -> Result<()> {
        if frame.is_part(child) {
            return Ok(()); // pointer is on the outline itself: keep the current target
        }
        hover = if child == x11rb::NONE { None } else { Some(window_rect(conn, root, child)?) };
        match hover {
            Some(r) => frame.show(conn, r),
            None => frame.hide(conn),
        }
    };
    hover_at(&mut frame, conn.query_pointer(root)?.reply()?.child)?;

    let result = loop {
        conn.flush()?;
        match conn.wait_for_event()? {
            Event::ButtonPress(e) if e.detail == 1 => {}
            Event::ButtonPress(e) => break Err(format!("cancelled (button {})", e.detail).into()),
            Event::KeyPress(e) => break Err(format!("cancelled (keycode {})", e.detail).into()),
            Event::MotionNotify(e) => hover_at(&mut frame, e.child)?,
            Event::ButtonRelease(e) if e.detail == 1 => {
                break frame.shown.ok_or_else(|| "no window under the pointer".into());
            }
            _ => {}
        }
    };
    drop(grab);
    frame.destroy(conn)?;
    conn.sync()?;
    result
}

/// Parts of `a` not covered by `b`, as up to four rectangles.
fn subtract(a: Rect, b: Rect) -> Vec<Rect> {
    let (ax1, ay1) = (a.x as i32 + a.w as i32, a.y as i32 + a.h as i32);
    let (bx1, by1) = (b.x as i32 + b.w as i32, b.y as i32 + b.h as i32);
    let (ix0, iy0) = ((a.x as i32).max(b.x as i32), (a.y as i32).max(b.y as i32));
    let (ix1, iy1) = (ax1.min(bx1), ay1.min(by1));
    if ix0 >= ix1 || iy0 >= iy1 {
        return vec![a];
    }
    let mk = |x0: i32, y0: i32, x1: i32, y1: i32| Rect { x: x0 as i16, y: y0 as i16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 };
    [
        mk(a.x as i32, a.y as i32, ax1, iy0), // above
        mk(a.x as i32, iy1, ax1, ay1),        // below
        mk(a.x as i32, iy0, ix0, iy1),        // left
        mk(ix1, iy0, ax1, iy1),               // right
    ]
    .into_iter()
    .filter(|r| r.w > 0 && r.h > 0)
    .collect()
}

fn span(x0: i16, y0: i16, x1: i16, y1: i16) -> Rect {
    Rect { x: x0.min(x1), y: y0.min(y1), w: x0.abs_diff(x1), h: y0.abs_diff(y1) }
}

fn contains(r: Rect, x: i16, y: i16) -> bool {
    x >= r.x && y >= r.y && (x as i32) < r.x as i32 + r.w as i32 && (y as i32) < r.y as i32 + r.h as i32
}

fn clip(r: Rect, to: Rect) -> Option<Rect> {
    let x0 = (r.x as i32).max(to.x as i32);
    let y0 = (r.y as i32).max(to.y as i32);
    let x1 = (r.x as i32 + r.w as i32).min(to.x as i32 + to.w as i32);
    let y1 = (r.y as i32 + r.h as i32).min(to.y as i32 + to.h as i32);
    (x1 > x0 && y1 > y0).then(|| Rect { x: x0 as i16, y: y0 as i16, w: (x1 - x0) as u16, h: (y1 - y0) as u16 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_partially_offscreen_window() {
        let screen = Rect { x: 0, y: 0, w: 100, h: 100 };
        assert_eq!(clip(Rect { x: -10, y: 90, w: 30, h: 30 }, screen), Some(Rect { x: 0, y: 90, w: 20, h: 10 }));
        assert_eq!(clip(Rect { x: 200, y: 0, w: 10, h: 10 }, screen), None);
    }

    #[test]
    fn outline_bars_sit_inside_rect() {
        let [top, bottom, left, right] = outline(Rect { x: 10, y: 20, w: 100, h: 50 }, 3);
        assert_eq!(top, (10, 20, 100, 3));
        assert_eq!(bottom, (10, 67, 100, 3));
        assert_eq!(left, (10, 23, 3, 44));
        assert_eq!(right, (107, 23, 3, 44));
        // degenerate drag: no zero-sized windows (X rejects them)
        assert!(outline(Rect { x: 0, y: 0, w: 0, h: 0 }, 3).iter().all(|b| b.2 > 0 && b.3 > 0));
    }

    #[test]
    fn subtract_leaves_only_uncovered_parts() {
        let a = Rect { x: 0, y: 0, w: 10, h: 10 };
        // shrinking a drag from the bottom-right leaves an L of two strips
        let mut got = subtract(a, Rect { x: 0, y: 0, w: 6, h: 7 });
        got.sort_by_key(|r| (r.y, r.x));
        assert_eq!(got, [Rect { x: 6, y: 0, w: 4, h: 7 }, Rect { x: 0, y: 7, w: 10, h: 3 }]);
        assert_eq!(subtract(a, Rect { x: 20, y: 20, w: 5, h: 5 }), [a]);
        assert!(subtract(a, Rect { x: -1, y: -1, w: 20, h: 20 }).is_empty());
    }

    #[test]
    fn span_normalises_drag_direction() {
        assert_eq!(span(10, 10, 4, 20), Rect { x: 4, y: 10, w: 6, h: 10 });
    }
}
