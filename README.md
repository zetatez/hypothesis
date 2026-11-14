# Hypothesis

A minimal terminal emulator for Wayland and X11, ported from
[foot](https://codeberg.org/dnkl/foot) and written in Rust. It keeps foot's
terminal-emulation behaviour and drops its server/client daemon, scrollback,
and general runtime configuration files (font settings have a small runtime
file, described below).

## Requirements

- Rust 1.94 or newer (edition 2024; see `rust-version` in `Cargo.toml`).
- A C toolchain and `pkg-config`.
- `libutf8proc`, linked by `build.rs` for UAX #29 grapheme clusters
  (Arch: `utf8proc`; Debian/Ubuntu: `libutf8proc-dev`; Fedora:
  `utf8proc-devel`).
- Wayland client libraries and `libxkbcommon` for the Wayland backend.
- `libxcb` and `libxkbcommon-x11` for the X11 backend (Arch: `libxcb`,
  `libxkbcommon-x11`; Debian/Ubuntu: `libxcb1-dev`,
  `libxkbcommon-x11-dev`). Both backends are compiled into the one binary.
- `libfontconfig` backs the default `fontconfig` Cargo feature
  (locale-aware fallback ranking). It is `dlopen`-ed at runtime, so a missing
  library leaves missing glyphs blank instead of failing at start-up. With
  `--no-default-features` the dependency is dropped and a built-in
  font-directory scan is used instead.

`make deps` checks the required tools. `tic` (ncurses) is optional but needed
to install the terminfo entry.

`Cargo.lock` pins every dependency, so an offline build works once the
registry and build caches are populated: `cargo build --offline`.

## Build

Either entry point builds the same binary:

```sh
make                    # release build -> target/release/hypothesis
cargo build --workspace --release
```

`make DEBUG=1` builds the debug profile to `target/debug/hypothesis`.
`make PIN_TERMINFO=1` bakes the install prefix's terminfo directory into the
binary, so spawned shells get `$TERMINFO` set.

## Install

```sh
make install                        # binary + terminfo, PREFIX=/usr/local
make install PREFIX=$HOME/.local    # unprivileged install
make install DESTDIR=/tmp/stage     # staged install (packaging)
```

`PREFIX`, `BINDIR`, `TERMINFODIR` and `DESTDIR` are honoured by both `install`
and `uninstall`; `uninstall` removes exactly the files `install` writes.

Hypothesis sets `TERM=hypothesis` and ships its own terminfo description,
`terminfo/hypothesis.info`. The entry must be installed for applications to
resolve `TERM=hypothesis`; `make install` compiles it with `tic`. To install
only the entry, without privileges:

```sh
tic -x terminfo/hypothesis.info     # installs to ~/.terminfo
```

Without `tic`, the install step is skipped with a warning and the binary still
works. 24-bit colour also survives inside tmux, since it is answered directly
via XTGETTCAP rather than by the terminfo entry alone.

## Running

```sh
hypothesis                          # start the login shell
hypothesis -- <command> [args...]   # run a command instead
hypothesis --help                   # command-line options
```

`make run` builds and starts it, passing `ARGS` through to the terminal
(`make ARGS="-g 100x30" run`). To run a command instead of the shell, use
`hypothesis -- <command>`: the `--` is required, and a bare trailing command
is rejected rather than silently run as a program.

### Backends

Wayland and X11 are both compiled in and picked at runtime. An explicit
`HYPOTHESIS_BACKEND=wayland` or `HYPOTHESIS_BACKEND=x11` wins; otherwise a
session with `WAYLAND_DISPLAY` uses Wayland and one with only `DISPLAY` uses
X11. With neither variable set, Wayland is tried, so its error names the
missing compositor. `HYPOTHESIS_X11_NO_SHM=1` forces the X11 backend's
non-shared-memory upload path, for servers where MIT-SHM misbehaves.

The X11 backend is a first pass: it uses the X server's own xkb keymap and
implements selections plus OSC 52. It has no drag-and-drop and no cursor-shape
protocol (OSC 22 requests are ignored; the pointer stays a text I-beam). Its
default renderer is EGL + OpenGL ES: glyphs are drawn from one shelf-packed
atlas in a single instanced draw per frame, while the original CPU blitter
(``HYPOTHESIS_GPU=0``) remains the fallback if no GLES 3 context can be created.
Wayland still uses the CPU renderer. Kitty images are composited by the CPU
path, so a frame that shows an image falls back to it too; text frames stay on
the GPU. Its OSC 99 notifications are
fire-and-forget `notify-send` calls without activation or close reporting.
Large clipboard transfers that an owner answers with `INCR` are skipped.

## Configuration

### Compile-time defaults

Most configuration is compile-time, with no parser. Copy the annotated
template and edit it:

```sh
cp config/user.rs.example config/user.rs
make                                # rebuild applies the changes
```

`config/user.rs` is `include!`d by `build.rs`, which emits
`$OUT_DIR/defaults_glue.rs`: a `resolve() -> ConfigDefaults` that returns your
`config()` when the file exists, and `ConfigDefaults::none()` when it does
not. Every field is a compile-time constant. A field left `None` keeps the
built-in default, so an override may list only what it changes and end with
`..ConfigDefaults::none()`. Fields no in-repo code path reads carry
`#[allow(dead_code)]`, which is what lets a partial override type-check.

Command-line arguments still override the matching fields (`-T` title, `-a`
app-id, `-g`/`-W` geometry, `-f` font, `--foreground`/`--background`, `-D`
working directory, `-t` TERM, `-L` login shell).

### Runtime font config

Fonts and font size can also be set without rebuilding, in a plain
`key = value` file. It is read at startup; `#` starts a comment and blank
lines are ignored.

```ini
# ~/.config/hypothesis/config
font = JetBrains Mono, Noto Sans Mono
font-size = 14
font-bold = JetBrains Mono:bold
font-italic = JetBrains Mono:italic
font-bold-italic = JetBrains Mono:bold:italic
```

`font`, `font-bold`, `font-italic` and `font-bold-italic` take the same
comma-separated list as `--font` (the first entry is the primary, the rest are
fallbacks). `font-size` is in points and applies to every list entry that
has no explicit `:size=` or `:pixelsize=`; it also sizes the built-in default
font when no family is configured. Explicit sizes always win, and `_` is
accepted in place of `-` in key names. Unknown keys and malformed values are
reported on stderr per line and skipped, so the rest of the file still
applies.

Without any font configuration the built-in default is 24 device pixels
(st's default `pixelsize=24`), and unsized list entries use that same default.
A `font-size` or an explicit `:size=`/`:pixelsize=` overrides it.

Precedence is built-in defaults, then `config/user.rs`, then this file, then
the command line. The file is `$HYPOTHESIS_CONFIG` when set, otherwise
`$XDG_CONFIG_HOME/hypothesis/config`, otherwise `~/.config/hypothesis/config`;
a missing default file is silently ignored.

Font sizes follow fontconfig/Xft conventions: `:size=` is in points and
`:pixelsize=` is in device pixels. On X11 a point size is resolved at the same
DPI Xft uses (the root window's `Xft.dpi` resource, else the screen's physical
size), so `:size=14` renders at the same physical size as an Xft client such as
st. On Wayland it resolves at 96 dpi and the compositor supplies the scale. An
explicit pixel size is never rescaled.

## Features

The core display is foot's: outline fonts with fallback and emoji, embedded
colour emoji, cell-exact box-drawing and block glyphs, 256-colour and 24-bit
colour, OSC-8 hyperlinks, OSC 52 clipboard with a policy switch, desktop
notifications (OSC 9/777 and the OSC 99 kitty protocol), synchronized updates,
and `modifyOtherKeys` (CSI-27) in full. Device Status Report 0/5 is answered,
which is what Neovim's start-up probe expects -- the same patch the
suckless-st fork carries.

The running feature and incompatibility matrix is
[doc/features.rst](doc/features.rst). The source-level record of differences
from foot is [doc/port.rst](doc/port.rst). Those two files are the reference;
neither table is repeated here.

### Kitty graphics

The kitty graphics protocol is implemented for images and placements.
Supported control keys: `a`, `f`, `t`, `s`, `v`, `c`, `r`, `q`, `m`, `p`,
`x`, `y`, `w`, `h`, `X`, `Y`, `z`, `C`, `U` and `d`. Payloads are chunked with
`m=1` (a chunk may split a Base64 quartet), PNG is accepted as `f=100`, and
raw pixels as `f=24`/`f=32`. `U=1` virtual placements and their `U+10EEEE`
Unicode placeholder cells are rendered, including diacritic runs that omit
repeated row/column/id bytes.

Deliberate limits, all enforced before allocation:

- `o=z` compression and `t=s` shared memory are parsed and answer `ENOTSUP`
  instead of claiming support; animation does too.
- One upload is capped at 64 MiB and resident decoded images at 256 MiB, with
  512 images and 1024 placements; an image edge is capped at 16384 px and its
  area at 67108864 px.
- `t=f`/`t=t` read a regular file only, and refuse anything above 64 MiB or a
  device/FIFO -- a path is chosen by the program on the PTY.

## Known limitations

- No scrollback: only the on-screen grid is kept, so there is no paging back,
  scrollback search, or reflow on scroll. Use a multiplexer such as tmux.
- No sixel images (the kitty protocol covers inline images).
- The kitty and CSI-u keyboard protocols are not ported; `modifyOtherKeys`
  covers most of what applications need.
- No IME preedit, no URL auto-detection (OSC-8 hyperlinks are supported), no
  foot server/client daemon, and no general runtime configuration file (the
  font-only file described under Configuration is the exception).

Each of these is recorded with its rationale in
[doc/features.rst](doc/features.rst) and [doc/port.rst](doc/port.rst).

## Patches

This tree ports the user's `suckless-st` fork rather than upstream st. Of the
fork's `patches/`:

- `kitty graphics` (`kittygfx.c`) is ported: the protocol state machine in
  `src/terminal/kitty_gfx.rs` follows the fork's structure, composited by the
  CPU renderer instead of XRender (a frame with a visible image uses the CPU
  path even when the GPU renderer is active).
- DSR 0/5 (the fork's Neovim-compatibility commit) is ported in
  `src/terminal/csi.rs`.

Not ported, with reasons:

- `st-focus` sets per-window background opacity (`alpha`/`alphaUnfocused`).
  Transparency is a compositor concern on Wayland, and this terminal has no
  alpha configuration.
- `st-meta-vim-full` adds an X11 keymap and a modal `normalMode` state
  machine. Input goes through `xkbcommon` here, and no modal layer exists.
- `st-rightclickpaste` pastes the primary selection on button 3. In
  Hypothesis, button 3 extends the current selection instead (a drag then
  grows it), so the two cannot coexist.

## Tests

```sh
make test_all        # tests + every check, font-gated tests required
make check_all       # ASCII, doc width, fmt, clippy, feature matrix
cargo test --workspace
```

`make test_all` exports `HYPOTHESIS_REQUIRE_FONT=1`, so a missing font fails
rather than silently skipping glyph-gated tests. The current baseline is 622
passed, 0 failed, 5 ignored.

### Make targets and variables

`make help` lists every target. The commonly used variables are:

| Variable | Meaning |
| --- | --- |
| `DEBUG=1` | build the debug profile instead of release |
| `CARGO=...` | cargo executable (default `cargo`) |
| `TARGET_DIR=...` | build output directory (default `target`) |
| `LOCKED=1` | pass `--locked` to cargo |
| `FEATURES=...` | Cargo features to enable |
| `NO_DEFAULT_FEATURES=1` | drop the Cargo.toml default features |
| `PREFIX=...` | install prefix (default `/usr/local`) |
| `TERMINFODIR=...` | terminfo install directory |
| `PIN_TERMINFO=1` | bake `TERMINFODIR` into the binary |
| `ARGS="..."` | arguments for `make run` |

A gitignored `.env` can set any of them persistently.

## Credits

Hypothesis is a port of [foot](https://codeberg.org/dnkl/foot) (GPL-3.0);
full credit for the design and terminal-emulation logic goes to its authors.
This repository's own code is MIT licensed ([LICENSE](LICENSE)), and
[doc/port.rst](doc/port.rst) records, item by item, where behaviour differs
from foot and why. Fixes are offered upstream to foot case by case.