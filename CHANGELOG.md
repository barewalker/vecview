# Changelog

All notable changes to this project are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **A vv can be steered from another program.** An interactive vv listens on a Unix socket
  named after the file it shows (`$XDG_RUNTIME_DIR/vecview/<hash>.sock`) and turns to page N
  on a `page N` line. See "Turning pages from another program" in `docs/usage.md`.
- **The nvim plugin keeps a vv in another pane on the cursor's page.** Run `vv doc.typ` in a
  pane of any multiplexer or terminal; nvim finds it by the file and sends it the page the
  cursor is on. No `:VV` needed. A `vv doc.pdf` beside `doc.typ` / `doc.md` is followed too,
  matched against the text of that PDF itself, so it never jumps to a page the PDF doesn't
  have the text on.
- `vv --no-follow` opens no control socket, for a view that should stay where it is.
- **Windows itself, without WSL** ([#1](https://github.com/barewalker/vecview/issues/1)):
  `vv.exe` in Windows Terminal (Sixel) or WezTerm, rendering with DirectX 12, the cell size
  read from the terminal, settings in `%APPDATA%\vecview`, and the control socket as a named
  pipe that the nvim plugin follows. `:VVPane` opens a Windows Terminal pane. CI builds and
  tests on Windows too.
- **`:VVPane` opens vv in a pane beside nvim** (the current file, `pdf` for the PDF of the same
  name, `!` for `--no-follow`), in herdr, tmux, zellij, WezTerm or kitty, found among nvim's
  ancestor processes. The focus stays in nvim, and the new vv follows the cursor.
- `vv --text <file>` prints the text of every page of a PDF, Typst or Markdown document and
  exits. Each page ends with a form feed, so the form feeds also give the page count.
- **The nvim plugin follows the cursor.** In a Typst or Markdown source the preview shows the
  page holding the text around the cursor, a moment after the cursor stops. A page turned by
  hand stays until the cursor reaches text on another page. `:VVSync` turns it off and on, and
  `sync = false` in the options starts with it off. Needs a vv with `--text`.
- The nvim preview shows the page number and the page count on its last row.
- **nvim preview layout.** The preview is now a split beside the text instead of a float over
  it, so it no longer hides the right half of long or wrapped lines. `position` (`right`,
  `below`, `left`, `above`) and `size` (its share of the editor) set where it goes;
  `:VVLayout` and `:VVSize` change them while it runs. `width` still works as `size`.

### Fixed

- The nvim preview no longer stretches the page. It made the PNG for a 10×20 px cell and
  then laid it over the window's cells, so on a terminal whose cells have another shape
  (13×29 px, say) the page came out too tall or too wide. It now takes the cell size from
  `VECVIEW_CELL_PX` or from the terminal, as vv does; `cell_width` / `cell_height` are only
  the fallback.
- SVG `clip-path` is applied. It was ignored, so lines in a matplotlib plot ran past the axes
  frame (in a `.svg`, and in a Typst document that includes one). A clip path is taken as its
  bounding rectangle, which is exact for the axes rectangle matplotlib uses; a cut line may
  reach past the edge by half its width, and raster images are not cropped.
- The nvim preview no longer covers which-key's menu, notifications or the command-line popup.
  Kitty draws images above text, so a float that opened over the preview was hidden under it.
  While one is open, the preview shows the page around it, cut into rectangles placed from
  one transmitted image.
- The nvim preview follows the terminal's size. The float kept the size it was opened with.
- The nvim preview is much lighter. A Typst source is compiled by a `typst watch` kept running
  beside the preview, which recompiles only what changed (about 50 ms for a deck full of
  photos, where a fresh compile takes about 550) and also picks up saved chapters and figures
  it includes. Pages and text are read from the PDF it writes, so a page turn costs tens of
  ms; before, every page turn compiled the whole document again and a save compiled it twice.
  Markdown is compiled once per save. Compile errors are shown with `vim.notify`. It also no
  longer redraws when some other window changes size.
- SIGTERM and SIGHUP now end vv as Ctrl-C does, so it cleans up after itself when its pane or
  window is closed (typst's temporary pages, and the control socket).
- The nvim plugin no longer turns past the last page. `:VVNext` there used to report a render
  error and keep counting, so `:VVPrev` then took as many presses to come back.

## [0.4.1] - 2026-12-20

### Fixed

- vecview builds on macOS again. Waiting for the terminal's cell-size reply used a library
  that was only pulled in on Linux. macOS remains untested beyond the build.

### Documentation

- The README opens with a screenshot: a Typst document in nvim beside its live preview in vv.
  Its source is `docs/images/demo.typ`.

## [0.4.0] - 2026-12-20

### Added

- **Search.** `/` searches the whole document, `n` / `N` move between matches and `Esc`
  clears them. Matches are highlighted on the page, case is ignored, and a phrase that wraps
  onto the next line is still found. Works for PDF, Typst, Markdown and HTML. The keys are
  `search`, `search_next` and `search_prev` under `[keys]`; a key you bound to something else
  keeps doing that while no search is active.

### Fixed

- Copy mode now works for Markdown. It used to fail because the `.md` file itself was handed
  to typst.
- Editing a page in the middle of a Typst or Markdown document no longer drops the pages after
  it. typst rewrites only the pages that changed, and vecview took the untouched later pages for
  leftovers of an older version and deleted them. The page files now carry the page count in
  their names, which tells the current version apart.

### Documentation

- The README now says which platforms vecview runs on: Linux, including WSL. Native Windows
  isn't supported yet ([#1](https://github.com/barewalker/vecview/issues/1)).
- The README is shorter: the details moved to `docs/` (usage, terminals, configuration and
  development), and the terminals page gains a section on herdr. typst 0.12 or newer is now
  listed as required, which was already the case.

## [0.3.0] - 2026-12-18

### Added

- **PNG and JPEG images.** Transparency is shown on white, and the orientation
  recorded by cameras is respected.
- **HTML files**, laid out in-process by Blitz, so no browser is needed. Text stays
  sharp when zoomed and can be copied, and the page redraws when it or its local CSS
  and images change. Scripts are not run and nothing is fetched from the network. The
  layout width is `VECVIEW_HTML_WIDTH` (`html_width` under `[render]`, default 900).
  Build with `--no-default-features` to leave HTML out.
- **`~/.config/vecview/html.css`**, your own default style for HTML files. Whatever
  the page itself specifies takes precedence.
- The license notices of everything inside the prebuilt binary, attached to the
  release as `THIRD-PARTY-LICENSES.txt`.

### Changed

- Building needs Rust 1.96 or newer.

### Fixed

- A PDF that changed on disk could occasionally stay on screen in its old version,
  because the redraw was dropped together with the requests made before the reload.

## [0.2.4] - 2026-12-15

### Fixed

- **vv hung at startup under WSL.** Mesa's Vulkan `device_select` layer asks the
  Wayland compositor (WSLg) which GPU is the default and can wait for its reply
  forever, so SVG and Typst never appeared and nothing was printed. vv picks its
  adapter itself, so it now turns the layer off (`NODEVICE_SELECT=1`) unless you
  chose a GPU with `MESA_VK_DEVICE_SELECT`.

### Added

- Prebuilt binaries on GitHub Releases again, and a README section on running
  under WSL with Windows Terminal.

## [0.2.3] - 2026-12-11

### Changed

- **`Esc` no longer quits.** It is the cancel key in copy mode, so pressing it
  once too many (or while copy mode was still opening) closed the viewer. Quit is
  now `q` / `Ctrl-C` by default; `Esc` closes the help like any other key. To get
  the old behavior back, set `quit = ["q", "esc", "ctrl+c"]` under `[keys]`.

## [0.2.2] - 2026-11-08

### Fixed

- **A core stayed pinned while copy mode or help was open.** If a neighbor-page
  prefetch was still pending, the event loop's wait returned immediately while
  the prefetch itself was held back, so the loop spun until copy mode or help was
  closed. Entering copy mode after a zoom, pan or fit (by `y` or a single click)
  always triggered it for PDFs. The wait and the prefetch now share one condition.

## [0.2.1] - 2026-09-16

### Fixed

- **Framebuffer output never appeared.** `/dev/fb0` is a character device whose
  `st_size` is 0, so mapping it without an explicit length produced an empty map
  and every pixel was silently clipped; no error was reported. The mapping now
  uses `smem_len` from `FBIOGET_FSCREENINFO`, and a framebuffer smaller than
  `line_length x yres` is reported instead of ignored. First verified on real
  hardware (amdgpu, 3840x2160, 32bpp) with this fix.

## [0.2.0] - 2026-08-08

The headline of this release is that page flips and text selection stopped
blocking on rendering. Rasterization moved off the event loop entirely, and the
terminal now receives only the parts of the image that changed.

### Added

- **`bundled` feature**, which fetches libpdfium during the build and embeds it, so
  `cargo install vecview --features bundled` is all that's needed for PDF support.
  pdfium is Chromium's C++ library and is not distributed through the crate
  registry, so previously it had to be installed by hand. Off by default: the build
  reaches the network, which offline and air-gapped builds cannot do, and the binary
  grows from 15 MB to 28 MB.
- **Configuration file.** Every rendering and terminal setting now has a key in
  `config.toml`, so standing preferences no longer have to be exported from a
  shell rc. Looked up at `$VECVIEW_CONFIG`, `$XDG_CONFIG_HOME/vecview/config.toml`,
  then `~/.config/vecview/config.toml`. Precedence is CLI argument > environment
  variable > config file > default: the environment carries per-run context
  (SSH, tmux, a multiplexer each want a different cell size), so it outranks the
  file. Unknown sections and keys are reported rather than silently ignored.
- **Markdown preview**, rendered through Typst via cmarker, paginated to a paper
  size set by `render.md_page`.
- **PDF export** for Typst and Markdown sources, via `--pdf` or the `e` key.
- **herdr support**, using virtual kitty placements. herdr reports no pixel cell
  size to its panes, so the image is sized by the cell grid instead.
- **Terminal cell size auto-detection** through a `CSI 16t` query, which works
  where `TIOCGWINSZ` reports zeroes (notably inside tmux). Overridable with
  `terminal.cell_px` / `VECVIEW_CELL_PX` for environments that answer neither.
- **Supersampled anti-aliasing** (`render.aa_ss`, default 2). The scene is
  rendered at a multiple of the target size and downsampled, sharpening text and
  curve edges without enlarging the transferred image.
- **Page cache with neighbor prefetch**, so revisiting a page skips rasterizing
  it. Prefetch reaches two pages either side and runs only while input is idle.
- `VECVIEW_TIMING`, which reports per-stage timings (worker render, transfer,
  bands sent, startup) for diagnosing display latency.
- `contrib/install-vv.sh`, for building against an older glibc when the build and
  run environments differ (e.g. building in a container, running on the host).

### Changed

- **Page rasterization runs on a dedicated thread.** It costs ~50 ms for a page
  at 1792x1950, and over 100 ms for one carrying photographs, against ~15 ms to
  display a cached one. Doing it on the event loop meant every render was time
  spent not reading input, which showed up as a keypress landing mid-prefetch
  waiting for it. Confining pdfium to that one thread is also what keeps its
  single-threaded usage assumption true.
- **The image is transmitted in bands, and only changed bands are resent.** The
  placeholder image is split into 8 horizontal strips, each compared against the
  previous frame before being compressed. Moving the caret through a selection
  now sends one band (~141 KB, 4.5 ms) where it used to send the whole page
  (~2.7 MB, ~30 ms on a page with photographs).
- Selection highlighting merges adjacent glyphs on a line into one span before
  tinting, instead of tinting each glyph. The previous form left the gaps between
  characters unpainted.
- Typst's stderr is routed to the status line rather than written straight to the
  terminal, where it corrupted the image in split panes.
- Upgraded pdfium-render from 0.8 to 0.9, which is what `pdfium-bundled` builds
  against. Rendered output is byte-for-byte identical.
- When libpdfium is missing, the error now says where to get it and which paths were
  searched, instead of naming two paths and stopping.

### Fixed

- The display could stall after a page flip. A frame arriving for a page already
  flipped past was counted as drawn and cancelled the pending redraw for the page
  actually in view, leaving the screen stuck until the next keypress.
- Regenerating a watched PDF triggered an endless reload loop: pdfium holds the
  file open, so rendering bumped its atime and re-fired the watcher.
- Copy mode re-rasterized the page on entry, on every flip made while in it, and
  again on exit, because copy-mode frames were excluded from the cache. What is
  cached is the clean page image, which copy mode does not alter.
- Reading back and forth could evict the page still on screen from the cache.
- An idle vecview pinned a CPU core when its tmux window was hidden. The
  visibility poll that caused it is now off by default (`terminal.vis_poll_ms`).
- Typst documents whose assets sit at the project root failed to build a
  copy-mode text layer, because `--root` was not resolved the way the live
  preview resolves it.

## [0.1.0] - 2026-06-20

Initial release. Displays SVG, Typst, and PDF in the terminal at vector quality,
with live reload, zoom and pan, page navigation, and text selection. Output via
kitty graphics, Sixel, or the Linux framebuffer.

[0.4.1]: https://github.com/barewalker/vecview/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/barewalker/vecview/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/barewalker/vecview/compare/v0.2.4...v0.3.0
[0.2.4]: https://github.com/barewalker/vecview/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/barewalker/vecview/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/barewalker/vecview/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/barewalker/vecview/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/barewalker/vecview/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/barewalker/vecview/releases/tag/v0.1.0
