# Development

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

Building needs Rust 1.96 or newer. Headless GPU rendering requires a Vulkan driver (Mesa
RADV/ANV, etc.).

Other ways to install from source:

```bash
# Latest from GitHub
cargo install --locked --git https://github.com/barewalker/vecview

# From a local clone
cargo install --locked --path crates/vecview
# or: cargo build --release  →  target/release/vv
```
