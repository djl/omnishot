//! X11 backend: core GetImage on the root window, RandR for monitors,
//! a pointer grab + XOR rubber band for interactive picking.
use crate::{Colors, Image, Mode, Result};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::render::{self, ConnectionExt as _};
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
            // Freeze the screen, select on the frozen copy, crop from it: the overlay never ends up in the shot.
            let monitors = match mode {
                Mode::Monitor => Some(monitors(&conn, root)?),
                _ => None,
            };
            let frozen = grab_raw(&conn, root, full)?;
            let r = select_area(&conn, screen, colors, &frozen, monitors.as_deref())?;
            let r = clip(r, full).ok_or("selection is off-screen")?;
            let stride = full.w as usize * 4;
            let start = r.y as usize * stride + r.x as usize * 4;
            return Ok(Image::from_bgrx(r.w as u32, r.h as u32, stride, &frozen[start..]));
        }
        Mode::Window => pick_window(&conn, screen, colors)?,
    };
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

/// Four thin override-redirect windows forming a rectangle outline. Real windows instead of
/// drawing on the root, so the outline shows up under a compositor (picom) too.
struct Frame {
    sides: [Window; 4],
    shown: Option<Rect>,
}

const FRAME_PX: u16 = 3;

impl Frame {
    /// `rgb` is used as a TrueColor pixel value (the 24/32-bit root visual omnishot already requires).
    /// shortcut: the border's alpha is ignored; plain windows can't be translucent without a compositor.
    fn new(conn: &RustConnection, screen: &Screen, rgb: [u8; 4]) -> Result<Frame> {
        let pixel = u32::from_be_bytes([0, rgb[0], rgb[1], rgb[2]]);
        let aux = CreateWindowAux::new().background_pixel(pixel).override_redirect(1);
        let mut sides = [0; 4];
        for side in &mut sides {
            *side = conn.generate_id()?;
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT, *side, screen.root, 0, 0, 1, 1, 0,
                WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &aux,
            )?;
        }
        Ok(Frame { sides, shown: None })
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
        Ok(())
    }

    fn is_part(&self, w: Window) -> bool {
        self.sides.contains(&w)
    }

    fn destroy(self, conn: &RustConnection) -> Result<()> {
        for side in self.sides {
            conn.destroy_window(side)?;
        }
        Ok(())
    }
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

/// Pick on a frozen, dimmed copy of the screen; the selection shows undimmed and outlined.
/// No `monitors`: drag an area; a plain click cancels.
/// With `monitors`: the monitor under the pointer is lit; a click picks it.
/// Esc or right click cancels. Pure core X + RENDER, no compositor needed.
fn select_area(conn: &RustConnection, screen: &Screen, colors: &Colors, frozen: &[u8], monitors: Option<&[Rect]>) -> Result<Rect> {
    let root = screen.root;
    let (w, h, depth) = (screen.width_in_pixels, screen.height_in_pixels, screen.root_depth);

    // bright = the frozen screen; dim = bright darkened server-side with RENDER.
    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &CreateGCAux::new())?;
    let bright = conn.generate_id()?;
    conn.create_pixmap(depth, bright, root, w, h)?;
    put_image(conn, bright, gc, w, h, depth, frozen)?;
    let dim = conn.generate_id()?;
    conn.create_pixmap(depth, dim, root, w, h)?;
    conn.copy_area(bright, dim, gc, 0, 0, 0, 0, w, h)?;
    conn.render_query_version(0, 11)?.reply()?;
    let format = root_pict_format(conn, screen)?;
    let pic = conn.generate_id()?;
    conn.render_create_picture(pic, dim, format, &render::CreatePictureAux::new())?;
    let shade = render_color(colors.dim);
    conn.render_fill_rectangles(render::PictOp::OVER, pic, shade, &[Rectangle { x: 0, y: 0, width: w, height: h }])?;
    conn.render_free_picture(pic)?;

    // Fullscreen overlay whose background is the dimmed copy: the server repaints it by itself.
    let overlay = conn.generate_id()?;
    let aux = CreateWindowAux::new().background_pixmap(dim).override_redirect(1).event_mask(EventMask::EXPOSURE);
    conn.create_window(depth, overlay, root, 0, 0, w, h, 0, WindowClass::INPUT_OUTPUT, screen.root_visual, &aux)?;
    conn.map_window(overlay)?;
    let mut frame = Frame::new(conn, screen, colors.border)?; // created after the overlay, so it stacks above it
    let grab = Grab::new(conn, root)?;

    let mut lit: Option<Rect> = None;
    let light = |frame: &mut Frame, lit: &mut Option<Rect>, r: Rect| -> Result<()> {
        if *lit == Some(r) {
            return Ok(());
        }
        // Move the outline first: the strip it uncovers gets repainted dim by the server.
        frame.show(conn, r)?;
        // Light the new area, then re-dim only what left it: no full-screen repaint, no flicker.
        conn.copy_area(bright, overlay, gc, r.x, r.y, r.x, r.y, r.w, r.h)?;
        for old in lit.map(|old| subtract(old, r)).unwrap_or_default() {
            conn.clear_area(false, overlay, old.x, old.y, old.w, old.h)?;
        }
        *lit = Some(r);
        Ok(())
    };
    let monitor_at = |x: i16, y: i16| monitors.and_then(|ms| ms.iter().copied().find(|m| contains(*m, x, y)));
    if monitors.is_some() {
        let p = conn.query_pointer(root)?.reply()?;
        if let Some(m) = monitor_at(p.root_x, p.root_y) {
            light(&mut frame, &mut lit, m)?;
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
                    light(&mut frame, &mut lit, m)?;
                }
            }
            Event::MotionNotify(e) => {
                let Some((x, y)) = start else { continue };
                light(&mut frame, &mut lit, span(x, y, e.root_x, e.root_y))?;
            }
            // Anything the server repaints (dim background) inside the selection gets relit.
            Event::Expose(e) => {
                let exposed = Rect { x: e.x as i16, y: e.y as i16, w: e.width, h: e.height };
                if let Some(r) = lit.and_then(|l| clip(exposed, l)) {
                    conn.copy_area(bright, overlay, gc, r.x, r.y, r.x, r.y, r.w, r.h)?;
                }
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
    conn.destroy_window(overlay)?;
    conn.free_pixmap(bright)?;
    conn.free_pixmap(dim)?;
    conn.free_gc(gc)?;
    conn.sync()?;
    result
}

/// Upload BGRX rows into `pixmap`, split to fit the server's maximum request size.
fn put_image(conn: &RustConnection, pixmap: Pixmap, gc: Gcontext, w: u16, h: u16, depth: u8, data: &[u8]) -> Result<()> {
    let stride = w as usize * 4;
    let rows = ((conn.maximum_request_bytes() - 64) / stride).clamp(1, h as usize);
    for y in (0..h as usize).step_by(rows) {
        let n = rows.min(h as usize - y);
        let chunk = &data[y * stride..(y + n) * stride];
        conn.put_image(ImageFormat::Z_PIXMAP, pixmap, gc, w, n as u16, 0, y as i16, 0, depth, chunk)?;
    }
    Ok(())
}

/// RENDER colours are premultiplied 16-bit: OVER with this gives src*a + dst*(1-a).
fn render_color([r, g, b, a]: [u8; 4]) -> render::Color {
    let pre = |c: u8| (c as u32 * a as u32 * 0x101 / 0xff) as u16;
    render::Color { red: pre(r), green: pre(g), blue: pre(b), alpha: a as u16 * 0x101 }
}

fn root_pict_format(conn: &RustConnection, screen: &Screen) -> Result<render::Pictformat> {
    let formats = conn.render_query_pict_formats()?.reply()?;
    formats
        .screens
        .iter()
        .flat_map(|s| &s.depths)
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual == screen.root_visual)
        .map(|v| v.format)
        .ok_or_else(|| "no RENDER format for the root visual".into())
}

/// The window under the pointer is outlined; a click captures it. Esc / right click cancels.
fn pick_window(conn: &RustConnection, screen: &Screen, colors: &Colors) -> Result<Rect> {
    let root = screen.root;
    let mut frame = Frame::new(conn, screen, colors.border)?;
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
    // Let a compositor repaint before we read the screen, or the outline may be captured.
    std::thread::sleep(std::time::Duration::from_millis(50));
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
    fn render_color_is_premultiplied() {
        let c = render_color([0xff, 0x80, 0, 0x80]);
        assert_eq!((c.red, c.green, c.blue, c.alpha), (0x8080, 0x4080, 0, 0x8080));
        let c = render_color([0, 0, 0, 0x80]); // the default: 50% black
        assert_eq!((c.red, c.alpha), (0, 0x8080));
    }

    #[test]
    fn span_normalises_drag_direction() {
        assert_eq!(span(10, 10, 4, 20), Rect { x: 4, y: 10, w: 6, h: 10 });
    }
}
