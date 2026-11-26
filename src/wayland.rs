//! Wayland backend. Required globals:
//!   ext_image_copy_capture_manager_v1, ext_output_image_capture_source_manager_v1,
//!   zxdg_output_manager_v1, wl_shm
//! and for -w: ext_foreign_toplevel_list_v1 + ext_foreign_toplevel_image_capture_source_manager_v1.
//! (wlroots >= 0.19 / sway >= 1.11 have all of them.)
use crate::{choose, Colors, Image, Mode, Result};
use std::io::{Read, Seek};
use std::os::fd::AsFd;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{ext_foreign_toplevel_handle_v1 as tl_handle, ext_foreign_toplevel_list_v1 as tl_list};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1 as tl_source_mgr, ext_image_capture_source_v1 as source,
    ext_output_image_capture_source_manager_v1 as output_source_mgr,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as copy_mgr,
    ext_image_copy_capture_session_v1 as session,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};

#[derive(Default)]
struct Output {
    name: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Default)]
struct Toplevel {
    handle: Option<tl_handle::ExtForeignToplevelHandleV1>,
    title: String,
    app_id: String,
    identifier: String,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
    toplevels: Vec<Toplevel>,
    // current capture session
    size: Option<(u32, u32)>,
    formats: Vec<wl_shm::Format>,
    constraints_done: bool,
    transform: Option<wl_output::Transform>,
    frame_result: Option<std::result::Result<(), String>>,
}

struct Globals {
    shm: wl_shm::WlShm,
    copy: copy_mgr::ExtImageCopyCaptureManagerV1,
    out_src: output_source_mgr::ExtOutputImageCaptureSourceManagerV1,
    wl_outputs: Vec<wl_output::WlOutput>,
}

pub fn capture(mode: Mode, colors: &Colors) -> Result<Image> {
    let conn = Connection::connect_to_env()?;
    let (globals, mut q) = registry_queue_init::<State>(&conn)?;
    let qh = q.handle();
    let mut st = State::default();

    let bind_err = |name: &str| format!("compositor lacks {name}");
    let xdg: zxdg_output_manager_v1::ZxdgOutputManagerV1 = globals.bind(&qh, 2..=3, ()).map_err(|_| bind_err("zxdg_output_manager_v1"))?;
    let g = Globals {
        shm: globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("wl_shm"))?,
        copy: globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("ext_image_copy_capture_manager_v1"))?,
        out_src: globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("ext_output_image_capture_source_manager_v1"))?,
        wl_outputs: globals.contents().with_list(|list| {
            list.iter()
                .filter(|gl| gl.interface == wl_output::WlOutput::interface().name)
                .map(|gl| globals.registry().bind::<wl_output::WlOutput, _, _>(gl.name, 4.min(gl.version), &qh, ()))
                .collect()
        }),
    };
    for (i, o) in g.wl_outputs.iter().enumerate() {
        st.outputs.push(Output::default());
        xdg.get_xdg_output(o, &qh, i);
    }
    q.roundtrip(&mut st)?;

    match mode {
        Mode::Desktop => stitch(&mut q, &mut st, &g, None).map(|(img, _)| img),
        Mode::Monitor => {
            let name = select::output(colors)?;
            let i = st.outputs.iter().position(|o| o.name == name).ok_or_else(|| format!("unknown output {name:?}"))?;
            let src = g.out_src.create_source(&g.wl_outputs[i], &qh, ());
            capture_source(&mut q, &mut st, &g, &src)
        }
        Mode::Selection => {
            let (x, y, w, h) = select::region(colors)?;
            let (desk, scale) = stitch(&mut q, &mut st, &g, Some((x, y, w, h)))?;
            let (ox, oy) = origin(&st);
            Ok(crop(&desk, ((x - ox) as f64 * scale) as i32, ((y - oy) as f64 * scale) as i32, (w as f64 * scale) as u32, (h as f64 * scale) as u32))
        }
        Mode::Window => {
            let list: tl_list::ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("ext_foreign_toplevel_list_v1"))?;
            let tl_src: tl_source_mgr::ExtForeignToplevelImageCaptureSourceManagerV1 =
                globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("ext_foreign_toplevel_image_capture_source_manager_v1"))?;
            q.roundtrip(&mut st)?; // initial burst of toplevel + title/app_id/done events
            list.stop();
            st.toplevels.retain(|t| t.handle.is_some());
            let names: Vec<String> = st.toplevels.iter().map(|t| format!("{}: {}", t.app_id, t.title)).collect();
            if names.is_empty() {
                return Err("no windows".into());
            }
            // shortcut: no click-to-pick; the protocol gives no window geometry, so we use a menu.
            let i = choose("window", &names)?;
            let handle = st.toplevels[i].handle.clone().ok_or("window closed")?;
            let src = tl_src.create_source(&handle, &qh, ());
            let img = capture_source(&mut q, &mut st, &g, &src)?;
            Ok(match sway_window_size(&st.toplevels[i].identifier) {
                Some((w, h)) => trim_padding(img, w, h),
                None => img,
            })
        }
    }
}

/// Top-left of the layout in logical coordinates.
fn origin(st: &State) -> (i32, i32) {
    (st.outputs.iter().map(|o| o.x).min().unwrap_or(0), st.outputs.iter().map(|o| o.y).min().unwrap_or(0))
}

/// Capture the outputs overlapping `area` (all if None, logical x, y, w, h) onto one canvas
/// covering the whole layout. Returns the canvas and pixels-per-logical-unit.
fn stitch(q: &mut EventQueue<State>, st: &mut State, g: &Globals, area: Option<(i32, i32, i32, i32)>) -> Result<(Image, f64)> {
    let qh = q.handle();
    let mut shots = Vec::new();
    for (i, o) in g.wl_outputs.iter().enumerate() {
        let out = &st.outputs[i];
        if area.is_some_and(|(x, y, w, h)| !overlaps((x, y, w, h), (out.x, out.y, out.w, out.h))) {
            continue;
        }
        let src = g.out_src.create_source(o, &qh, ());
        shots.push((capture_source(q, st, g, &src)?, i));
    }
    let Some((first, fi)) = shots.first() else { return Err("selection is off-screen".into()) };
    // shortcut: assumes every output has the same scale; mixed scales error out.
    // Upgrade: render at the max scale and resample the lower-scale outputs (what grim does).
    let scale = first.w as f64 / st.outputs[*fi].w as f64;
    if shots.iter().any(|(s, i)| (s.w as f64 / st.outputs[*i].w as f64 - scale).abs() > 0.01) {
        return Err("outputs have different scales; not supported yet".into());
    }
    let (ox, oy) = origin(st);
    let right = st.outputs.iter().map(|o| o.x + o.w).max().unwrap_or(0);
    let bottom = st.outputs.iter().map(|o| o.y + o.h).max().unwrap_or(0);
    let mut canvas = Image::new(((right - ox) as f64 * scale) as u32, ((bottom - oy) as f64 * scale) as u32);
    for (shot, i) in &shots {
        let o = &st.outputs[*i];
        canvas.blit(shot, ((o.x - ox) as f64 * scale) as i32, ((o.y - oy) as f64 * scale) as i32);
    }
    Ok((canvas, scale))
}

fn overlaps((ax, ay, aw, ah): (i32, i32, i32, i32), (bx, by, bw, bh): (i32, i32, i32, i32)) -> bool {
    ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
}

fn crop(src: &Image, x: i32, y: i32, w: u32, h: u32) -> Image {
    let mut out = Image::new(w, h);
    out.blit(src, -x, -y);
    out
}

/// One frame from an ext_image_capture_source via a wl_shm buffer.
fn capture_source(q: &mut EventQueue<State>, st: &mut State, g: &Globals, src: &source::ExtImageCaptureSourceV1) -> Result<Image> {
    let qh = q.handle();
    st.size = None;
    st.formats.clear();
    st.constraints_done = false;
    st.transform = None;
    st.frame_result = None;

    let sess = g.copy.create_session(src, copy_mgr::Options::empty(), &qh, ());
    while !st.constraints_done {
        q.blocking_dispatch(st)?;
    }
    if let Some(Err(e)) = st.frame_result.take() {
        return Err(e.into()); // session stopped before it began, e.g. the window closed
    }
    let (w, h) = st.size.ok_or("compositor sent no buffer size")?;
    // Xrgb/Argb are BGRA in memory, Xbgr/Abgr are RGBA; 10-bit formats are not handled yet.
    use wl_shm::Format::{Abgr8888, Argb8888, Xbgr8888, Xrgb8888};
    let fmt = [Xrgb8888, Argb8888, Xbgr8888, Abgr8888]
        .into_iter()
        .find(|f| st.formats.contains(f))
        .ok_or_else(|| format!("no supported shm format among {:?}", st.formats))?;

    let stride = w * 4;
    let size = (stride * h) as usize;
    let mut file = std::fs::File::from(rustix::fs::memfd_create("omnishot", rustix::fs::MemfdFlags::CLOEXEC)?);
    file.set_len(size as u64)?;
    let pool = g.shm.create_pool(file.as_fd(), size as i32, &qh, ());
    let buf = pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, &qh, ());

    let fr = sess.create_frame(&qh, ());
    fr.attach_buffer(&buf);
    fr.damage_buffer(0, 0, w as i32, h as i32);
    fr.capture();
    while st.frame_result.is_none() {
        q.blocking_dispatch(st)?;
    }
    fr.destroy();
    sess.destroy();
    buf.destroy();
    pool.destroy();
    src.destroy();
    st.frame_result.take().unwrap()?;

    let mut data = Vec::with_capacity(size);
    file.rewind()?;
    file.read_to_end(&mut data)?;
    if matches!(fmt, Xbgr8888 | Abgr8888) {
        data.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
    }
    let img = Image::from_bgrx(w, h, stride as usize, &data);
    Ok(match st.transform {
        Some(t) => transformed(img, t),
        None => img,
    })
}

/// Undo a wl_output buffer transform: k * 90° clockwise, then the optional left-right flip.
/// (Checked against grim on a headless sway output for all 8 transforms.)
fn transformed(img: Image, t: wl_output::Transform) -> Image {
    use wl_output::Transform as T;
    let (flip, k) = match t {
        T::_90 => (false, 1),
        T::_180 => (false, 2),
        T::_270 => (false, 3),
        T::Flipped => (true, 0),
        T::Flipped90 => (true, 1),
        T::Flipped180 => (true, 2),
        T::Flipped270 => (true, 3),
        _ => return img,
    };
    let mut img = (0..k).fold(img, |img, _| rotate_cw(&img));
    if flip {
        img.rgba.chunks_exact_mut(img.w as usize * 4).for_each(|row| row.as_chunks_mut::<4>().0.reverse());
    }
    img
}

/// 90° clockwise: source (x, y) lands at (h-1-y, x).
fn rotate_cw(img: &Image) -> Image {
    let mut out = Image::new(img.h, img.w);
    for y in 0..img.h {
        for x in 0..img.w {
            let s = ((y * img.w + x) * 4) as usize;
            let d = ((x * out.w + (img.h - 1 - y)) * 4) as usize;
            out.rgba[d..d + 4].copy_from_slice(&img.rgba[s..s + 4]);
        }
    }
    out
}

/// The window's content size from sway's IPC tree, matched by foreign-toplevel identifier.
/// None off sway or when not found. (Hand-scanned: avoids a JSON dependency for two numbers.)
fn sway_window_size(identifier: &str) -> Option<(u32, u32)> {
    let sock = std::env::var_os("SWAYSOCK")?;
    let mut stream = std::os::unix::net::UnixStream::connect(sock).ok()?;
    let tree = sway_ipc_get_tree(&mut stream)?;
    window_size_in_tree(&tree, identifier)
}

/// Send an i3/sway IPC GET_TREE (type 4) request and return the JSON payload.
fn sway_ipc_get_tree(stream: &mut (impl Read + std::io::Write)) -> Option<String> {
    const MAGIC: &[u8; 6] = b"i3-ipc";
    const GET_TREE: u32 = 4;
    let mut req = [0u8; 14];
    req[..6].copy_from_slice(MAGIC);
    req[10..14].copy_from_slice(&GET_TREE.to_le_bytes());
    stream.write_all(&req).ok()?;
    let mut hdr = [0u8; 14];
    stream.read_exact(&mut hdr).ok()?;
    if &hdr[..6] != MAGIC || u32::from_le_bytes(hdr[10..14].try_into().ok()?) != GET_TREE {
        return None;
    }
    let len = u32::from_le_bytes(hdr[6..10].try_into().ok()?) as usize;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).ok()?;
    String::from_utf8(body).ok()
}

fn window_size_in_tree(tree: &str, identifier: &str) -> Option<(u32, u32)> {
    let tree: String = tree.chars().filter(|c| !c.is_whitespace()).collect();
    let at = tree.find(&format!("\"foreign_toplevel_identifier\":\"{identifier}\""))?;
    // A view is a leaf, so the nearest window_rect before its identifier is its own.
    let rect = &tree[tree[..at].rfind("\"window_rect\":{")?..at];
    let num = |key: &str| -> Option<u32> {
        let s = &rect[rect.find(&format!("\"{key}\":"))? + key.len() + 3..];
        s[..s.find(|c: char| !c.is_ascii_digit())?].parse().ok()
    };
    Some((num("width")?, num("height")?))
}

/// wlroots (<= 0.20.2) sizes a toplevel capture to the bounds of all its surfaces, including
/// unmapped/disabled ones (Firefox: a 198px strip above and left), and fills the rest with black.
/// Fixed upstream in wlroots 3513da76 ("Use scene_node_get_extents"); drop this once released.
/// Crops to `w`x`h` where every pixel cut away is opaque black; if none fits, keeps `img`.
fn trim_padding(img: Image, w: u32, h: u32) -> Image {
    if img.w <= w && img.h <= h {
        return img;
    }
    let (w, h) = (w.min(img.w), h.min(img.h));
    // Bounding box of non-black pixels: the window must cover it.
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for (i, p) in img.rgba.as_chunks::<4>().0.iter().enumerate() {
        if p[..3] != [0, 0, 0] {
            let (x, y) = (i as u32 % img.w, i as u32 / img.w);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
        }
    }
    if x0 == u32::MAX {
        return img; // all black: nothing to go on
    }
    // Valid offsets: [x1 - w, x0] within [0, img.w - w]. When ambiguous, take the largest, since
    // the padding comes from surfaces placed above/left of the window.
    let ox = x0.min(img.w - w);
    let oy = y0.min(img.h - h);
    if x1.saturating_sub(ox) > w || y1.saturating_sub(oy) > h {
        return img; // real content outside the window (e.g. an open popup): keep everything
    }
    crop(&img, ox as i32, oy as i32, w, h)
}

/// Layer-shell overlay for interactive output (`-m`) and region (`-s`) selection.
mod select {
    use super::{Output, Result};
    use crate::Colors;
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;
    use wayland_client::globals::{registry_queue_init, GlobalListContents};
    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
    };
    use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle, WEnum};
    use wayland_protocols::wp::cursor_shape::v1::client::{wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1};
    use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
    use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

    const BTN_LEFT: u32 = 0x110;
    const KEY_ESC: u32 = 1;
    const BORDER_PX: i32 = 3;

    enum Pick {
        Output(String),
        Area((i32, i32, i32, i32)),
    }

    pub fn output(colors: &Colors) -> Result<String> {
        match run(colors, true)? {
            Pick::Output(name) => Ok(name),
            Pick::Area(_) => unreachable!(),
        }
    }

    pub fn region(colors: &Colors) -> Result<(i32, i32, i32, i32)> {
        match run(colors, false)? {
            Pick::Area(r) => Ok(r),
            Pick::Output(_) => unreachable!(),
        }
    }

    struct Overlay {
        out: Output,
        surface: wl_surface::WlSurface,
        layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        w: u32,
        h: u32,
        file: Option<std::fs::File>,
        pool: Option<wl_shm_pool::WlShmPool>,
        buffers: [Option<wl_buffer::WlBuffer>; 2],
        slot: usize,
        last_drawn: Option<Option<(i32, i32, i32, i32)>>,
    }

    struct SelectState {
        monitors_only: bool,
        overlays: Vec<Overlay>,
        pointer: Option<wl_pointer::WlPointer>,
        keyboard: Option<wl_keyboard::WlKeyboard>,
        cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
        cursor_dev: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
        pointer_output: Option<usize>,
        pointer_pos: (i32, i32),
        drag_start: Option<(i32, i32)>,
        selection: Option<(i32, i32, i32, i32)>,
        dirty: bool,
        done: Option<Result<Pick>>,
    }

    fn run(colors: &Colors, monitors_only: bool) -> Result<Pick> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut q) = registry_queue_init::<SelectState>(&conn)?;
        let qh = q.handle();

        let bind_err = |name: &str| format!("compositor lacks {name}");
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ()).map_err(|_| bind_err("wl_compositor"))?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(|_| bind_err("wl_shm"))?;
        let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
            globals.bind(&qh, 1..=4, ()).map_err(|_| bind_err("zwlr_layer_shell_v1"))?;
        let xdg: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
            globals.bind(&qh, 2..=3, ()).map_err(|_| bind_err("zxdg_output_manager_v1"))?;
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=9, ()).map_err(|_| bind_err("wl_seat"))?;
        let cursor_mgr: Option<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1> = globals.bind(&qh, 1..=1, ()).ok();

        let wl_outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
            list.iter()
                .filter(|gl| gl.interface == wl_output::WlOutput::interface().name)
                .map(|gl| globals.registry().bind::<wl_output::WlOutput, _, _>(gl.name, 4.min(gl.version), &qh, ()))
                .collect()
        });
        if wl_outputs.is_empty() {
            return Err("no outputs".into());
        }

        let mut st = SelectState {
            monitors_only,
            overlays: Vec::with_capacity(wl_outputs.len()),
            pointer: None,
            keyboard: None,
            cursor_mgr,
            cursor_dev: None,
            pointer_output: None,
            pointer_pos: (0, 0),
            drag_start: None,
            selection: None,
            dirty: true,
            done: None,
        };

        use zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity};
        for (i, o) in wl_outputs.iter().enumerate() {
            xdg.get_xdg_output(o, &qh, i);
            let surface = compositor.create_surface(&qh, ());
            let layer = layer_shell.get_layer_surface(&surface, Some(o), zwlr_layer_shell_v1::Layer::Overlay, "omnishot".into(), &qh, i);
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
            surface.commit();
            st.overlays.push(Overlay {
                out: Output::default(),
                surface,
                layer,
                w: 0,
                h: 0,
                file: None,
                pool: None,
                buffers: [None, None],
                slot: 0,
                last_drawn: None,
            });
        }

        let (dim, border) = (premul(colors.dim), premul(colors.border));
        let mut scratch = Vec::new();
        q.roundtrip(&mut st)?;

        loop {
            if let Some(res) = st.done.take() {
                for ov in &st.overlays {
                    ov.layer.destroy();
                    ov.surface.destroy();
                    for b in ov.buffers.iter().flatten() {
                        b.destroy();
                    }
                    if let Some(p) = &ov.pool {
                        p.destroy();
                    }
                }
                if let Some(d) = &st.cursor_dev {
                    d.destroy();
                }
                if let Some(p) = &st.pointer {
                    p.release();
                }
                if let Some(k) = &st.keyboard {
                    k.release();
                }
                seat.release();
                let _ = q.roundtrip(&mut st);
                return res;
            }
            if st.dirty {
                st.dirty = false;
                let global_sel = st.selection;
                for ov in &mut st.overlays {
                    if ov.w == 0 || ov.h == 0 {
                        continue;
                    }
                    let local_sel = global_sel.and_then(|(x, y, w, h)| {
                        clip_local((x - ov.out.x, y - ov.out.y, w, h), ov.w as i32, ov.h as i32).then_some((x - ov.out.x, y - ov.out.y, w, h))
                    });
                    if ov.last_drawn == Some(local_sel) {
                        continue;
                    }
                    let size = (ov.w * ov.h * 4) as usize;
                    if ov.file.is_none() {
                        let file = std::fs::File::from(rustix::fs::memfd_create("omnishot-overlay", rustix::fs::MemfdFlags::CLOEXEC)?);
                        file.set_len((size * 2) as u64)?;
                        let pool = shm.create_pool(file.as_fd(), (size * 2) as i32, &qh, ());
                        let stride = (ov.w * 4) as i32;
                        let b0 = pool.create_buffer(0, ov.w as i32, ov.h as i32, stride, wl_shm::Format::Argb8888, &qh, ());
                        let b1 = pool.create_buffer(size as i32, ov.w as i32, ov.h as i32, stride, wl_shm::Format::Argb8888, &qh, ());
                        ov.file = Some(file);
                        ov.pool = Some(pool);
                        ov.buffers = [Some(b0), Some(b1)];
                    }
                    scratch.resize(size, 0);
                    draw_overlay(&mut scratch, ov.w, ov.h, local_sel, dim, border, !st.monitors_only);
                    ov.file.as_ref().unwrap().write_all_at(&scratch, (ov.slot * size) as u64)?;
                    ov.surface.attach(ov.buffers[ov.slot].as_ref(), 0, 0);
                    ov.surface.damage(0, 0, ov.w as i32, ov.h as i32);
                    ov.surface.commit();
                    ov.slot ^= 1;
                    ov.last_drawn = Some(local_sel);
                }
            }
            q.blocking_dispatch(&mut st)?;
        }
    }

    /// Straight RGBA -> premultiplied Wayland Argb8888 (BGRA bytes on little-endian).
    pub(super) fn premul([r, g, b, a]: [u8; 4]) -> [u8; 4] {
        let p = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
        [p(b), p(g), p(r), a]
    }

    pub(super) fn span(x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32, i32, i32) {
        (x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
    }

    fn clip_local((x, y, w, h): (i32, i32, i32, i32), sw: i32, sh: i32) -> bool {
        w > 0 && h > 0 && x < sw && y < sh && x + w > 0 && y + h > 0
    }

    /// 5x7 bitmap font for '0'-'9' and 'x' (5 bits per row, MSB left).
    const FONT: [[u8; 7]; 11] = [
        [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e], // 0
        [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e], // 1
        [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f], // 2
        [0x0e, 0x11, 0x01, 0x06, 0x01, 0x11, 0x0e], // 3
        [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02], // 4
        [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e], // 5
        [0x0e, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x0e], // 6
        [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08], // 7
        [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e], // 8
        [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x01, 0x0e], // 9
        [0x00, 0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11], // x
    ];

    /// Fill `buf` (w*h*4) with `dim`, clear `sel` (if any) to transparent, draw `border` inside `sel`,
    /// and optionally draw a `WxH` label near the bottom-right corner.
    pub(super) fn draw_overlay(
        buf: &mut [u8],
        w: u32,
        h: u32,
        sel: Option<(i32, i32, i32, i32)>,
        dim: [u8; 4],
        border: [u8; 4],
        show_dims: bool,
    ) {
        for px in buf.as_chunks_mut::<4>().0 {
            *px = dim;
        }
        let Some((sx, sy, sw, sh)) = sel else { return };
        if sw <= 0 || sh <= 0 {
            return;
        }
        let fill = |buf: &mut [u8], x0: i32, y0: i32, x1: i32, y1: i32, px: [u8; 4]| {
            let (x0, y0) = (x0.max(0), y0.max(0));
            let (x1, y1) = (x1.min(w as i32), y1.min(h as i32));
            if x0 >= x1 || y0 >= y1 {
                return;
            }
            for y in y0..y1 {
                let row = &mut buf[((y * w as i32 + x0) * 4) as usize..((y * w as i32 + x1) * 4) as usize];
                for p in row.as_chunks_mut::<4>().0 {
                    *p = px;
                }
            }
        };
        let (sx1, sy1) = (sx + sw, sy + sh);
        fill(buf, sx, sy, sx1, sy1, [0, 0, 0, 0]);
        let t = BORDER_PX.min(sw / 2).min(sh / 2).max(1);
        fill(buf, sx, sy, sx1, sy + t, border);
        fill(buf, sx, sy1 - t, sx1, sy1, border);
        fill(buf, sx, sy + t, sx + t, sy1 - t, border);
        fill(buf, sx1 - t, sy + t, sx1, sy1 - t, border);

        // Draw "WxH" on the output containing the bottom-right corner.
        if show_dims && (0..=w as i32).contains(&sx1) && (0..=h as i32).contains(&sy1) {
            let label = format!("{sw}x{sh}");
            const S: i32 = 2; // 2x scale: 10x14 glyphs
            const PAD: i32 = 4;
            let text_w = (label.len() as i32 * 6 - 1) * S;
            let text_h = 7 * S;
            let (box_w, box_h) = (text_w + 2 * PAD, text_h + 2 * PAD);
            let bx = if sx1 + 8 + box_w <= w as i32 { sx1 + 8 } else { (sx1 - 8 - box_w).max(0) };
            let by = if sy1 + 8 + box_h <= h as i32 { sy1 + 8 } else { (sy1 - 8 - box_h).max(0) };
            fill(buf, bx, by, bx + box_w, by + box_h, [0, 0, 0, 0xc0]);
            for (ci, b) in label.bytes().enumerate() {
                let glyph = &FONT[if b == b'x' { 10 } else { (b - b'0') as usize }];
                let gx = bx + PAD + ci as i32 * 6 * S;
                let gy = by + PAD;
                for (ry, &bits) in glyph.iter().enumerate() {
                    for rx in 0..5 {
                        if bits & (1 << (4 - rx)) != 0 {
                            let (px, py) = (gx + rx * S, gy + ry as i32 * S);
                            fill(buf, px, py, px + S, py + S, border);
                        }
                    }
                }
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for SelectState {
        fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
    }

    delegate_noop!(SelectState: wl_compositor::WlCompositor);
    delegate_noop!(SelectState: ignore wl_surface::WlSurface);
    delegate_noop!(SelectState: ignore wl_shm::WlShm);
    delegate_noop!(SelectState: wl_shm_pool::WlShmPool);
    delegate_noop!(SelectState: ignore wl_buffer::WlBuffer);
    delegate_noop!(SelectState: ignore wl_output::WlOutput);
    delegate_noop!(SelectState: zxdg_output_manager_v1::ZxdgOutputManagerV1);
    delegate_noop!(SelectState: zwlr_layer_shell_v1::ZwlrLayerShellV1);
    delegate_noop!(SelectState: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
    delegate_noop!(SelectState: wp_cursor_shape_device_v1::WpCursorShapeDeviceV1);

    impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for SelectState {
        fn event(st: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, ev: zxdg_output_v1::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
            let o = &mut st.overlays[*i].out;
            match ev {
                zxdg_output_v1::Event::LogicalPosition { x, y } => (o.x, o.y) = (x, y),
                zxdg_output_v1::Event::LogicalSize { width, height } => (o.w, o.h) = (width, height),
                zxdg_output_v1::Event::Name { name } => o.name = name,
                _ => {}
            }
        }
    }

    impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, usize> for SelectState {
        fn event(
            st: &mut Self,
            layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
            ev: zwlr_layer_surface_v1::Event,
            i: &usize,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match ev {
                zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                    layer.ack_configure(serial);
                    let ov = &mut st.overlays[*i];
                    let w = if width > 0 { width } else { ov.out.w.max(1) as u32 };
                    let h = if height > 0 { height } else { ov.out.h.max(1) as u32 };
                    if (ov.w, ov.h) != (w, h) {
                        (ov.w, ov.h) = (w, h);
                        for b in ov.buffers.iter_mut().filter_map(Option::take) {
                            b.destroy();
                        }
                        if let Some(p) = ov.pool.take() {
                            p.destroy();
                        }
                        ov.file = None;
                        ov.last_drawn = None;
                    }
                    st.dirty = true;
                }
                zwlr_layer_surface_v1::Event::Closed => {
                    st.done.get_or_insert(Err("selection cancelled".into()));
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for SelectState {
        fn event(st: &mut Self, seat: &wl_seat::WlSeat, ev: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
            let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = ev else { return };
            if caps.contains(wl_seat::Capability::Pointer) && st.pointer.is_none() {
                let p = seat.get_pointer(qh, ());
                st.cursor_dev = st.cursor_mgr.as_ref().map(|m| m.get_pointer(&p, qh, ()));
                st.pointer = Some(p);
            }
            if caps.contains(wl_seat::Capability::Keyboard) && st.keyboard.is_none() {
                st.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for SelectState {
        fn event(st: &mut Self, _: &wl_pointer::WlPointer, ev: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            match ev {
                wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } => {
                    if let Some(dev) = &st.cursor_dev {
                        dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::Crosshair);
                    }
                    if let Some(idx) = st.overlays.iter().position(|ov| ov.surface == surface) {
                        st.pointer_output = Some(idx);
                        let o = &st.overlays[idx].out;
                        st.pointer_pos = (o.x + surface_x as i32, o.y + surface_y as i32);
                        if st.monitors_only {
                            st.selection = Some((o.x, o.y, o.w, o.h));
                            st.dirty = true;
                        } else if let Some((sx, sy)) = st.drag_start {
                            st.selection = Some(span(sx, sy, st.pointer_pos.0, st.pointer_pos.1));
                            st.dirty = true;
                        }
                    }
                }
                wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                    let Some(idx) = st.pointer_output else { return };
                    let o = &st.overlays[idx].out;
                    st.pointer_pos = (o.x + surface_x as i32, o.y + surface_y as i32);
                    if !st.monitors_only && let Some((sx, sy)) = st.drag_start {
                        st.selection = Some(span(sx, sy, st.pointer_pos.0, st.pointer_pos.1));
                        st.dirty = true;
                    }
                }
                wl_pointer::Event::Button { button, state: WEnum::Value(state), .. } => match (button, state) {
                    (BTN_LEFT, wl_pointer::ButtonState::Pressed) => {
                        st.drag_start = Some(st.pointer_pos);
                    }
                    (BTN_LEFT, wl_pointer::ButtonState::Released) => {
                        let Some((sx, sy)) = st.drag_start.take() else { return };
                        if st.monitors_only {
                            st.done = Some(
                                st.pointer_output
                                    .map(|i| Pick::Output(st.overlays[i].out.name.clone()))
                                    .ok_or_else(|| "pointer is not on any output".into()),
                            );
                        } else {
                            let r = span(sx, sy, st.pointer_pos.0, st.pointer_pos.1);
                            st.done = Some(if r.2 > 4 && r.3 > 4 { Ok(Pick::Area(r)) } else { Err("no area selected".into()) });
                        }
                    }
                    (_, wl_pointer::ButtonState::Pressed) => {
                        st.done = Some(Err("selection cancelled".into()));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for SelectState {
        fn event(st: &mut Self, _: &wl_keyboard::WlKeyboard, ev: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
            if let wl_keyboard::Event::Key { key: KEY_ESC, state: WEnum::Value(wl_keyboard::KeyState::Pressed), .. } = ev {
                st.done = Some(Err("selection cancelled".into()));
            }
        }
    }
}

// ---- event plumbing ----

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(State: copy_mgr::ExtImageCopyCaptureManagerV1);
delegate_noop!(State: output_source_mgr::ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: tl_source_mgr::ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: source::ExtImageCaptureSourceV1);

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for State {
    fn event(st: &mut Self, _: &zxdg_output_v1::ZxdgOutputV1, ev: zxdg_output_v1::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        let o = &mut st.outputs[*i];
        match ev {
            zxdg_output_v1::Event::LogicalPosition { x, y } => (o.x, o.y) = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => (o.w, o.h) = (width, height),
            zxdg_output_v1::Event::Name { name } => o.name = name,
            _ => {}
        }
    }
}

impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(st: &mut Self, _: &session::ExtImageCopyCaptureSessionV1, ev: session::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            session::Event::BufferSize { width, height } => st.size = Some((width, height)),
            session::Event::ShmFormat { format: WEnum::Value(f) } => st.formats.push(f),
            session::Event::Done => st.constraints_done = true,
            session::Event::Stopped => {
                st.constraints_done = true;
                st.frame_result.get_or_insert(Err("capture source went away".into()));
            }
            _ => {}
        }
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(st: &mut Self, _: &frame::ExtImageCopyCaptureFrameV1, ev: frame::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match ev {
            frame::Event::Transform { transform: WEnum::Value(t) } => st.transform = Some(t),
            frame::Event::Ready => st.frame_result = Some(Ok(())),
            frame::Event::Failed { reason } => st.frame_result = Some(Err(format!("capture failed: {reason:?}"))),
            _ => {}
        }
    }
}

impl Dispatch<tl_list::ExtForeignToplevelListV1, ()> for State {
    fn event(st: &mut Self, _: &tl_list::ExtForeignToplevelListV1, ev: tl_list::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let tl_list::Event::Toplevel { toplevel } = ev { st.toplevels.push(Toplevel { handle: Some(toplevel), ..Default::default() }) }
    }

    event_created_child!(State, tl_list::ExtForeignToplevelListV1, [
        tl_list::EVT_TOPLEVEL_OPCODE => (tl_handle::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<tl_handle::ExtForeignToplevelHandleV1, ()> for State {
    fn event(st: &mut Self, h: &tl_handle::ExtForeignToplevelHandleV1, ev: tl_handle::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        let Some(t) = st.toplevels.iter_mut().find(|t| t.handle.as_ref() == Some(h)) else { return };
        match ev {
            tl_handle::Event::Title { title } => t.title = title,
            tl_handle::Event::AppId { app_id } => t.app_id = app_id,
            tl_handle::Event::Identifier { identifier } => t.identifier = identifier,
            tl_handle::Event::Closed => t.handle = None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn overlay_premul_and_draw() {
        assert_eq!(super::select::premul([0xff, 0x80, 0x00, 0x80]), [0x00, 0x40, 0x80, 0x80]);
        assert_eq!(super::select::span(10, 20, 4, 5), (4, 5, 6, 15));

        let dim = [1, 2, 3, 4];
        let border = [9, 8, 7, 255];
        let mut buf = vec![0u8; 10 * 10 * 4];
        // 8x8 selection starting at (1, 1): outer ring is dim, 3px border inside, 2x2 center clear.
        super::select::draw_overlay(&mut buf, 10, 10, Some((1, 1, 8, 8)), dim, border, false);
        let at = |x: usize, y: usize| -> [u8; 4] { buf[(y * 10 + x) * 4..][..4].try_into().unwrap() };
        assert_eq!(at(0, 0), dim);
        assert_eq!(at(1, 1), border);
        assert_eq!(at(3, 3), border);
        assert_eq!(at(4, 4), [0, 0, 0, 0]);
        assert_eq!(at(5, 5), [0, 0, 0, 0]);
        assert_eq!(at(8, 8), border);
        assert_eq!(at(9, 9), dim);

        // Selection extending off the left edge clips cleanly without drawing a left border on-screen.
        super::select::draw_overlay(&mut buf, 10, 10, Some((-5, 1, 10, 8)), dim, border, false);
        let at = |x: usize, y: usize| -> [u8; 4] { buf[(y * 10 + x) * 4..][..4].try_into().unwrap() };
        assert_eq!(at(0, 1), border); // top border
        assert_eq!(at(0, 4), [0, 0, 0, 0]); // open on left seam
        assert_eq!(at(4, 4), border); // right border
        assert_eq!(at(5, 4), dim);

        // WxH label draws a backing box and border-colored glyphs near the bottom-right corner.
        let mut big = vec![0u8; 100 * 100 * 4];
        super::select::draw_overlay(&mut big, 100, 100, Some((10, 10, 20, 20)), dim, border, true);
        let label_region = (38..90)
            .flat_map(|y| (38..90).map(move |x| (x, y)))
            .map(|(x, y)| -> [u8; 4] { big[(y * 100 + x) * 4..][..4].try_into().unwrap() });
        assert!(label_region.clone().any(|p| p == [0, 0, 0, 0xc0]));
        assert!(label_region.clone().any(|p| p == border));
    }

    #[test]
    fn transforms_move_corners() {
        use super::{transformed, wl_output::Transform as T};
        // 2x1 image: pixel A (1) left, B (2) right
        let img = || crate::Image { w: 2, h: 1, rgba: vec![1, 1, 1, 1, 2, 2, 2, 2] };
        let px = |i: crate::Image| (i.w, i.h, i.rgba.chunks(4).map(|p| p[0]).collect::<Vec<_>>());
        assert_eq!(px(transformed(img(), T::_90)), (1, 2, vec![1, 2])); // CW: left end goes up
        assert_eq!(px(transformed(img(), T::_180)), (2, 1, vec![2, 1]));
        assert_eq!(px(transformed(img(), T::_270)), (1, 2, vec![2, 1]));
        assert_eq!(px(transformed(img(), T::Flipped)), (2, 1, vec![2, 1]));
        assert_eq!(px(transformed(img(), T::Flipped90)), (1, 2, vec![1, 2]));
        // all 4 corners distinct: [1 2 / 3 4] clockwise is [3 1 / 4 2]
        let sq = crate::Image { w: 2, h: 2, rgba: [1, 2, 3, 4].iter().flat_map(|&v| [v; 4]).collect() };
        assert_eq!(px(transformed(sq, T::_90)).2, vec![3, 1, 4, 2]);
    }

    #[test]
    fn sway_tree_lookup() {
        let tree = r#"{"nodes": [{"window_rect": {"x": 0, "y": 0, "width": 10, "height": 20}, "foreign_toplevel_identifier": "aa"},
            {"window_rect": {"x": 2, "y": 2, "width": 3840, "height": 2108}, "name": "x y", "foreign_toplevel_identifier": "bb"}]}"#;
        assert_eq!(super::window_size_in_tree(tree, "bb"), Some((3840, 2108)));
        assert_eq!(super::window_size_in_tree(tree, "aa"), Some((10, 20)));
        assert_eq!(super::window_size_in_tree(tree, "cc"), None);

        // Verify i3/sway IPC framing over a real Unix socket pair.
        use std::io::{Read, Write};
        let (mut client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        let h = std::thread::spawn(move || {
            let mut req = [0u8; 14];
            server.read_exact(&mut req).unwrap();
            assert_eq!(&req[..6], b"i3-ipc");
            assert_eq!(u32::from_le_bytes(req[6..10].try_into().unwrap()), 0);
            assert_eq!(u32::from_le_bytes(req[10..14].try_into().unwrap()), 4);
            let mut reply = Vec::from(&b"i3-ipc"[..]);
            reply.extend_from_slice(&(tree.len() as u32).to_le_bytes());
            reply.extend_from_slice(&4u32.to_le_bytes());
            reply.extend_from_slice(tree.as_bytes());
            server.write_all(&reply).unwrap();
        });
        assert_eq!(super::sway_ipc_get_tree(&mut client).as_deref(), Some(tree));
        h.join().unwrap();
    }

    #[test]
    fn trims_black_padding_only() {
        use crate::Image;
        // 4x3 capture; 2x2 window in the bottom-right, black padding top/left
        let mut img = Image::new(4, 3);
        img.rgba.as_chunks_mut::<4>().0.iter_mut().for_each(|p| *p = [0, 0, 0, 255]);
        let set = |img: &mut Image, x: u32, y: u32, v: u8| img.rgba[((y * 4 + x) * 4) as usize..][..4].copy_from_slice(&[v, v, v, 255]);
        set(&mut img, 2, 1, 9);
        set(&mut img, 3, 2, 7);
        let out = super::trim_padding(Image { w: 4, h: 3, rgba: img.rgba.clone() }, 2, 2);
        assert_eq!((out.w, out.h, out.rgba[0], out.rgba[12]), (2, 2, 9, 7)); // first and last pixel
        // content wider than the window (e.g. an open popup): keep the whole capture
        set(&mut img, 0, 0, 5);
        let out = super::trim_padding(img, 2, 2);
        assert_eq!((out.w, out.h), (4, 3));
    }

    #[test]
    fn overlap_excludes_touching_outputs() {
        let dp2 = (0, 0, 3840, 2160);
        assert!(super::overlaps((3830, 10, 20, 20), dp2));
        assert!(!super::overlaps((3840, 10, 20, 20), dp2)); // starts on the next output
    }
}
