# omnishot

One screenshot CLI for X11 and Wayland, capturing natively on both.

## Usage

```
omnishot -d|-m|-s|-w [filename]
omnishot -v | -h
```

| Flag | Captures |
|------|----------|
| `-d` | the whole desktop (all outputs) |
| `-m` | one output, picked with the mouse |
| `-s` | a region, dragged with the mouse |
| `-w` | one window |

Without a filename it writes `screenshot-YYYY-MM-DD-HHMMSS.png` in the current directory, adding
`-1`, `-2`, ... rather than overwrite a shot from the same second. An explicit filename is overwritten.
`-v` prints the version, `-h` the help.

## Backends

- **Wayland** (used when `$WAYLAND_DISPLAY` is set): `ext-image-copy-capture-v1`.
  Needs wlroots >= 0.19 / sway >= 1.11. `-m` and `-s` use a built-in `zwlr_layer_shell_v1` overlay.
  `-w` needs `ext-foreign-toplevel-image-capture-source-v1` (sway, labwc, river, Hyprland, niri;
  not Wayfire) and picks from a window list via `$OMNISHOT_MENU`. Rotated and flipped outputs are
  handled.
- **X11**: core `GetImage` plus RandR. Selection and window picking are built in and drawn live on
  the screen; the shot is taken after the overlay closes, so the overlay never appears in it.

## Environment

| Variable | Default | Meaning |
|----------|---------|---------|
| `OMNISHOT_BORDER` | `#ff5f00` | selection outline, `#rrggbb[aa]` |
| `OMNISHOT_DIM` | `#00000080` | shade over unselected areas (X11: needs a compositing manager) |
| `OMNISHOT_MENU` | `rofi -dmenu -i -format i -p '<prompt>'` | Wayland window menu; reads lines on stdin, prints the index or the line |
| `OMNISHOT_PREFIX` | `screenshot` | prefix for the default filename |

For example, to use wmenu: `OMNISHOT_MENU=wmenu omnishot -w`.

## Limitations

- Wayland: outputs with different scales are not supported by `-d`/`-s`.
- Wayland `-w`: wlroots <= 0.20.2 pads some windows (e.g. Firefox) with black. On sway, omnishot
  crops this using the window size from Sway IPC (`$SWAYSOCK`); elsewhere the padding stays. Fixed in wlroots
  [3513da76](https://gitlab.freedesktop.org/wlroots/wlroots/-/commit/3513da76c42a65b5e1cc70a553461d07f67da119).
- X11: without a compositing manager (picom, xcompmgr, ...) window alpha is ignored, so the border
  is opaque and the shade over unselected areas is left out. The selection stays fully visible
  either way.

## Build

```
cargo build --release
cargo test
```

With [devenv](https://devenv.sh) and direnv, entering the directory provides the Rust toolchain.

### Static binary

No dependency links a C library, so a fully static build works:

```
cargo build --release --target x86_64-unknown-linux-musl
```

Or with glibc instead of musl:

```
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --target x86_64-unknown-linux-gnu
```

`--target` is required for the glibc build; without it `RUSTFLAGS` also applies to build scripts.
It needs the static glibc archives installed (`glibc-static` on Fedora, `glibc.static` on Nix).
Static glibc still loads NSS modules at runtime for hostname lookups, so an X11 `$DISPLAY`
over TCP may need the same glibc version on the target system; musl has no such caveat.

## License

MIT
