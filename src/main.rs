//! omnishot: one screenshot CLI, native capture on X11 and Wayland.
//! Usage: omnishot -d|-m|-s|-w [filename]
mod wayland;
mod x11;

use std::io::Write;
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Overlay colours, from $OMNISHOT_BORDER and $OMNISHOT_DIM as slurp-style #rrggbb[aa].
pub struct Colors {
    pub border: [u8; 4],
    pub dim: [u8; 4],
}

impl Colors {
    fn from_env() -> Result<Colors> {
        let get = |var: &str, default: &str| -> Result<[u8; 4]> {
            let v = std::env::var(var).unwrap_or_else(|_| default.into());
            parse_color(&v).ok_or_else(|| format!("{var}: expected #rrggbb or #rrggbbaa, got {v:?}").into())
        };
        Ok(Colors { border: get("OMNISHOT_BORDER", "#ff5f00")?, dim: get("OMNISHOT_DIM", "#00000080")? })
    }
}

/// "#rrggbb" (opaque) or "#rrggbbaa" -> [r, g, b, a].
fn parse_color(s: &str) -> Option<[u8; 4]> {
    let hex = s.strip_prefix('#')?;
    if !matches!(hex.len(), 6 | 8) || !hex.is_ascii() {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?, if hex.len() == 8 { byte(6)? } else { 0xff }])
}

#[derive(Clone, Copy)]
pub enum Mode {
    Desktop,
    Monitor,
    Selection,
    Window,
}

/// Tightly packed RGBA8.
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn new(w: u32, h: u32) -> Self {
        Image { w, h, rgba: vec![0; (w * h * 4) as usize] }
    }

    /// From little-endian 32bpp XRGB/ARGB (BGRA byte order), the common format on both X11 and wl_shm.
    pub fn from_bgrx(w: u32, h: u32, stride: usize, data: &[u8]) -> Self {
        let mut img = Image::new(w, h);
        for y in 0..h as usize {
            let row = &data[y * stride..][..w as usize * 4];
            let out = &mut img.rgba[y * w as usize * 4..][..w as usize * 4];
            for (dst, src) in out.as_chunks_mut::<4>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                dst.copy_from_slice(&[src[2], src[1], src[0], 0xff]);
            }
        }
        img
    }

    /// Copy `src` into self with its top-left at (x, y), clipped to self.
    pub fn blit(&mut self, src: &Image, x: i32, y: i32) {
        for sy in 0..src.h as i32 {
            let dy = y + sy;
            if dy < 0 || dy >= self.h as i32 {
                continue;
            }
            let x0 = x.max(0);
            let x1 = (x + src.w as i32).min(self.w as i32);
            if x0 >= x1 {
                continue;
            }
            let s = ((sy * src.w as i32 + (x0 - x)) * 4) as usize;
            let d = ((dy * self.w as i32 + x0) * 4) as usize;
            let n = ((x1 - x0) * 4) as usize;
            self.rgba[d..d + n].copy_from_slice(&src.rgba[s..s + n]);
        }
    }

    fn save(&self, file: std::fs::File) -> Result<()> {
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), self.w, self.h);
        enc.set_color(png::ColorType::Rgba);
        enc.write_header()?.write_image_data(&self.rgba)?;
        Ok(())
    }
}

/// Let the user pick one line via $OMNISHOT_MENU (default `rofi -dmenu`). Returns the index.
pub fn choose(prompt: &str, items: &[String]) -> Result<usize> {
    if items.len() == 1 {
        return Ok(0);
    }
    let menu = std::env::var("OMNISHOT_MENU").unwrap_or_else(|_| format!("rofi -dmenu -i -format i -p '{prompt}'"));
    let mut child = Command::new("sh").args(["-c", &menu]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    child.stdin.take().unwrap().write_all(menu_lines(items).as_bytes())?;
    let out = child.wait_with_output()?;
    if out.status.code() == Some(127) {
        return Err(format!("menu command not found: {menu}; install rofi or set OMNISHOT_MENU").into());
    }
    parse_pick(&String::from_utf8_lossy(&out.stdout), items.len()).ok_or_else(|| "nothing selected".into())
}

/// One numbered line per item, so duplicate labels stay distinct and a newline can't shift rows.
fn menu_lines(items: &[String]) -> String {
    items.iter().enumerate().map(|(i, s)| format!("{i} {}\n", s.replace(['\n', '\r'], " "))).collect()
}

/// rofi `-format i` prints the index; other menus print the numbered line. Both start with the number.
fn parse_pick(pick: &str, n: usize) -> Option<usize> {
    pick.split_whitespace().next()?.parse().ok().filter(|&i| i < n)
}

/// Local time as `YYYY-MM-DD-HHMMSS`.
fn timestamp() -> Result<String> {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
        return Err("localtime_r failed".into());
    }
    Ok(format!(
        "{:04}-{:02}-{:02}-{:02}{:02}{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
    ))
}

fn usage(code: i32) -> ! {
    eprintln!(
        "Usage: omnishot [options] [filename]\n\n\
         Options:\n  -d  Capture the full desktop\n  -m  Capture an output\n  \
         -s  Capture a selection\n  -w  Capture a window\n  -v  Print the version and exit\n  -h  Show this message and exit\n\n\
         Environment:\n  OMNISHOT_BORDER  selection outline, #rrggbb[aa] (default #ff5f00)\n  \
         OMNISHOT_DIM     shade over unselected areas, #rrggbb[aa] (default #00000080)\n  \
         OMNISHOT_MENU    Wayland window menu command (default rofi -dmenu)\n  \
         OMNISHOT_PREFIX  default filename prefix (default screenshot)"
    );
    std::process::exit(code)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = match args.first().map(String::as_str) {
        Some("-d") => Mode::Desktop,
        Some("-m") => Mode::Monitor,
        Some("-s") => Mode::Selection,
        Some("-w") => Mode::Window,
        Some("-v") => {
            println!("omnishot {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("-h") => usage(0),
        _ => usage(1),
    };
    if args.len() > 2 || args.get(1).is_some_and(|p| p.starts_with('-')) {
        usage(1);
    }

    let colors = Colors::from_env()?;
    let img = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        wayland::capture(mode, &colors)?
    } else {
        x11::capture(mode, &colors)?
    };

    let file = match args.get(1) {
        Some(p) => std::fs::File::create(p)?,
        None => {
            let prefix = std::env::var("OMNISHOT_PREFIX").unwrap_or_else(|_| "screenshot".into());
            let base = format!("{prefix}-{}", timestamp()?);
            // Never overwrite an earlier shot from the same second: add -1, -2, ...
            let mut n = 0;
            loop {
                let path = if n == 0 { format!("{base}.png") } else { format!("{base}-{n}.png") };
                match std::fs::File::create_new(&path) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                    r => break r?,
                }
            }
        }
    };
    img.save(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgrx_to_rgba_respects_stride() {
        // 1x2 image, stride 8 (4 bytes padding per row)
        let data = [1, 2, 3, 0, 9, 9, 9, 9, 4, 5, 6, 0, 9, 9, 9, 9];
        let img = Image::from_bgrx(1, 2, 8, &data);
        assert_eq!(img.rgba, [3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn colors_parse() {
        assert_eq!(parse_color("#ff5f00"), Some([0xff, 0x5f, 0, 0xff]));
        assert_eq!(parse_color("#00000080"), Some([0, 0, 0, 0x80]));
        assert_eq!(parse_color("ff5f00"), None);
        assert_eq!(parse_color("#ff5f0"), None);
        assert_eq!(parse_color("#gg0000"), None);
        assert_eq!(parse_color("#ééé"), None);
    }

    #[test]
    fn menu_pick_survives_duplicates_and_newlines() {
        let items = ["a: x".to_string(), "a: x".into(), "b: two\nlines".into()];
        assert_eq!(menu_lines(&items), "0 a: x\n1 a: x\n2 b: two lines\n");
        assert_eq!(parse_pick("1\n", 3), Some(1)); // rofi -format i
        assert_eq!(parse_pick("1 a: x\n", 3), Some(1)); // menus that echo the line
        assert_eq!(parse_pick("3", 3), None);
        assert_eq!(parse_pick("", 3), None);
    }

    #[test]
    fn blit_clips() {
        let mut dst = Image::new(2, 2);
        let src = Image { w: 2, h: 2, rgba: vec![7; 16] };
        dst.blit(&src, 1, -1);
        // only dst (1,0) is covered
        assert_eq!(dst.rgba, [0, 0, 0, 0, 7, 7, 7, 7, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn timestamp_format() {
        let s = timestamp().unwrap();
        let b = s.as_bytes();
        assert_eq!(b.len(), 17, "got {s:?}");
        for (i, &c) in b.iter().enumerate() {
            if matches!(i, 4 | 7 | 10) {
                assert_eq!(c, b'-', "got {s:?}");
            } else {
                assert!(c.is_ascii_digit(), "got {s:?}");
            }
        }
    }
}
