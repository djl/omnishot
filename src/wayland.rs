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
    let (border, dim) = (Colors::hex(colors.border), Colors::hex(colors.dim));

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
            // slurp -o outlines the output under the pointer; %o prints its name.
            let name = slurp(&["-o", "-f", "%o", "-c", &border, "-b", &dim])?;
            let i = st.outputs.iter().position(|o| o.name == name).ok_or_else(|| format!("unknown output {name:?}"))?;
            let src = g.out_src.create_source(&g.wl_outputs[i], &qh, ());
            capture_source(&mut q, &mut st, &g, &src)
        }
        Mode::Selection => {
            let (x, y, w, h) = parse_geometry(&slurp(&["-d", "-c", &border, "-b", &dim])?)?;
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
    std::env::var_os("SWAYSOCK")?;
    let out = std::process::Command::new("swaymsg").args(["-r", "-t", "get_tree"]).output().ok()?;
    window_size_in_tree(&String::from_utf8_lossy(&out.stdout), identifier)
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

/// shortcut: area selection uses slurp's overlay. Native replacement = a wlr-layer-shell
/// overlay surface on every output with our own pointer handling and drawing.
fn slurp(args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("slurp").args(args).output()?;
    if !out.status.success() {
        return Err("selection cancelled".into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Parse slurp's "x,y wxh".
fn parse_geometry(s: &str) -> Result<(i32, i32, i32, i32)> {
    let bad = || format!("bad geometry {s:?}");
    let (pos, size) = s.split_once(' ').ok_or_else(bad)?;
    let (x, y) = pos.split_once(',').ok_or_else(bad)?;
    let (w, h) = size.split_once('x').ok_or_else(bad)?;
    Ok((x.parse()?, y.parse()?, w.parse()?, h.parse()?))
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
    fn parse_slurp_geometry() {
        assert_eq!(super::parse_geometry("-10,20 300x400").unwrap(), (-10, 20, 300, 400));
        assert!(super::parse_geometry("garbage").is_err());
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
