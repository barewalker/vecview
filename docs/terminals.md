# Terminals

vecview draws images with the Kitty graphics protocol, Sixel, or directly on the Linux
framebuffer. This page covers which one is used where, and how to set up tmux, herdr,
WSL, Windows itself and a bare console.

## Output backends

| Backend | Target terminals | Notes |
|---|---|---|
| `kitty` | Ghostty / kitty / WezTerm | Kitty Graphics Protocol (direct RGBA transfer) |
| `kitty (tmux placeholder)` | The above terminals inside tmux | Unicode placeholders + DCS passthrough to position correctly within the pane |
| `kitty (herdr placeholder)` | The above terminals inside herdr | Unicode placeholders, sent to herdr as they are. See [herdr](#herdr) |
| `sixel` | Sixel-capable terminals (Windows Terminal / xterm / foot / mlterm, etc.) | For terminals without Kitty support. Reduced to 256 colors |
| `sixel (tmux passthrough / native)` | Sixel terminals inside tmux | Native if tmux supports sixel, otherwise passthrough |
| `framebuffer` | Linux bare TTY / embedded | Draws directly to `/dev/fb0`. Vector quality shines at native resolution |

The backend is chosen automatically at startup from environment variables and TTY
state. You can also force it with `--backend` (`-b`) or `VECVIEW_BACKEND`, using one of
`kitty`, `tmux`, `herdr`, `sixel` and `framebuffer`.

Over tmux and herdr, some terminals handle high-frequency image updates poorly. If rapid
zoom or panning garbles the display or destabilizes the terminal, keep `VECVIEW_SCALE=1`
(the default) and raise `VECVIEW_MIN_FRAME_MS` (e.g. `300`). See
[Configuration](configuration.md#environment-variables).

## tmux

To pass Kitty / Sixel graphics through tmux, enable passthrough:

```tmux
set -g allow-passthrough on
```

To use tmux's native Sixel support, make tmux aware that your terminal supports
sixel:

```tmux
set -as terminal-features '*:sixel'
```

## herdr

[herdr](https://github.com/herdrdev/herdr) draws its panes itself, and passes a pane's
images on to your terminal with the Kitty graphics protocol only. So:

- **Turn on herdr's image support.** It is off by default. In
  `~/.config/herdr/config.toml`:

  ```toml
  [experimental]
  kitty_graphics = true
  ```

- **Run herdr in a terminal that supports the Kitty graphics protocol**, such as kitty or
  Ghostty. Sixel doesn't pass through herdr, so inside herdr Windows Terminal and other
  Sixel-only terminals show nothing (see [WSL](#wsl-windows-terminal) for a way round).

vv recognizes herdr from `HERDR_ENV` / `HERDR_PANE_ID` and switches to the herdr
backend by itself. Two things it can't find out on its own:

- **Over SSH.** These variables don't travel over SSH, so when vv runs on another machine
  from a herdr pane, set `VECVIEW_BACKEND=herdr` there.
- **The cell size.** herdr doesn't tell programs the size of a character cell in pixels,
  so vv assumes 8x16. If the image comes out too large or too small, set
  `VECVIEW_CELL_PX` to your terminal's real cell size, e.g. `VECVIEW_CELL_PX=15x32`.

Image transfers are throttled to one every 200 ms by default under herdr. If your terminal
keeps up, a smaller `VECVIEW_MIN_FRAME_MS` (e.g. `50`) makes paging feel quicker.

## Windows

`vv.exe` runs on Windows itself, without WSL:

```powershell
cargo install --locked vecview --features bundled   # Rust with the MSVC toolchain
winget install --id Typst.Typst                     # for .typ and .md
```

- **Terminals.** Windows Terminal 1.22 or later (Sixel, picked automatically) or WezTerm
  (Kitty graphics). The old console window (conhost) shows no images.
- **Rendering** uses DirectX 12, which every Windows 10/11 has; without a GPU (a VM, a
  remote desktop) it falls back to Windows' software renderer, slower but complete.
- **Fonts.** typst finds the Windows fonts by itself, so Japanese needs no setup.
- **Settings** are read from `%APPDATA%\vecview\config.toml`.
- **Editors.** The control socket is a named pipe (see
  [usage](usage.md#turning-pages-from-another-program-control-socket)), and the nvim
  plugin follows the cursor there too; `:VVPane` opens vv in a Windows Terminal pane.
- Not on Windows: the framebuffer, and tmux / herdr (run those in WSL).
- A vv whose window is closed (rather than quit with `q`) leaves its temporary pages in
  `%TEMP%`; the next vv on the same file removes them.

## WSL (Windows Terminal)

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

**herdr under WSL.** Windows Terminal has no Kitty graphics support, so images don't show
inside herdr there. Run herdr in kitty inside WSL instead: WSLg opens kitty as an ordinary
Windows window.

```bash
sudo apt install kitty      # or: sudo pacman -S kitty mesa
kitty -e herdr &
```

## Framebuffer

- Run it on a bare TTY (a console such as `Ctrl+Alt+F3`). It can't display inside
  a GUI session because the compositor owns the screen.
- Read/write permission on `/dev/fb0` is required (e.g. the `video` group).
- It has been verified on one machine (amdgpu, 3840x2160, 32bpp); other pixel formats are
  untested.
