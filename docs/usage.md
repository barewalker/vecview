# Usage

The command is `vv`. Run `vv --help` for every option, and press `?` inside vv for the
keys. The [README](../README.md) has the short version.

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
vv doc.typ -b sixel          # force a backend [kitty|tmux|herdr|sixel|framebuffer]
```

Markdown is rendered through Typst with the
[cmarker](https://typst.app/universe/package/cmarker) package, so it gets the same vector
quality. The page size is A4 by default; see `VECVIEW_MD_PAGE` in
[Configuration](configuration.md#environment-variables).

## Zoom and pages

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
| `e` | Export to PDF (Typst / Markdown only) → `<file>.pdf` |
| `?` | Show help |
| `q` / `Ctrl-C` | Quit |

Keys can be remapped under `[keys]` in `config.toml` (the `?` help shows the path).

Zoom is anchored to the whole-page fit view (100%) and lets you **magnify part of
the page**. When zoomed in, rather than scaling up a cached image, the viewport
is **re-tessellated and re-rendered at that resolution**, so the image never
degrades no matter how far you zoom in (for PDFs, pdfium re-rasterizes the
viewport equivalently). Use the arrows to pan the magnified region.

## Search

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

## Text selection and copy (copy mode)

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

## HTML

HTML is laid out at a fixed width (900 CSS pixels; set `VECVIEW_HTML_WIDTH` to change
it) and split into A4-shaped pages, breaking between lines rather than through them.
Zooming re-renders the text at the new size, and copy mode works.

It is meant for documents such as reports and generated manuals, not as a browser:

- **JavaScript is not run.** Content a page builds with a script (interactive charts,
  3D views, `<canvas>`) does not appear.
- **Nothing is fetched from the network.** Only local files and `data:` URLs are loaded,
  so web fonts, stylesheets and images with an `http(s)` address are left out.

To set your own defaults, put a stylesheet at `~/.config/vecview/html.css` (next to
[`config.toml`](configuration.md)). It applies to every HTML file, but anything the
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

## Headless rendering (`--render`)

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

### Page text (`--text`)

`vv --text <file>` prints the text of every page of a PDF, Typst or Markdown
document to stdout and exits. Each page ends with a form feed (`\f`), so the
number of form feeds is the page count. Lines are joined the same way search
joins them: a line break is a space between words and nothing between two
Japanese or Chinese characters. The nvim plugin uses it to find the page that
holds the text under the cursor.

### Turning pages from another program (control socket)

An interactive vv listens on a socket named after the file it shows, so an
editor in another pane — of any multiplexer or terminal, or in another terminal
window — can find it from the file alone and keep it on the page being edited.
Both must run on the same machine as the same user.

- Socket: `$XDG_RUNTIME_DIR/vecview/<hash>.sock`, or
  `${TMPDIR:-/tmp}/vecview-$USER/<hash>.sock` without `XDG_RUNTIME_DIR`. The
  directory is private to the user (mode 700).
- On Windows, a named pipe instead: `\\.\pipe\vecview-<USERNAME>-<hash>`. Only
  the user can write to it. The first vv on a file keeps it.
- `<hash>`: the 32-bit FNV-1a hash of the file's canonical (symlink-free)
  absolute path in UTF-8 (on Windows as `C:\dir\file`, without `\\?\`), as 8
  lowercase hex digits.
- Protocol: lines of text. `page N` shows page N (1-based; past the end shows
  the last page). Other lines are ignored; nothing is sent back.
- A second vv on the same file takes the socket over; a vv removes it on exit
  (Unix).
- `vv --no-follow <file>` opens no socket: nothing outside can turn its pages.

```bash
printf 'page 3\n' | socat - UNIX-CONNECT:"$XDG_RUNTIME_DIR/vecview/<hash>.sock"
```

The nvim plugin uses it to make a `vv doc.typ` in the next pane follow the
cursor (see [examples/nvim](../examples/nvim/)).

## Editor / file-manager integration (yazi / nvim)

Integration plugins built on top of `vv --render` (headless PNG output) are
bundled in this repository.

- **[examples/nvim](../examples/nvim/)** — `vv.nvim`. Shows a live preview of
  SVG / Typst / PDF inside Neovim (pure Lua, no third-party dependencies, Kitty
  graphics). Display a `.typ` in a separate window with `:VV` and have it redraw
  on every save and follow the cursor from page to page. **Writing papers and documents stays entirely inside nvim.**
- **[examples/yazi](../examples/yazi/)** — `vv.yazi`. A previewer that shows
  SVG / Typst / PDF in yazi's preview pane. Especially useful because **Typst
  can't be viewed in yazi alone**.

You don't have to use either plugin — you can just launch `vv doc.typ` in a
separate tmux or herdr pane and place it side by side (the preview updates every time
you save `doc.typ` in nvim; no plugin needed).
