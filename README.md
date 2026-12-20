# vecview

A CLI tool that displays documents (SVG / Typst / Markdown / PDF / HTML) in your
terminal **at full vector quality, without rasterizing**. SVG and Typst are
tessellated with `lyon` and rendered by `wgpu` (GPU), with anti-aliasing performed
freshly at the current display resolution every time — so zooming in never
degrades the image. Markdown is rendered through Typst (via the `cmarker` package)
so it gets the same vector quality. PDFs are rasterized directly by `pdfium`,
and HTML is laid out in-process by [Blitz](https://github.com/DioxusLabs/blitz), no
browser needed. PNG and JPEG images open too.

The primary goal is to **keep the live preview of Typst (and Markdown) documents
you edit in nvim entirely inside the terminal**. No browser required — every time
you save, the preview in your terminal updates.

Recent changes are in the
[CHANGELOG](https://github.com/barewalker/vecview/blob/main/CHANGELOG.md).

## What makes it different

Most terminal document/image viewers decode a file to a **fixed-resolution
raster** and hand that bitmap to the terminal — so zooming in just scales a
bitmap and gets blurry. vecview is a **renderer, not a bitmap viewer**:

- **Re-rasterized vector quality.** SVG/Typst/Markdown are re-tessellated and
  re-rendered (GPU, MSAA + supersampling) at the *current* zoom every time, so the
  image stays crisp no matter how far you magnify. PDFs are re-rasterized per
  viewport by pdfium for the same effect, and HTML by Blitz.
- **Typst & Markdown live preview, in-terminal.** Edit in nvim, save, and the
  preview updates — no browser, no separate render step. Terminal-completed Typst
  live preview is essentially unique to vecview.
- **Multiple output protocols.** Kitty graphics, Sixel, **and the raw Linux
  framebuffer** (`/dev/fb0`, native resolution) — not kitty-graphics-only like
  most alternatives.
- **Selectable text** over the rendered image (copy mode), via the PDF text layer.

## Installation

vecview runs on Linux, including WSL. Native Windows isn't supported yet: on
Windows, install it inside WSL (see [Using it on WSL](#using-it-on-wsl-windows-terminal)).
Native Windows support is planned and tracked in
[#1](https://github.com/barewalker/vecview/issues/1). macOS is untested.

Install from [crates.io](https://crates.io/crates/vecview) with cargo:

```bash
# Everything included — fetches libpdfium during the build and embeds it
cargo install vecview --features bundled

# Or, if you already have libpdfium installed (or don't need PDF)
cargo install vecview
```

Building needs Rust 1.96 or newer (`rustup update` if yours is older).

`--features bundled` is the one-command route: nothing else to download, and PDF
works out of the box. It isn't the default because it needs network access *during
the build* (which would break offline and air-gapped builds) and adds about 13 MB to
the binary. See [runtime dependencies](#runtime-dependencies) if you'd
rather supply the library yourself.

Other options:

```bash
# Latest from GitHub
cargo install --git https://github.com/barewalker/vecview

# From a local clone
cargo install --path crates/vecview
# or: cargo build --release  →  target/release/vv
```

Prebuilt Linux x86_64 binaries are attached to the
[GitHub Releases](https://github.com/barewalker/vecview/releases) (from 0.3.0
on). They are built against glibc 2.35, so they run on Ubuntu 22.04 and later, including
WSL, and they embed libpdfium. If you'd rather not build it yourself:

```bash
chmod +x vv-x86_64-linux-gnu
mv vv-x86_64-linux-gnu ~/.local/bin/vv
```

The installed command is **`vv`** (the project's full name is vecview).

Whichever way you install, the runtime dependencies below still have to be present.

### Runtime dependencies

| Dependency | Purpose | Notes |
|---|---|---|
| **libpdfium** (`libpdfium.so` / `.dylib` / `.dll`) | PDF rendering and the text layer for Typst/PDF | Required for PDF. Supplied automatically by `--features bundled`; otherwise install it yourself (below) |
| **typst** | Live preview of `.typ` and `.md` files | Needed for `.typ`/`.md`. Must be on `PATH`. Markdown also uses the `cmarker` package (auto-fetched on first use; needs network once) |
| **Vulkan driver** (Mesa RADV/ANV, etc.) | GPU rendering of SVG/Typst | Required for headless wgpu rendering |

Prebuilt libpdfium binaries are available from
[bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases)
(some distributions package it too — on Arch, `pdfium-binaries` from the AUR).

`vv` looks for the library at `$VECVIEW_PDFIUM_LIB`, then `~/.local/lib/libpdfium.so`,
then the system library paths, so dropping it in your home directory is enough — no
`LD_LIBRARY_PATH` needed:

```bash
mkdir -p ~/.local/lib
# unpack the release archive, then:
mv lib/libpdfium.so ~/.local/lib/
```

## Usage

```bash
vv <FILE>            # SVG / Typst (.typ) / Markdown (.md) / PDF / HTML / PNG / JPEG
vv doc.typ           # spawns `typst watch` internally and live-redraws on every save
vv notes.md          # render Markdown via Typst (cmarker); live-redraws on every save
vv paper.pdf         # display a PDF (watches the file for changes and redraws)
vv diagram.svg       # display an SVG (also usable as a general-purpose SVG viewer)
vv report.html       # display an HTML file; redraws when it, its CSS or its images change
vv photo.jpg         # display a PNG or JPEG image

# Export Typst / Markdown to PDF (no display), then exit
vv --pdf notes.md            # -> notes.pdf  (or `-o out.pdf` for a custom path)

# Options
vv doc.typ -z 150            # initial zoom 150%
vv doc.typ -s 2              # supersampling factor (default 1)
vv doc.typ -b sixel          # force a backend [kitty|tmux|sixel|framebuffer]
```

### HTML

HTML is laid out at a fixed width (900 CSS pixels; set `VECVIEW_HTML_WIDTH` to change
it) and split into A4-shaped pages, breaking between lines rather than through them.
Zooming re-renders the text at the new size, and copy mode works.

It is meant for documents such as reports and generated manuals, not as a browser:

- **JavaScript is not run.** Content a page builds with a script (interactive charts,
  3D views, `<canvas>`) does not appear.
- **Nothing is fetched from the network.** Only local files and `data:` URLs are loaded,
  so web fonts, stylesheets and images with an `http(s)` address are left out.

To set your own defaults, put a stylesheet at `~/.config/vecview/html.css` (next to
[`config.toml`](#configuration-file)). It applies to every HTML file, but anything the
page itself specifies wins, so plain pages take on your style and designed ones keep
theirs. Mark a declaration `!important` to override the page as well. Edits show up
immediately. `@import` and relative `url()` are not supported in this file.

```css
body { font-family: "Noto Sans JP", sans-serif; line-height: 1.8; margin: 40px; }
table { border-collapse: collapse; }
th, td { border: 1px solid #999; padding: 4px 12px; }
```

Text uses the fonts installed on your system, found through `libfontconfig` (present on
practically every desktop Linux; `apt install fontconfig` adds it to a minimal one).

HTML support accounts for most of the build time and about half of the binary. To leave
it out, build with `--no-default-features`.

### Headless rendering (`--render`)

A mode that renders a single page to a PNG and exits, with no terminal and no
interaction. It's the foundation for editor/file-manager integrations (the yazi
previewer and the nvim plugin) that just need to "produce one image at a given
size." The render path is the same as normal display (PDF = pdfium,
SVG/Typst = wgpu, HTML = Blitz).

```bash
vv --render doc.typ --size 800x1000 -o preview.png   # output page 1 as PNG
vv --render paper.pdf --size 700x900 --page 3 -o -    # send page 3 to stdout
```

| Flag | Description |
|---|---|
| `--render` | Enable headless render mode |
| `--size WxH` | Output pixel size (required) |
| `--page N` | Page to render (1-based, default 1) |
| `-o, --output` | Output PNG path. `-` for stdout (default `-`) |
| `-z, --zoom` | Zoom % (shared with normal display) |

### Key bindings (interactive mode, when launched on a TTY)

| Key | Action |
|---|---|
| `+` / `=` | Zoom in |
| `-` | Zoom out |
| `0` | Reset zoom (fit to view) |
| `w` / `v` | Fit content horizontally / vertically |
| Arrows | Pan (move the visible region when zoomed in) |
| `j` / `Space` / `PageDown` | Next page |
| `k` / `PageUp` / `Backspace` | Previous page |
| `h` / `l` | First / last page |
| Mouse wheel | Page navigation (down = next / up = previous) |
| `/` | Search the document (type, then `Enter`) |
| `n` / `N` | Next / previous match |
| `Esc` | Clear the search |
| `y` | Enter text selection (copy mode) |
| `e` | Export to PDF (Typst / Markdown only) → `<file>.pdf` |
| `?` | Show help |
| `q` / `Ctrl-C` | Quit |

Keys can be remapped under `[keys]` in `config.toml` (the `?` help shows the path).

Zoom is anchored to the whole-page fit view (100%) and lets you **magnify part of
the page**. When zoomed in, rather than scaling up a cached image, the viewport
is **re-tessellated and re-rendered at that resolution**, so the image never
degrades no matter how far you zoom in (for PDFs, pdfium re-rasterizes the
viewport equivalently). Use the arrows to pan the magnified region. Multi-page
documents can be browsed with the page-navigation keys.

#### Search

Press `/`, type, and press `Enter` to search the whole document. Every match on the page is
highlighted, the current one in orange, and the bottom line shows its number (`3/12`). `n` and
`N` move to the next and previous match, across pages and zooming in to it if needed; `Esc`
clears the search. Case is ignored, and a phrase that wraps onto the next line is still found
(Japanese and Chinese lines join without a space).

Search uses the same text as copy mode, so it works for PDF, Typst, Markdown and HTML, but not
for a standalone SVG, images, or a PDF that holds its text as pictures. A PDF or HTML file is
searched in the background, a page at a time. For Typst and Markdown, saving the file marks the
matches as out of date instead of searching again at once, which would hold up the preview; press
`n` to search the new version. If you've bound `n` to something else under `[keys]`, that binding
still applies whenever no search is active.

#### Text selection and copy (copy mode)

Press `y` (or drag with the mouse) to select text and copy it to the clipboard.
Because the output is an image, **the terminal's native text selection does not
work**, so vecview provides a dedicated copy mode.

| Key | Action |
|---|---|
| `h` `j` `k` `l` / arrows | Move the caret (by character / line) |
| `0` / `$` | Start / end of line |
| `g` / `G` | Start / end of document |
| `Space` | Begin / clear selection |
| `Enter` / `y` | Copy and exit |
| `Esc` / `q` | Cancel |
| Mouse drag | Select a range; releasing copies it |

Copy uses **OSC 52**, so it's independent of X11/Wayland and lands in the host's
clipboard even over SSH or tmux (tmux requires `allow-passthrough on`).

Supported formats: **PDF** has a text layer natively. **Typst** is displayed as
SVG (vector quality), and when you enter copy mode the same `.typ` is also
compiled to PDF in the background, whose glyphs and coordinates drive the
selection (Typst's SVG turns glyphs into paths and carries no text). **Markdown** works
the same way, and **HTML** text can be selected as well. A standalone `.svg` and images
have no text layer, so copy mode is unavailable there.

### Editor / file-manager integration (yazi / nvim)

Integration plugins built on top of `vv --render` (headless PNG output) are
bundled in this repository.

- **[examples/nvim](examples/nvim/)** — `vv.nvim`. Shows a live preview of
  SVG / Typst / PDF inside Neovim (pure Lua, no third-party dependencies, Kitty
  graphics). Display a `.typ` in a separate window with `:VV` and have it redraw
  on every save. **Writing papers and documents stays entirely inside nvim.**
- **[examples/yazi](examples/yazi/)** — `vv.yazi`. A previewer that shows
  SVG / Typst / PDF in yazi's preview pane. Especially useful because **Typst
  can't be viewed in yazi alone**.

You don't have to use either plugin — you can just launch `vv doc.typ` in a
separate tmux pane and place it side by side (the preview updates every time you
save `doc.typ` in nvim; no plugin needed).

## Output backends

| Backend | Target terminals | Notes |
|---|---|---|
| `kitty` | Ghostty / kitty / WezTerm | Kitty Graphics Protocol (direct RGBA transfer) |
| `kitty (tmux placeholder)` | The above terminals inside tmux | Unicode placeholders + DCS passthrough to position correctly within the pane |
| `sixel` | Sixel-capable terminals (Windows Terminal / xterm / foot / mlterm, etc.) | For terminals without Kitty support. Reduced to 256 colors |
| `sixel (tmux passthrough / native)` | Sixel terminals inside tmux | Native if tmux supports sixel, otherwise passthrough |
| `framebuffer` | Linux bare TTY / embedded | Draws directly to `/dev/fb0`. Vector quality shines at native resolution |

The backend is chosen automatically at startup from environment variables and TTY
state. You can also force it with `--backend` (or `VECVIEW_BACKEND`).

### Using it under tmux

To pass Kitty / Sixel graphics through tmux, enable passthrough:

```tmux
set -g allow-passthrough on
```

To use tmux's native Sixel support, make tmux aware that your terminal supports
sixel:

```tmux
set -as terminal-features '*:sixel'
```

### Using it on WSL (Windows Terminal)

Windows Terminal 1.22 or later shows Sixel, and vv picks it automatically there
(`WT_SESSION` is passed into WSL). The prebuilt binary runs on a stock Ubuntu 24.04 WSL
install: Ubuntu ships Mesa's software Vulkan driver (lavapipe), so no GPU setup is
needed. If you see `failed to acquire a GPU adapter`, install it with
`sudo apt install mesa-vulkan-drivers`.

Typst under WSL only sees the Linux fonts, so Japanese and other CJK text shows as
boxes until you install some:

```bash
sudo apt install fonts-noto-cjk
```

Pointing typst at the Windows fonts (`export TYPST_FONT_PATHS=/mnt/c/Windows/Fonts`)
works too, but reading them across the Windows drive adds several seconds to every
start.

Keep the files you preview in the Linux filesystem (e.g. under `~`). Live reload relies
on inotify, which doesn't report changes that Windows programs make under `/mnt/c`, and
`typst watch` misses edits there even when they come from WSL.

### Configuration file

`config.toml` holds your standing preferences, so you don't have to export
environment variables from a shell rc. Its path is `VECVIEW_CONFIG` >
`$XDG_CONFIG_HOME/vecview/config.toml` > `~/.config/vecview/config.toml`, and
it's optional — without it everything falls back to the defaults below.

```toml
[terminal]
cell_px = "14x30"      # only consulted when the terminal doesn't report its pixel size

[render]
scale = 2
aa_ss = 3

[keys]
next_page = ["n", "space"]
```

**Precedence: CLI argument > environment variable > config file > built-in
default.** The environment ranks above the file because it carries per-run
context — SSH, tmux and a terminal multiplexer each need a different cell size
and frame interval, and a shell wrapper that detects this at launch has to be
able to override the standing preference. (An environment variable set to the
empty string counts as unset, so a wrapper can pass `VECVIEW_CELL_PX=""` to mean
"auto-detect" without masking the config file.)

Unknown sections and keys are reported on stderr rather than silently ignored,
so a typo is visible. `VECVIEW_PROBE=1` prints the config path, whether it
loaded, and the effective settings after the file has been folded in.

### Environment variables

Each variable below has a matching config key, shown in the third column.

| Variable | Default | Config key | Description |
|---|---|---|---|
| `VECVIEW_BACKEND` | auto-detect | `render.backend` | Force a backend `[kitty\|tmux\|sixel\|framebuffer]` |
| `VECVIEW_AA_SS` | `2` | `render.aa_ss` | Internal supersampling for SVG/Typst/Markdown anti-aliasing (1..=4). The scene is rendered at this multiple and downsampled back, sharpening text/curve edges **without** enlarging the transferred image. `1` disables it (faster, but jaggier). Independent of `-s` |
| `VECVIEW_MD_PAGE` | `a4` | `render.md_page` | Page geometry for Markdown. A typst paper name (e.g. `a4`, `us-letter`) paginates long documents into pages you flip with `j`/`k`; `auto` makes one continuous (scroll-only) page |
| `VECVIEW_HTML_WIDTH` | `900` | `render.html_width` | Layout width for HTML in CSS pixels (200–4000). Smaller makes the text larger on screen |
| `VECVIEW_SCALE` | `1` | `render.scale` | Transfer-resolution supersampling factor (1..=4). Also settable with `-s`. Sends a larger image for the terminal to downscale; sharper but transfer size grows with the square of the factor (can destabilize tmux/sixel) |
| `VECVIEW_PDFIUM_LIB` | auto | `render.pdfium_lib` | Explicit path to `libpdfium.so`. Searched at `~/.local/lib/libpdfium.so` then the system paths if unset |
| `VECVIEW_CELL_PX` | auto | `terminal.cell_px` | Manual override of the terminal cell size `WxH`. Normally auto-detected (`TIOCGWINSZ`, or a `CSI 16t` query that works through tmux); set this only if detection is wrong or unavailable |
| `VECVIEW_MIN_FRAME_MS` | `200` (over tmux) / `80` (direct) | `terminal.min_frame_ms` | Minimum interval (ms) between image transfers during continuous input. Smaller is smoother but becomes unstable if it outruns the terminal |
| `VECVIEW_REDRAW_MS` | `1000` | `terminal.redraw_ms` | Resend interval (ms) to restore tmux passthrough sixel after a tmux redraw |
| `VECVIEW_VIS_POLL_MS` | `0` (off) | `terminal.vis_poll_ms` | Interval (ms) for polling tmux window visibility (kitty placeholder path). Off by default because each tick spawns a `tmux` subprocess that makes tmux refresh the client — pinning a CPU core even while idle. Set `>0` only if you want the image cleared when switching tmux windows and your terminal tolerates the redraw |
| `VECVIEW_SIXEL_NATIVE` | off | `terminal.sixel_native` | `1` to attempt tmux native sixel (requires sixel in `client_termfeatures`) |
| `VECVIEW_PROBE` | off | — | `1` to print the size reported by the terminal and the render resolution, then exit (for resolution debugging) |

> Note: over tmux, the terminal protocol means some terminals handle
> high-frequency image updates poorly with Kitty / Sixel. If rapid zoom/pan
> garbles the display or destabilizes the terminal, keeping `VECVIEW_SCALE=1`
> (the default) plus a larger `VECVIEW_MIN_FRAME_MS` (e.g. `300`) stabilizes it.

### Using the framebuffer

- Run it on a bare TTY (a console such as `Ctrl+Alt+F3`). It can't display inside
  a GUI session because the compositor owns the screen.
- Read/write permission on `/dev/fb0` is required (e.g. the `video` group).

## Architecture

```
.md  ──(cmarker wrapper)──┐
.typ ──(typst watch)──────┤
                          ├─> SVG ──usvg──> vector tree ──lyon──> mesh
.svg ─────────────────────┘                                       │
                                                                  ▼
                            wgpu (offscreen · MSAA · display resolution)──> RGBA
.pdf ──pdfium──(viewport re-rasterize)────────────────────────────> RGBA
.html ──Blitz──(viewport re-rasterize, CPU)───────────────────────> RGBA
.png .jpg ──(viewport resample)───────────────────────────────────> RGBA
                                                              │
                          ┌──────────────────────┬────────────┴─────────┐
                          ▼                       ▼                      ▼
                Kitty Graphics Protocol         Sixel            direct draw to /dev/fb0
```

Crate layout (Cargo workspace):

| Crate | Role |
|---|---|
| `vecview` | CLI entry point. Spawns `typst watch`, watches files, runs the live redraw loop. Also opens HTML and images |
| `vecview-core` | Format-agnostic abstractions (`Document` / `OutputBackend` / `Page` / `PathData`) |
| `vecview-svg` | Parses SVG with `usvg` and converts it to a `Page` (preserving curve information) |
| `vecview-renderer` | `lyon` tessellation + headless `wgpu` rendering + RGBA readback |
| `vecview-pdf` | Direct PDF rasterization and text-layer extraction via `pdfium` |
| `vecview-output` | Backend detection and the Kitty / Sixel / Framebuffer implementations |

## Building and testing

```bash
cargo build
cargo test                 # smoke tests for blit conversion, aspect calc, GPU rendering, etc.
cargo clippy --all-targets
```

Headless GPU rendering requires a Vulkan driver (Mesa RADV/ANV, etc.).

## Status and roadmap

Implemented: display of SVG / Typst / Markdown / PDF / HTML / PNG / JPEG, live redraw on file changes, Kitty
(+ tmux placeholder) / Sixel (+ tmux) / Framebuffer output, high-resolution
vector-quality rendering, interactive zoom and multi-page navigation, text
selection and copy, document search, correct placement within a tmux pane, and handling of window
switching and multiple instances.

Not yet supported / known limitations: native Windows (use WSL; see
[#1](https://github.com/barewalker/vecview/issues/1)), faithful rendering of gradients and clip
paths, and the stability of high-frequency image updates on some terminals
(mitigated by the environment variables above). Framebuffer output has been
verified on one machine (amdgpu, 3840x2160, 32bpp); other pixel formats are
untested.

## License

Apache License 2.0 — see [LICENSE](LICENSE) for details. Copyright 2026 barewalker.

The prebuilt binaries also contain third-party software; its license notices are in
`THIRD-PARTY-LICENSES.txt`, attached to the same release (from 0.3.0 on).
