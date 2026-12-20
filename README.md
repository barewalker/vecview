# vecview

A CLI tool that displays documents (SVG / Typst / Markdown / PDF / HTML) in your
terminal **at full vector quality**: every view is drawn afresh from the document at the
current size and zoom, instead of scaling a bitmap made once. PNG and JPEG images open too.

The primary goal is to **keep the live preview of Typst (and Markdown) documents
you edit in nvim entirely inside the terminal**. No browser required — every time
you save, the preview in your terminal updates.

![Editing a Typst document in nvim (left) with vv showing the live preview (right), in herdr](https://raw.githubusercontent.com/barewalker/vecview/main/docs/images/demo.png)

Recent changes are in the
[CHANGELOG](https://github.com/barewalker/vecview/blob/main/CHANGELOG.md).

## What makes it different

Most terminal document/image viewers decode a file to a **fixed-resolution
raster** and hand that bitmap to the terminal — so zooming in just scales a
bitmap and gets blurry. vecview is a **renderer, not a bitmap viewer**:

- **Re-rasterized vector quality.** SVG, Typst and Markdown are re-tessellated with
  `lyon` and re-rendered on the GPU with `wgpu` at the *current* zoom every time, so the
  image stays crisp no matter how far you magnify. PDFs are re-rasterized per viewport
  by `pdfium`, and HTML by [Blitz](https://github.com/DioxusLabs/blitz) (no browser).
- **Typst & Markdown live preview, in-terminal.** Edit in nvim, save, and the
  preview updates — no browser, no separate render step.
- **Multiple output protocols.** Kitty graphics, Sixel, **and the raw Linux
  framebuffer** (`/dev/fb0`). It also works inside tmux and herdr.
- **Search and selectable text** over the rendered image.

## Installation

vecview runs on Linux, including WSL. Native Windows isn't supported yet: on
Windows, install it inside WSL. Native Windows support is planned and tracked in
[#1](https://github.com/barewalker/vecview/issues/1). macOS is untested.

```bash
# Everything included — fetches libpdfium during the build and embeds it
cargo install --locked vecview --features bundled

# Or, if you already have libpdfium installed (or don't need PDF)
cargo install --locked vecview
```

Building needs Rust 1.96 or newer. `--features bundled` needs network access during
the build and adds about 13 MB to the binary. The installed command is **`vv`**.

Prebuilt Linux x86_64 binaries are attached to the
[GitHub Releases](https://github.com/barewalker/vecview/releases) (from 0.3.0 on). They
run on glibc 2.35 or later (Ubuntu 22.04 and later, including WSL) and embed libpdfium:

```bash
chmod +x vv-x86_64-linux-gnu
mv vv-x86_64-linux-gnu ~/.local/bin/vv
```

### Runtime dependencies

| Dependency | Needed for | Notes |
|---|---|---|
| **libpdfium** | PDF, and copy/search in Typst | Embedded by `--features bundled` and in the prebuilt binary; otherwise see [installing libpdfium](https://github.com/barewalker/vecview/blob/main/docs/configuration.md#libpdfium) |
| **typst** 0.12 or newer | `.typ` and `.md` files | Must be on `PATH`. Markdown also fetches the `cmarker` package once |
| **Vulkan driver** (Mesa RADV/ANV, lavapipe, etc.) | SVG, Typst and Markdown | Rendering runs headless on the GPU |

## Usage

```bash
vv doc.typ           # runs `typst watch` and redraws on every save
vv notes.md          # Markdown, rendered through Typst; redraws on every save
vv paper.pdf         # PDF; redraws when the file changes
vv diagram.svg       # SVG
vv report.html       # HTML; redraws when it, its CSS or its images change
vv photo.jpg         # PNG or JPEG

vv --pdf notes.md            # export Typst / Markdown to notes.pdf and exit
vv doc.typ -z 150            # start at 150% zoom
vv doc.typ -b sixel          # force a backend [kitty|tmux|herdr|sixel|framebuffer]
vv --render doc.typ --size 800x1000 -o preview.png   # one page to PNG, no terminal
vv --text doc.typ            # every page's text, each page ending with a form feed
vv --no-follow paper.pdf     # don't let an editor in another pane turn the pages
```

### Keys

| Key | Action |
|---|---|
| `+` / `=` / `-` | Zoom in / out |
| `0` | Reset zoom (fit to view) |
| `w` / `v` | Fit content horizontally / vertically |
| Arrows | Pan when zoomed in |
| `j` / `Space` / `PageDown` | Next page |
| `k` / `PageUp` / `Backspace` | Previous page |
| `h` / `l` | First / last page |
| `/` | Search the document (type, then `Enter`) |
| `n` / `N` | Next / previous match |
| `Esc` | Clear the search |
| `y` | Select and copy text (copy mode) |
| `e` | Export to PDF (Typst / Markdown only) |
| `?` | Show help |
| `q` / `Ctrl-C` | Quit |

Keys can be remapped under `[keys]` in `~/.config/vecview/config.toml`.

## More documentation

- [Usage](https://github.com/barewalker/vecview/blob/main/docs/usage.md) — zoom,
  search, copy mode, HTML, headless rendering, and the nvim / yazi plugins
- [Terminals](https://github.com/barewalker/vecview/blob/main/docs/terminals.md) —
  output backends, tmux, herdr, WSL and the framebuffer
- [Configuration](https://github.com/barewalker/vecview/blob/main/docs/configuration.md)
  — `config.toml`, environment variables and libpdfium
- [Development](https://github.com/barewalker/vecview/blob/main/docs/development.md) —
  architecture, crates, building and testing

## Status

Implemented: display of SVG / Typst / Markdown / PDF / HTML / PNG / JPEG, live redraw
on file changes, Kitty / Sixel / framebuffer output (also under tmux and herdr),
vector-quality zoom, multi-page navigation, search, and text selection and copy.

Not yet supported / known limitations: native Windows (use WSL; see
[#1](https://github.com/barewalker/vecview/issues/1)), faithful rendering of gradients
and clip paths, and the stability of high-frequency image updates on some terminals
(see [Terminals](https://github.com/barewalker/vecview/blob/main/docs/terminals.md)).

## License

Apache License 2.0 — see [LICENSE](LICENSE) for details. Copyright 2026 barewalker.

The prebuilt binaries also contain third-party software; its license notices are in
`THIRD-PARTY-LICENSES.txt`, attached to the same release (from 0.3.0 on).
