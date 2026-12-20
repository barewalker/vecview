//! HTML pages, laid out in-process by Blitz (Stylo for CSS, Taffy and Parley for layout).
//!
//! The document is laid out once at a fixed width and its drawing commands are recorded. Each view
//! replays the recording at its own scale, so text and borders stay sharp however far you zoom in.
//!
//! Scripts are not run and nothing is fetched from the network: only local files and `data:` URLs
//! are loaded. A page that draws itself with JavaScript therefore shows only its static part.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use anyrender::recording::RenderCommand;
use anyrender::{render_to_buffer, Paint, PaintScene, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{DocumentConfig, Node, NodeId, UserAgentStylesheet};
use blitz_html::HtmlDocument;
use blitz_traits::net::{NetHandler, NetProvider, Request, Url};
use blitz_traits::shell::{ColorScheme, Viewport};
use fontique as _; // Named in Cargo.toml for its feature alone.
use kurbo::{Affine, Rect};
use peniko::{Color, Fill};
use vecview_pdf::Glyph;

use crate::render_worker::PageSource;

/// Layout width in CSS pixels, unless `VECVIEW_HTML_WIDTH` says otherwise.
const DEFAULT_WIDTH: u32 = 900;
/// Page height / width, as on A4 paper.
const PAGE_RATIO: f32 = std::f32::consts::SQRT_2;
/// Largest file a page may pull in.
const MAX_RESOURCE: u64 = 256 << 20;

/// Whether `ext` (lowercase) names an HTML document.
pub fn is_html_ext(ext: &str) -> bool {
    matches!(ext, "html" | "htm" | "xhtml")
}

pub struct HtmlSource {
    doc: HtmlDocument,
    scene: Scene,
    background: Color,
    width: f32,
    /// Vertical extent `[top, bottom)` of each page within the document.
    pages: Vec<(f32, f32)>,
    page_height: f32,
    resources: Vec<PathBuf>,
}

impl HtmlSource {
    /// `user_css` is the reader's own stylesheet. It need not exist; it is tracked as a dependency
    /// either way, so creating it takes effect too.
    pub fn open(path: &Path, user_css: Option<&Path>) -> Result<Self> {
        let bytes = std::fs::read(path).context("cannot open HTML")?;
        guard(|| Self::build(path, &decode(&bytes), user_css))?
    }

    fn build(path: &Path, html: &str, user_css: Option<&Path>) -> Result<Self> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let base =
            Url::from_file_path(&abs).map_err(|()| anyhow!("unusable path: {}", abs.display()))?;
        let layout_width = layout_width();
        let page_height = (layout_width as f32 * PAGE_RATIO).round();

        // Adding to the built-in defaults, rather than to the page's own styles, is what makes
        // anything the page specifies win.
        let mut ua_stylesheets = vec![UserAgentStylesheet::default_sheet()];
        if let Some(css) = user_css.and_then(|p| read_local(p).ok()) {
            ua_stylesheets.push(UserAgentStylesheet::parse(&String::from_utf8_lossy(&css)));
        }

        let files = Arc::new(LocalFiles::default());
        let config = DocumentConfig {
            base_url: Some(base.to_string()),
            ua_stylesheets,
            net_provider: Some(files.clone()),
            viewport: Some(Viewport::new(
                layout_width,
                page_height as u32,
                1.0,
                ColorScheme::Light,
            )),
            ..Default::default()
        };
        let mut doc = HtmlDocument::from_html(html, config);
        // Resources load synchronously but are only taken in at the start of a pass, and a
        // stylesheet can ask for more (`@import`, background images, fonts).
        let mut seen = usize::MAX;
        for _ in 0..8 {
            doc.resolve_frame(Default::default());
            let loaded = files.requested.lock().unwrap().len();
            if loaded == seen {
                break;
            }
            seen = loaded;
        }

        let (width, height) = {
            let root = doc
                .try_root_element()
                .ok_or_else(|| anyhow!("the HTML document is empty"))?;
            let (size, over) = (root.final_layout().size, root.scrollable_overflow());
            // Content wider than the layout width would be cut off with no way to reach it.
            let w = size
                .width
                .max(over.x1 as f32)
                .clamp(1.0, layout_width as f32 * 4.0);
            (w.ceil(), size.height.max(over.y1 as f32).max(1.0).ceil())
        };

        if text_is_invisible(&doc) {
            bail!(
                "no usable font found (HTML needs libfontconfig and at least one font installed)"
            );
        }

        let mut scene = Scene::new();
        blitz_paint::paint_scene(&mut scene, &mut doc, 1.0, width as u32, height as u32, 0, 0);
        // The first command paints the canvas in the page's background color.
        let background = match scene.commands.first() {
            Some(RenderCommand::Fill(f)) => match &f.brush {
                Paint::Solid(c) => *c,
                _ => Color::WHITE,
            },
            _ => Color::WHITE,
        };

        let pages = paginate(height, page_height, &unbreakable(&doc));
        let page_height = if pages.len() == 1 {
            height
        } else {
            page_height
        };
        let mut resources = files.requested.lock().unwrap().clone();
        if let Some(css) = user_css {
            resources.push(css.to_path_buf());
            // Often a link into a dotfiles directory, and that is where edits happen.
            resources.extend(std::fs::canonicalize(css).ok().filter(|real| real != css));
        }
        Ok(Self {
            doc,
            scene,
            background,
            width,
            pages,
            page_height,
            resources,
        })
    }

    fn page(&self, page: usize) -> Result<(f32, f32)> {
        self.pages
            .get(page)
            .copied()
            .ok_or_else(|| anyhow!("no such page: {}", page + 1))
    }
}

impl PageSource for HtmlSource {
    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn page_size(&self, _page: usize) -> Result<(f32, f32)> {
        Ok((self.width, self.page_height))
    }

    fn render(&self, page: usize, viewport: [f32; 4], out_w: u32, out_h: u32) -> Result<Vec<u8>> {
        let (top, bottom) = self.page(page)?;
        let [vx, vy, vw, _] = viewport.map(f64::from);
        let to_output =
            Affine::scale(f64::from(out_w) / vw) * Affine::translate((-vx, -vy - f64::from(top)));
        let all = Rect::new(0.0, 0.0, f64::from(out_w), f64::from(out_h));
        let slice = Rect::new(
            0.0,
            f64::from(top),
            f64::from(self.width),
            f64::from(bottom),
        );
        guard(|| {
            render_to_buffer::<VelloCpuImageRenderer, _>(
                |p| {
                    for color in [Color::WHITE, self.background] {
                        p.fill(
                            Fill::NonZero,
                            Affine::IDENTITY,
                            color,
                            None,
                            &all,
                            Default::default(),
                        );
                    }
                    p.push_clip_layer(Fill::NonZero, to_output, &slice);
                    p.append_scene(self.scene.clone(), to_output);
                    p.pop_layer();
                },
                out_w,
                out_h,
            )
        })
    }

    fn content_bbox(&self, page: usize) -> Option<[f32; 4]> {
        let (top, bottom) = self.page(page).ok()?;
        let mut ink: Option<Rect> = None;
        for r in unbreakable(&self.doc) {
            if r.y1 > f64::from(top) && r.y0 < f64::from(bottom) {
                ink = Some(ink.map_or(r, |i| i.union(r)));
            }
        }
        let ink = ink?.intersect(Rect::new(
            0.0,
            f64::from(top),
            f64::from(self.width),
            f64::from(bottom),
        ));
        (ink.width() > 0.0 && ink.height() > 0.0).then(|| {
            [
                ink.x0 as f32,
                ink.y0 as f32 - top,
                ink.width() as f32,
                ink.height() as f32,
            ]
        })
    }

    fn text(&self, page: usize) -> Result<Vec<Glyph>> {
        let (top, bottom) = self.page(page)?;
        let mut out = Vec::new();
        for_each_node(&self.doc, &mut |node| {
            let Some((text, x0, y0)) = inline_text(node) else {
                return;
            };
            for line in text.layout.lines() {
                let m = line.metrics();
                let (y, h) = (
                    y0 + m.block_min_coord,
                    m.block_max_coord - m.block_min_coord,
                );
                if y + h / 2.0 < top || y + h / 2.0 >= bottom {
                    continue;
                }
                for cluster in line.runs().flat_map(|r| r.clusters().collect::<Vec<_>>()) {
                    let range = cluster.text_range();
                    let Some(s) = text.text.get(range.clone()) else {
                        continue;
                    };
                    if s.is_empty() || text.is_inline_box_char(range.start) {
                        continue;
                    }
                    let x = x0 + cluster.visual_offset().unwrap_or(0.0);
                    // Several characters can share one cluster (a ligature, a combining mark).
                    let w = cluster.advance() / s.chars().count() as f32;
                    out.extend(s.chars().enumerate().map(|(i, ch)| Glyph {
                        ch,
                        rect: [x + w * i as f32, y - top, w, h],
                    }));
                }
            }
        });
        Ok(out)
    }

    fn dependencies(&self) -> Vec<PathBuf> {
        self.resources.clone()
    }
}

/// Blitz is pre-1.0, and a panic on the render thread would leave the display dead with no
/// explanation, so turn one into an ordinary error.
fn guard<T>(f: impl FnOnce() -> T) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).map_err(|e: Box<dyn Any + Send>| {
        let why = e
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| e.downcast_ref::<&str>().copied())
            .unwrap_or("unknown cause");
        anyhow!("the HTML engine failed: {why}")
    })
}

fn layout_width() -> u32 {
    std::env::var("VECVIEW_HTML_WIDTH")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|w| (200..=4000).contains(w))
        .unwrap_or(DEFAULT_WIDTH)
}

/// Bytes to text: a byte-order mark wins, then valid UTF-8, then whatever `<meta charset>` names
/// (old Japanese pages are often Shift_JIS or EUC-JP).
fn decode(bytes: &[u8]) -> String {
    if encoding_rs::Encoding::for_bom(bytes).is_none() {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    let label: String = head
        .split_once("charset=")
        .map(|(_, rest)| {
            rest.trim_start_matches(['"', '\'', ' '])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
                .collect()
        })
        .unwrap_or_default();
    let encoding =
        encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252);
    encoding.decode(bytes).0.into_owned()
}

/// Read a file a page is made of. Regular files only: reading a device or a FIFO could block forever.
fn read_local(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_RESOURCE {
        bail!("not a regular file, or too large");
    }
    Ok(std::fs::read(path)?)
}

/// Loads what a page refers to, from the filesystem only, and remembers the paths so edits to a
/// stylesheet or an image reload the page too.
#[derive(Default)]
struct LocalFiles {
    /// Every file asked for, including ones that don't exist (yet).
    requested: Mutex<Vec<PathBuf>>,
}

impl NetProvider for LocalFiles {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        if request.url.scheme() == "data" {
            let decoded = data_url::DataUrl::process(&url)
                .ok()
                .and_then(|d| d.decode_to_vec().ok());
            return match decoded {
                Some((bytes, _)) => handler.bytes(url, bytes.into()),
                None => handler.error(url, "malformed data: URL".to_string()),
            };
        }
        let path = match request.url.scheme() {
            "file" => request.url.to_file_path().ok(),
            _ => None,
        };
        let Some(path) = path else {
            return handler.error(url, "not a local file".to_string());
        };
        {
            let mut requested = self.requested.lock().unwrap();
            if !requested.contains(&path) {
                requested.push(path.clone());
            }
        }
        match read_local(&path) {
            Ok(b) => handler.bytes(url, b.into()),
            Err(e) => handler.error(url, e.to_string()),
        }
    }
}

/// Visit every node of the document in reading order.
fn for_each_node(doc: &HtmlDocument, f: &mut dyn FnMut(&Node)) {
    let mut stack: Vec<NodeId> = doc.try_root_element().map(|n| n.id).into_iter().collect();
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        f(node);
        // Layout children rather than DOM children: they leave out `display: none` and include the
        // anonymous boxes that hold loose text.
        if let Some(children) = node.layout_children.borrow().as_ref() {
            stack.extend(children.iter().rev().copied());
        }
    }
}

/// The text laid out directly in `node`, with the position of its layout in the document.
fn inline_text(node: &Node) -> Option<(&blitz_dom::node::TextLayout, f32, f32)> {
    if !node.flags.is_inline_root() {
        return None;
    }
    let text = node.element_data()?.inline_layout_data.as_ref()?;
    let (origin, l) = (node.absolute_position(0.0, 0.0), node.final_layout());
    let x = origin.x + l.border.left + l.padding.left + text.content_box_subpixel_offset.x;
    let y = origin.y
        + l.border.top
        + l.padding.top
        + text.content_box_subpixel_offset.y
        + text.block_offset;
    Some((text, x, y))
}

/// Whether the document has text but none of it takes up any room, which is what laying it out
/// without any font amounts to. Showing that as a blank page would explain nothing.
fn text_is_invisible(doc: &HtmlDocument) -> bool {
    let (mut any, mut visible) = (false, false);
    for_each_node(doc, &mut |node| {
        if let Some((text, ..)) = inline_text(node) {
            any |= !text.text.trim().is_empty();
            visible |= text.layout.lines().any(|l| l.metrics().advance > 0.0);
        }
    });
    any && !visible
}

/// The boxes a page break should not cut through: lines of text, and images.
fn unbreakable(doc: &HtmlDocument) -> Vec<Rect> {
    let mut out = Vec::new();
    for_each_node(doc, &mut |node| {
        if let Some((text, x, y)) = inline_text(node) {
            for line in text.layout.lines() {
                let m = line.metrics();
                let left = x + m.inline_min_coord + m.offset;
                out.push(Rect::new(
                    f64::from(left),
                    f64::from(y + m.block_min_coord),
                    f64::from(left + m.advance - m.hanging_advance),
                    f64::from(y + m.block_max_coord),
                ));
            }
        }
        if node
            .element_data()
            .is_some_and(|e| e.image_data().is_some())
        {
            let (o, s) = (node.absolute_position(0.0, 0.0), node.final_layout().size);
            out.push(Rect::new(
                f64::from(o.x),
                f64::from(o.y),
                f64::from(o.x + s.width),
                f64::from(o.y + s.height),
            ));
        }
    });
    out.retain(|r| r.width() > 0.0 && r.height() > 0.0);
    out
}

/// Cut a document `height` tall into pages of at most `page` each, moving a break up to clear any
/// of `boxes` it would cut through. A box too tall for that to leave a reasonable page is cut.
fn paginate(height: f32, page: f32, boxes: &[Rect]) -> Vec<(f32, f32)> {
    let mut pages = Vec::new();
    let mut top = 0.0f32;
    while height - top > page {
        let mut cut = top + page;
        loop {
            let at = f64::from(cut);
            let up = boxes
                .iter()
                .filter(|b| b.y0 < at && at < b.y1)
                .map(|b| b.y0 as f32)
                .fold(cut, f32::min);
            if up >= cut {
                break;
            }
            cut = up;
        }
        if cut < top + page * 0.4 {
            cut = top + page;
        }
        pages.push((top, cut));
        top = cut;
    }
    pages.push((top, height));
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str, files: &[(&str, &[u8])]) -> Self {
            let dir = std::env::temp_dir().join(format!("vv-html-{}-{name}", std::process::id()));
            for (file, content) in files {
                let path = dir.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
            Self(std::fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn line(y0: f64, y1: f64) -> Rect {
        Rect::new(0.0, y0, 10.0, y1)
    }

    #[test]
    fn short_document_is_one_page() {
        assert_eq!(paginate(80.0, 100.0, &[line(0.0, 80.0)]), [(0.0, 80.0)]);
    }

    #[test]
    fn breaks_move_above_the_line_they_would_cut() {
        // Two overlapping boxes at the break: clearing the first one runs into the second.
        let boxes = [line(0.0, 20.0), line(80.0, 92.0), line(90.0, 110.0)];
        assert_eq!(paginate(150.0, 100.0, &boxes), [(0.0, 80.0), (80.0, 150.0)]);
    }

    #[test]
    fn oversized_box_is_cut_rather_than_looping() {
        let boxes = [line(0.0, 250.0)];
        assert_eq!(
            paginate(250.0, 100.0, &boxes),
            [(0.0, 100.0), (100.0, 200.0), (200.0, 250.0)]
        );
    }

    #[test]
    fn declared_charset_is_honored() {
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("<meta charset=\"Shift_JIS\">日本語");
        assert!(decode(&sjis).ends_with("日本語"));
        assert_eq!(decode("日本語".as_bytes()), "日本語");
    }

    /// CSS applies, including what a stylesheet imports; local files are tracked whether or not
    /// they exist; remote ones are left alone.
    #[test]
    fn loads_local_resources_only() {
        let dir = Dir::new(
            "resources",
            &[
                (
                    "t.html",
                    b"<!doctype html><link rel=stylesheet href=css/a.css>\
                      <link rel=stylesheet href=https://example.invalid/b.css>\
                      <img src=missing.png><div></div>",
                ),
                (
                    "css/a.css",
                    b"@import 'c.css'; body { margin: 0 } img { display: none }",
                ),
                (
                    "css/c.css",
                    b"div { width: 100%; height: 100px; background: #f00 }",
                ),
            ],
        );
        let src = HtmlSource::open(&dir.0.join("t.html"), None).unwrap();
        let mut deps = src.dependencies();
        deps.sort();
        assert_eq!(
            deps,
            ["css/a.css", "css/c.css", "missing.png"].map(|f| dir.0.join(f))
        );

        assert_eq!(src.page_count(), 1);
        let (w, h) = src.page_size(0).unwrap();
        assert_eq!((w, h), (DEFAULT_WIDTH as f32, 100.0));
        let out = src.render(0, [0.0, 0.0, w, h], 90, 10).unwrap();
        let mid = (5 * 90 + 45) * 4;
        assert_eq!(out[mid..mid + 4], [255, 0, 0, 255]);
    }

    /// The reader's stylesheet replaces the built-in defaults but yields to the page's own rules,
    /// even where its selector is the more specific one.
    #[test]
    fn user_stylesheet_yields_to_the_page() {
        let dir = Dir::new(
            "user",
            &[
                (
                    "t.html",
                    b"<!doctype html><style>div { background: #f00 }</style>\
                      <div id=a class=b></div><p></p>",
                ),
                (
                    "html.css",
                    b"body { margin: 0 } p { margin: 0; background: #00f }\
                      div, p { height: 50px } div#a.b { background: #0f0 }",
                ),
            ],
        );
        let css = dir.0.join("html.css");
        let src = HtmlSource::open(&dir.0.join("t.html"), Some(&css)).unwrap();
        assert_eq!(src.dependencies(), [css]);
        let (w, h) = src.page_size(0).unwrap();
        assert_eq!(h, 100.0);
        let out = src.render(0, [0.0, 0.0, w, h], 90, 10).unwrap();
        let pixel = |y: usize| out[y * 90 * 4..][..4].to_vec();
        assert_eq!(pixel(2), [255, 0, 0, 255]);
        assert_eq!(pixel(7), [0, 0, 255, 255]);

        // Not having one is the normal case, and creating it later has to be noticed.
        let none = dir.0.join("none.css");
        let src = HtmlSource::open(&dir.0.join("t.html"), Some(&none)).unwrap();
        assert_eq!(src.dependencies(), [none]);
    }

    /// Reports that are a single file carry their stylesheets and images inside.
    #[test]
    fn embedded_resources_are_shown() {
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&[0, 255, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let png: String = png.iter().map(|b| format!("%{b:02x}")).collect();
        let html = format!(
            "<!doctype html><link rel=stylesheet href='data:text/css;base64,\
             Ym9keXttYXJnaW46MDtiYWNrZ3JvdW5kOiNmMDB9'>\
             <img style='display: block' width=450 height=100 src='data:image/png,{png}'>"
        );
        let dir = Dir::new("data", &[("t.html", html.as_bytes())]);
        let src = HtmlSource::open(&dir.0.join("t.html"), None).unwrap();
        let (w, h) = src.page_size(0).unwrap();
        assert_eq!(h, 100.0);
        let out = src.render(0, [0.0, 0.0, w, h], 90, 10).unwrap();
        let pixel = |x: usize| out[(5 * 90 + x) * 4..][..4].to_vec();
        assert_eq!(pixel(20), [0, 255, 0, 255]);
        assert_eq!(pixel(70), [255, 0, 0, 255]);
        assert!(src.dependencies().is_empty());
    }

    /// A page shows its own slice of the document, at any zoom.
    #[test]
    fn pages_show_their_own_slice() {
        let dir = Dir::new(
            "pages",
            &[(
                "t.html",
                b"<!doctype html><style>body { margin: 0 } div { height: 1273px }</style>\
                  <div style='background: #f00'></div><div style='background: #00f'></div>",
            )],
        );
        let src = HtmlSource::open(&dir.0.join("t.html"), None).unwrap();
        assert_eq!(src.page_count(), 2);
        let pixel = |page, vp| src.render(page, vp, 8, 8).unwrap()[..4].to_vec();
        assert_eq!(pixel(0, [100.0, 100.0, 50.0, 50.0]), [255, 0, 0, 255]);
        assert_eq!(pixel(1, [100.0, 100.0, 50.0, 50.0]), [0, 0, 255, 255]);
    }
}
