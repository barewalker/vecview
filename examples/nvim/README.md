# vv.nvim — preview inside nvim (experimental / WIP)

> ⚠️ **Experimental.** Basic display works, but placement and redraw
> synchronization under tmux aren't fully ironed out yet. If you want something
> stable for now, the recommended approach is to launch `vv doc.typ` in a
> separate tmux pane.

A plugin that shows a live preview of **SVG / Typst / PDF** inside Neovim (pure
Lua, **no third-party plugin dependencies**). It opens a split beside the text, uses
`vv --render` to produce a PNG at that window's size, and overlays it via the
**Kitty graphics protocol**. A `.typ` redraws on every save — so the live
preview for writing papers and documents **stays entirely inside nvim** (no
browser, no separate tmux pane).

Display is handled by a thin in-house terminal layer (`lua/vv/term.lua`) that
draws kitty graphics directly to the outer terminal. It doesn't depend on
image.nvim or the like, so you have full control over its behavior.

## Requirements

- `vv` on `PATH` (the vecview in this repo; `cargo install --path crates/vecview`)
- A **Kitty-graphics-capable terminal** (Ghostty / kitty). Inside tmux, set
  `set -g allow-passthrough on`
- Neovim 0.10+ (uses `vim.system`; verified on 0.11)
- `typst` for Typst and `libpdfium` for PDFs (same as vv's runtime dependencies)

> On Sixel-only terminals (without Kitty support), this nvim plugin currently
> can't display anything (vv itself and yazi do support sixel).

## Installation (lazy.nvim)

The plugin itself lives in the **subdirectory** `examples/nvim/vv.nvim/` of this
repository. lazy.nvim has no `rtp=` key for pointing at a subdirectory, so add it
to runtimepath in `config` before `require`-ing it:

```lua
{
  "barewalker/vecview",
  cmd = { "VV", "VVToggle", "VVClose", "VVNext", "VVPrev", "VVRefresh", "VVSync", "VVLayout", "VVSize" },
  keys = {
    { "<leader>vv", "<cmd>VVToggle<cr>", desc = "vecview preview" },
    -- Alt+. / Alt+, (the > < keys). Not Alt+n / Alt+p: LazyVim binds those per buffer once
    -- a language server attaches, which hides a global mapping.
    { "<A-.>",      "<cmd>VVNext<cr>",   desc = "vecview next page" },
    { "<A-,>",      "<cmd>VVPrev<cr>",   desc = "vecview prev page" },
  },
  opts = {
    -- cell_width = 10, -- terminal cell pixel size, only if the terminal doesn't report it (see below)
    -- cell_height = 20,
    position = "right", -- right / below / left / above
    size = 0.5,         -- share of the editor: of its width (right/left) or height (above/below)
    sync = true,       -- follow the cursor in Typst / Markdown sources
    -- vv = "vv",      -- if you renamed the executable
  },
  config = function(plugin, opts)
    -- Add the subdirectory to runtimepath before setup (lazy has no rtp= key).
    vim.opt.rtp:append(plugin.dir .. "/examples/nvim/vv.nvim")
    require("vv").setup(opts)
  end,
}
```

> For local testing before publishing, use `dir = "/path/to/vecview/examples/nvim/vv.nvim"`
> instead (`dir` puts that directory itself on runtimepath, so the rtp append
> isn't needed).

To set it up manually, add `examples/nvim/vv.nvim` to runtimepath and call
`require("vv").setup({...})`.

## Commands

| Command | Action |
|---|---|
| `:VV [file]` | Open the preview (the current buffer's file if no argument) |
| `:VVToggle` | Toggle open/closed |
| `:VVClose` | Close |
| `:VVNext` / `:VVPrev` | Next / previous page |
| `:VVRefresh` | Manually redraw (see "Known limitations" below) |
| `:VVSync` | Turn following the cursor off / on |
| `:VVLayout [pos]` | Move the preview to `right` / `below` / `left` / `above`; without an argument, to the next one |
| `:VVSize n` | The preview's share of the editor: `0.6` sets it, `+0.1` / `-0.1` change it |

Open a `.typ` and run `:VV` → the preview appears in a split beside the text
(a split rather than a float, so no text is hidden under it; the cursor never
stays in it). It redraws every time you `:w` after editing.

For a `.typ`, the plugin keeps a `typst watch` running while the preview is open.
typst then recompiles only what changed (tens of ms even for a large document)
and also notices when a chapter or figure the document includes is saved. Its
project root is the nearest folder above the file with `typst.toml` or `.git`
(as vv does), unless `TYPST_ROOT` is set. Compile errors appear as
notifications. The last row shows the page number
and the page count.

### Following the cursor

In a Typst or Markdown source the preview turns to the page that holds the text
around the cursor, a moment after the cursor stops moving. There is no source
map behind it: the plugin reads every page's text with `vv --text` (again after
each save) and looks for the words around the cursor, ignoring markup, spaces
and line breaks. When the cursor's line has nothing to find (code, math, a
`#lorem`, a line typed since the last save), the lines above decide. A phrase
that appears on several pages picks the one nearest to the page shown.

A page turned by hand with `:VVNext` / `:VVPrev` stays until the cursor reaches
text on a different page. Following needs a vv with `--text` (0.4.2 or later);
an older one keeps the manual page turns and says so once.

## Configuration

| Key | Default | Description |
|---|---|---|
| `cell_width` / `cell_height` | `10` / `20` | Terminal cell pixel size, used only when it can't be detected. It is read from `VECVIEW_CELL_PX` (`WxH`, as for vv), else from the terminal (kitty and herdr report it; tmux doesn't). The PNG is stretched over the window's cells, so a ratio that differs from the real cell's distorts the page |
| `position` | `"right"` | Where the preview split goes: `"right"`, `"below"`, `"left"` or `"above"`. A landscape deck shows larger below |
| `size` | `0.5` | Its share of the editor: of the width for right/left, of the height for above/below (0.1–0.9). `width` is still read as this |
| `vv` | `"vv"` | The vv executable name |
| `sync` | `true` | Follow the cursor in Typst / Markdown sources (see above) |

## Known limitations (MVP)

- **Redraw sync is minimal.** The preview is redrawn when its window changes size
  or moves, and it doesn't need to follow scrolling, but after operations where nvim redraws the
  whole screen (popups, `:redraw!`, etc.) the image can be partially overwritten.
  In that case, redraw it with `:VVRefresh`. Full synchronization is future work.
- Image transfer uses direct data (chunked), so it **works even over SSH+tmux**,
  but for large PNGs the resend on every save is a bit heavy. Lowering
  `cell_width/height` makes it lighter (at the cost of quality).
- Kitty draws images above all text, so while another floating window overlaps
  the preview (which-key's menu, a notification, a command-line popup) the page
  is shown around it: the uncovered part is cut into rectangles, each placed on
  its own (the PNG is sent once; only the placements change). The whole page
  comes back when that window closes.
- A Kitty-graphics-capable terminal is required (see above).
