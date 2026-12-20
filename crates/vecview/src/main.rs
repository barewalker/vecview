//! vecview CLI entry point.
//!
//! `vecview <FILE>` displays SVG / Typst / PDF as vector graphics inside the terminal. For Typst
//! (`.typ`), it launches `typst watch` internally to generate SVG, then watches that SVG and
//! live-redraws. For PDF (`.pdf`), it rasterizes directly at the display resolution with `pdfium`,
//! watches the source PDF, and reopens it on every save. HTML, PNG and JPEG go the same way with
//! their own engines. In all cases this gives a no-browser, fully-in-terminal preview.
//!
//! When launched in a terminal (TTY) it runs in interactive mode, with keys for zoom, page
//! navigation, and quitting.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use notify_debouncer_full::notify::RecursiveMode;
use notify_debouncer_full::{new_debouncer, DebounceEventResult};
use vecview_core::{Document, DrawCommand, OutputBackend, Page, PathSegment};
use vecview_output::{cell_px, detect_backend};
use vecview_renderer::Renderer;
use vecview_svg::SvgDocument;

#[cfg(feature = "html")]
#[cfg(any(unix, windows))]
mod control;
mod html;
mod raster;
mod render_worker;
mod search;

use render_worker::{RenderWorker, RenderedPage, ViewRequest};

/// Message to the redraw loop.
enum Msg {
    /// A watched file changed.
    Reload,
    /// Quit request (Ctrl-C, etc.).
    Quit,
    /// Key input.
    Key(KeyEvent),
    /// Mouse input (for text selection).
    Mouse(MouseEvent),
    /// A page finished rasterizing on the render worker.
    Rendered(Box<RenderedPage>),
    /// The worker opened (or reopened) the document and reports its page count, and the other files
    /// it is made of.
    Opened { pages: usize, deps: Vec<PathBuf> },
    /// A page's text layer, for copy mode.
    Text {
        page: usize,
        glyphs: Vec<vecview_pdf::Glyph>,
    },
    /// The matches the worker found on one page for the search tagged `seq`. `done` marks the last
    /// page.
    SearchPage {
        seq: u64,
        page: usize,
        hits: Vec<search::Match>,
        done: bool,
    },
    /// The worker failed; shown in the status line rather than aborting the session.
    WorkerError(String),
    /// Another program asked for this page (0-based) through the control socket (see `control`).
    GotoPage(usize),
    /// A line from the typst child's stderr (compile status / errors), shown in our status line
    /// instead of being written straight to the terminal (which corrupts the image in tmux splits).
    Typst(String),
}

/// The file's extension in lowercase, or an empty string.
fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Whether files with this extension are opened and drawn by the render worker.
fn opens_on_worker(ext: &str) -> bool {
    !worker_engine(ext).is_empty()
}

/// What draws files with this extension on the render worker. Empty for the ones it doesn't handle.
fn worker_engine(ext: &str) -> &'static str {
    #[cfg(feature = "html")]
    if html::is_html_ext(ext) {
        return "blitz";
    }
    if raster::is_raster_ext(ext) {
        return "image";
    }
    if ext == "pdf" {
        return "pdfium";
    }
    ""
}

fn unsupported(ext: &str) -> String {
    let html = if cfg!(feature = "html") {
        " / html"
    } else {
        ""
    };
    format!("unsupported extension: .{ext} (supported: svg / typ / md / pdf / png / jpg{html})")
}

/// Display source. SVG/Typst use per-page SVG files drawn by the GPU renderer; everything else is a
/// document the render worker opens and draws.
#[derive(Clone)]
enum Source {
    /// A single SVG file.
    Svg(PathBuf),
    /// Typst (`typst watch` emits `vecview-<stem>-<tag>-<p>-of-<total>.svg`, one file per page).
    /// `tag` is process-specific (PID). Opening the same document in multiple instances avoids
    /// output-path collisions, so instances don't fight over or delete each other's files.
    /// `total` is the page count of the current edition (0 until the first compile lands); see
    /// [`typst_current_total`].
    Typst {
        dir: PathBuf,
        stem: String,
        tag: u32,
        total: Arc<AtomicUsize>,
    },
    /// PDF, PNG/JPEG or HTML: opened and drawn by the render worker, reopened on every save.
    /// `deps` are the other files the document is made of (an HTML page's stylesheets and images);
    /// it is shared with the file watcher, which has to recognize them.
    Worker {
        file: PathBuf,
        deps: Arc<Mutex<Vec<PathBuf>>>,
    },
}

impl Source {
    /// SVG path for page `idx` (0-based) (SVG/Typst only; for worker documents, the document itself).
    fn page_path(&self, idx: usize) -> PathBuf {
        match self {
            Source::Svg(p) => p.clone(),
            Source::Typst { dir, stem, tag, .. } => {
                let total = self.page_count();
                dir.join(format!("vecview-{stem}-{tag}-{}-of-{total}.svg", idx + 1))
            }
            Source::Worker { file, .. } => file.clone(),
        }
    }

    /// SVG=1, Typst=the current edition's page count. Worker documents report theirs, handled in
    /// [`current_page_count`].
    fn page_count(&self) -> usize {
        match self {
            Source::Svg(_) | Source::Worker { .. } => 1,
            Source::Typst { total, .. } => {
                // Until the first compile has been seen, look on every call (cheap, and brief).
                if total.load(Ordering::Relaxed) == 0 {
                    self.refresh_typst_pages();
                }
                total.load(Ordering::Relaxed).max(1)
            }
        }
    }

    /// Typst only: take the newest edition's page count from the page-file names and delete the
    /// page files of every other edition. Call it once compilation has settled (a debounced
    /// reload), so an edition that is still being written is never mistaken for a stale one.
    fn refresh_typst_pages(&self) {
        let Source::Typst {
            dir,
            stem,
            tag,
            total,
        } = self
        else {
            return;
        };
        let Some(current) = typst_current_total(dir, stem, *tag) else {
            return;
        };
        total.store(current, Ordering::Relaxed);
        for (path, t) in typst_page_files(dir, stem, *tag) {
            if t != current {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// The directory to watch. For Typst, the output directory; otherwise, the directory holding
    /// the source file.
    fn watch_dir(&self) -> PathBuf {
        let base = match self {
            Source::Svg(p) => p.parent().map(Path::to_path_buf),
            Source::Typst { dir, .. } => Some(dir.clone()),
            Source::Worker { file, .. } => file.parent().map(Path::to_path_buf),
        };
        base.filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// On exit, clean up the temp files this instance created (Typst only). Because paths include
    /// the PID, files belonging to other instances (including other processes viewing the same
    /// document) are never deleted.
    fn cleanup(&self) {
        if let Source::Typst { dir, stem, tag, .. } = self {
            let prefix = format!("vecview-{stem}-{tag}-");
            if let Ok(rd) = std::fs::read_dir(dir) {
                for entry in rd.flatten() {
                    if let Some(n) = entry.file_name().to_str() {
                        if n.starts_with(&prefix) {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
    }

    /// Whether the changed path is something this source watches (a page file, or the document and
    /// its parts).
    fn owns(&self, path: &Path) -> bool {
        match self {
            Source::Svg(p) => path == p,
            Source::Worker { file, deps } => {
                path == file || deps.lock().unwrap().iter().any(|d| d == path)
            }
            Source::Typst { dir, stem, tag, .. } => {
                path.parent() == Some(dir.as_path())
                    && path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(|n| {
                            n.starts_with(&format!("vecview-{stem}-{tag}-")) && n.ends_with(".svg")
                        })
                        .unwrap_or(false)
            }
        }
    }
}

/// This instance's Typst page files in `dir`, as (path, total) where `total` is the page count of
/// the edition the file belongs to (`vecview-<stem>-<tag>-<p>-of-<total>.svg`).
fn typst_page_files(dir: &Path, stem: &str, tag: u32) -> Vec<(PathBuf, usize)> {
    let prefix = format!("vecview-{stem}-{tag}-");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let rest = name.to_str()?.strip_prefix(&prefix)?.strip_suffix(".svg")?;
            let (p, t) = rest.split_once("-of-")?;
            p.parse::<usize>().ok()?;
            Some((e.path(), t.parse().ok()?))
        })
        .collect()
}

/// The page count of the newest edition among this instance's page files, or None before the first
/// compile. typst only rewrites the pages whose content changed, so within an edition the files'
/// mtimes differ and can't tell which pages are current. The page count in the name can: a new page
/// count means new file names, and typst then writes every page of the edition. So the edition
/// holding the most recently written file is the current one, and its total is the page count.
fn typst_current_total(dir: &Path, stem: &str, tag: u32) -> Option<usize> {
    typst_page_files(dir, stem, tag)
        .into_iter()
        .filter_map(|(p, t)| Some((std::fs::metadata(&p).and_then(|m| m.modified()).ok()?, t)))
        .max()
        .map(|(_, t)| t)
}

/// The current page count. For worker documents, the value the worker reported; for SVG/Typst,
/// [`Source::page_count`].
fn current_page_count(source: &Source, doc_pages: usize) -> usize {
    match source {
        // Reported by the render worker as `Msg::Opened`; the main thread never opens the document.
        Source::Worker { .. } => doc_pages,
        other => other.page_count(),
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "vv",
    version,
    about = "vecview - display documents in the terminal at full quality"
)]
struct Args {
    /// File to display (SVG / Typst .typ / Markdown .md / PDF / HTML / PNG / JPEG).
    file: PathBuf,

    /// Initial zoom factor (%).
    #[arg(short, long, default_value_t = 100)]
    zoom: u32,

    /// Force the output backend [kitty|tmux|herdr|sixel|framebuffer]. Can also be set via the
    /// VECVIEW_BACKEND environment variable.
    #[arg(short, long)]
    backend: Option<String>,

    /// Supersampling factor (1..=4). In exchange for sharper tmux display, transfer size grows with
    /// the square of the factor, and under continuous operation the terminal may fail to keep up
    /// with image updates and crash. If unset, the VECVIEW_SCALE environment variable, otherwise 1
    /// (native scale). Use 2 or higher for sharpness if your terminal can handle it.
    #[arg(short, long)]
    scale: Option<u32>,

    /// Headless render mode. Draws one page to PNG without interaction and exits (the foundation
    /// for yazi / nvim integration). Requires `--size`. Output goes to `--output` (default stdout).
    #[arg(long)]
    render: bool,

    /// Output pixel size `WxH` for headless render (e.g. `800x1000`). Required with `--render`.
    #[arg(long)]
    size: Option<String>,

    /// Output destination for headless render. A PNG path, or `-` for stdout. Only valid with
    /// `--render` (default `-`).
    #[arg(short, long)]
    output: Option<String>,

    /// Page to render (1-based). Only valid with `--render` (default 1).
    #[arg(long, default_value_t = 1)]
    page: usize,

    /// Export the document to PDF and exit (Typst / Markdown only). Output goes to `--output`, or
    /// `<file>.pdf` next to the source by default.
    #[arg(long)]
    pdf: bool,

    /// Print the text of every page to stdout and exit (PDF / Typst / Markdown). Each page is
    /// followed by a form feed, so the count of form feeds is the page count. For editor
    /// integration, e.g. finding which page holds the text under the cursor.
    #[arg(long)]
    text: bool,

    /// Don't let an editor turn the pages: open no control socket (see "Turning pages from another
    /// program" in docs/usage.md). For looking at a document while editing its source elsewhere
    /// without the view jumping to the cursor's page.
    #[arg(long)]
    no_follow: bool,
}

fn main() -> Result<()> {
    // For the VECVIEW_TIMING startup figure below. Taken first so it covers argument parsing,
    // opening the document, and backend setup — everything before the first page appears.
    let t_start = Instant::now();
    let args = Args::parse();
    // Seed the rendering/terminal variables from the config file before anything reads them (each
    // reader caches its first lookup). Still single-threaded here, as `set_var` requires.
    apply_config_env();
    disable_vk_device_select();
    let scale = resolve_scale(args.scale);
    // Output backend: CLI argument > VECVIEW_BACKEND environment variable (auto-detected if unset).
    let backend_choice = args
        .backend
        .clone()
        .or_else(|| std::env::var("VECVIEW_BACKEND").ok());

    // Diagnostic mode: with VECVIEW_PROBE=1, print the sizes the terminal reports and exit (for
    // investigating resolution).
    if std::env::var_os("VECVIEW_PROBE").is_some() {
        probe_and_exit(backend_choice.as_deref(), scale);
    }

    if !args.file.exists() {
        bail!("file not found: {}", args.file.display());
    }

    // Headless render mode (--render): draw one page to PNG with no terminal and no interaction,
    // then exit immediately. The foundation a yazi previewer or nvim plugin uses to "produce a
    // single image at a given size."
    if args.render {
        return render_headless(&args);
    }

    let ext = extension(&args.file);

    // Text dump mode (--text): every page's text layer, no terminal/interaction.
    if args.text {
        return dump_text(&args.file, &ext);
    }

    // PDF export mode (--pdf): compile Typst/Markdown to PDF and exit, no terminal/interaction.
    if args.pdf {
        let out = match args.output.as_deref() {
            Some(o) if o != "-" => PathBuf::from(o),
            _ => args.file.with_extension("pdf"),
        };
        export_to_pdf(&args.file, &ext, &out)?;
        eprintln!("vecview: exported PDF -> {}", out.display());
        return Ok(());
    }

    // PDF is drawn directly with pdfium (the pdftocairo->SVG->usvg path shifts figures due to a
    // double-application-of-transform bug on nested <use>). The document itself lives on the render
    // worker's thread and is never touched from here — see `render_worker` for why that matters.
    // The page count arrives as `Msg::Opened` once the worker has it.
    let mut doc_pages: usize = 1;
    // The mtime of the PDF as last loaded. pdfium keeps the file open, so a render's read bumps the
    // atime and re-fires notify; this lets the reload path skip reopening when the file didn't
    // actually change, breaking that self-trigger loop (mirrors the SVG/Typst mtime guard).
    let mut doc_mtime: Option<SystemTime> = None;

    // Typst launches `typst watch` to generate SVG. SVG is watched as-is.
    let (source, mut child) = match ext.as_str() {
        "typ" => {
            let (source, child) = spawn_typst_watch(&args.file)?;
            (source, Some(child))
        }
        "md" | "markdown" => {
            let (source, child) = spawn_markdown_watch(&args.file)?;
            (source, Some(child))
        }
        "svg" => {
            let canonical = canonicalize(&args.file).unwrap_or_else(|_| args.file.clone());
            (Source::Svg(canonical), None)
        }
        e if opens_on_worker(e) => {
            let file = canonicalize(&args.file).unwrap_or_else(|_| args.file.clone());
            doc_mtime = mtime_of(&file);
            (
                Source::Worker {
                    file,
                    deps: Arc::default(),
                },
                None,
            )
        }
        other => bail!("{}", unsupported(other)),
    };

    let backend = detect_backend(backend_choice.as_deref());
    // The GPU renderer is used only for SVG/Typst vector drawing, so don't initialize it for
    // documents the worker draws.
    let renderer = if matches!(source, Source::Worker { .. }) {
        None
    } else {
        Some(Renderer::new().context("renderer initialization")?)
    };
    eprintln!(
        "vecview: backend={} | {} | {}",
        backend.name(),
        renderer
            .as_ref()
            .map(|r| format!("GPU={}", r.adapter_info))
            .unwrap_or_else(|| format!("engine={}", worker_engine(&ext))),
        source.watch_dir().display()
    );
    // Build the key bindings from the config file plus defaults.
    let keymap = Keymap::load();
    let help_key = keymap
        .help
        .iter()
        .find(|(n, _)| *n == "help")
        .and_then(|(_, k)| k.first().cloned())
        .unwrap_or_else(|| "?".to_string());
    eprintln!(
        "controls: press {help_key} for help (keys can be changed in {})",
        config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );

    // File watching (watch the parent directory NonRecursive so atomic renames aren't missed).
    // Changes other than the target source's page files (temp_dir noise, etc.) are ignored.
    let (tx, rx) = mpsc::channel::<Msg>();
    let watch_tx = tx.clone();
    let owns_source = source.clone();
    let mut debouncer = new_debouncer(
        Duration::from_millis(200),
        None,
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                let hit = events
                    .iter()
                    .any(|ev| ev.paths.iter().any(|p| owns_source.owns(p)));
                if hit {
                    let _ = watch_tx.send(Msg::Reload);
                }
            }
        },
    )?;
    debouncer.watch(source.watch_dir(), RecursiveMode::NonRecursive)?;

    let quit_tx = tx.clone();
    ctrlc::set_handler(move || {
        let _ = quit_tx.send(Msg::Quit);
    })
    .context("Ctrl-C handler setup")?;

    // PDF, image and HTML rendering runs on its own thread. Once it exists it is the
    // only thing in the process permitted to touch pdfium (see `render_worker`).
    let mut worker = match &source {
        Source::Worker { file, .. } => Some(RenderWorker::spawn(file.clone(), tx.clone())),
        _ => None,
    };
    // Ordinal of the display request in flight, so a frame overtaken by a newer request is dropped
    // instead of flashing a page the user has already moved off.
    let mut display_seq: u64 = 0;
    // Where a click landed while the PDF text layer was still being fetched, so the caret can be
    // placed once it arrives.
    let mut pending_click: Option<(u16, u16)> = None;
    // Tag of the newest search, so results of a replaced one are recognized and dropped.
    let mut search_seq: u64 = 0;

    // Drain the typst child's stderr on a thread and forward each line as a message, so its compile
    // status/errors appear in our status line rather than being written straight to the terminal
    // (which interleaves with the image and garbles tmux split panes).
    if let Some(stderr) = child.as_mut().and_then(|c| c.stderr.take()) {
        let log_tx = tx.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stderr).lines() {
                match line {
                    Ok(l) => {
                        if log_tx.send(Msg::Typst(l)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    // If a TTY, run interactively (raw mode + key input thread).
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdout());
    // Let an editor in another pane or window turn the pages (see `control`). Held to the end of
    // the session: dropping it removes the socket.
    #[cfg(any(unix, windows))]
    let _control = if interactive && !args.no_follow {
        control::listen(&args.file, tx.clone(), Msg::GotoPage)
    } else {
        None
    };
    if interactive {
        crossterm::terminal::enable_raw_mode().ok();
        // Detect the terminal cell size now, while we have exclusive stdin in raw mode — it may send
        // a `CSI 16 t` query and read the reply, which must not race the key-input thread below. The
        // result is cached for available_area()/cell_footprint().
        let _ = cell_px();
        // Enable mouse reporting for text selection (disabled on exit).
        crossterm::execute!(std::io::stdout(), EnableMouseCapture).ok();
        let key_tx = tx.clone();
        std::thread::spawn(move || loop {
            match crossterm::event::read() {
                Ok(Event::Key(k)) => {
                    if key_tx.send(Msg::Key(k)).is_err() {
                        break;
                    }
                }
                Ok(Event::Mouse(m)) => {
                    if key_tx.send(Msg::Mouse(m)).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        });
    }

    // Switch to the alternate screen (restore terminal state on exit, leaving no drawn images
    // behind).
    backend.enter().ok();

    let mut state = ViewState {
        page: 0,
        zoom: args.zoom.clamp(ZOOM_MIN, ZOOM_MAX),
        center: None,
        last_vw: 0.0,
        last_vh: 0.0,
        scale,
        pending_fit: None,
        help: false,
        copy: None,
        last_viewport: None,
        status: None,
        search: None,
        search_input: None,
    };
    // The last drawn (page, mtime). Reading the SVG on every draw changes its atime and re-fires
    // notify (self-trigger), so we skip drawing if the page is the same and the mtime is unchanged.
    let mut last_render: Option<(usize, SystemTime)> = None;
    // Base image (before the selection overlay) reused across caret moves in copy mode.
    let mut base_frame: Option<BaseFrame> = None;
    // Recently rendered page frames, so page flips (and prefetched neighbors) skip re-rasterizing.
    let mut cache = FrameCache::default();

    // Pages already asked of the worker whose frames haven't come back yet, so a later idle slice
    // doesn't ask for the same page twice.
    let mut inflight: Vec<usize> = Vec::new();

    // Initial draw (a .typ may not exist yet since it's still being generated).
    render_current(
        &source,
        worker.as_mut(),
        &mut state,
        renderer.as_ref(),
        backend.as_ref(),
        &mut last_render,
        &mut base_frame,
        &mut cache,
        &mut display_seq,
    );
    // The neighbors are warmed by the idle prefetch in the loop below (`pending_prefetch` starts
    // set), not here, so startup shows the first page without first rendering pages nobody asked for.
    //
    // For PDF the first frame is still rasterizing on the worker, so the startup figure is reported
    // when it actually reaches the screen (see the `Msg::Rendered` arm), not here.
    let mut startup_at = Some(t_start);
    if !matches!(source, Source::Worker { .. }) {
        report_startup(&mut startup_at);
    }

    // tmux passthrough sixel gets cleared by tmux, so we time out the input wait and periodically
    // resend the most recent frame to restore it. The interval is VECVIEW_REDRAW_MS (default
    // 1000ms, minimum 100ms).
    let refresh = if backend.wants_periodic_redraw() {
        Some(Duration::from_millis(redraw_interval_ms()))
    } else {
        None
    };

    // Rate-limit image transfer. Streaming a large image to the terminal every frame on a key
    // hold (zoom/pan/caret) lets the producer outpace the consumer (especially terminals over
    // tmux), overflowing the input buffer and crashing the terminal itself. During continuous
    // input, throttle to at most 1/MIN_FRAME, and when input stops draw the final state once
    // (debounce). The interval is VECVIEW_MIN_FRAME_MS (default 80ms ≈ 12fps, minimum 16ms).
    // Over tmux passthrough (placeholder / sixel) transfer is heavy and images pile up on the
    // terminal side, so be more conservative by default. Direct placement is native and light, so
    // a smaller value is fine.
    let min_frame_default =
        if backend.name().contains("placeholder") || backend.name().contains("tmux") {
            200
        } else {
            80
        };
    let min_frame = Duration::from_millis(min_frame_ms(min_frame_default));
    let mut last_draw: Option<Instant> = None;
    let mut pending_full = false; // A full redraw (GPU re-rasterization) is pending.
    let mut pending_overlay = false; // A lightweight overlay redraw is pending.
    let mut pending_prefetch = true; // Neighbor pages want warming once input goes quiet.
    let mut last_sixel = Instant::now(); // Previous time of the periodic sixel redraw.

    // With tmux placeholder kitty, switching to another window leaves the image stuck in the
    // foreground window's pane, because the terminal doesn't clip images per tmux window. Optionally
    // poll whether our own window is visible (via $TMUX_PANE's window_active) and clear the image
    // when hidden / redraw when it returns.
    //
    // This polling is OFF by default: each tick runs `tmux display-message`, and that query makes
    // tmux refresh the client, which forces the terminal (Ghostty) to recomposite the large
    // placeholder image — pinning a CPU core even while idle. Enable it with VECVIEW_VIS_POLL_MS=<ms>
    // only if the lingering-image-on-window-switch bothers you and your terminal tolerates it.
    let kitty_ph = backend.name().contains("placeholder");
    let vis_pane = std::env::var("TMUX_PANE").ok();
    let vis_poll = vis_poll_ms().map(Duration::from_millis);
    let mut last_vis_poll = Instant::now();
    let mut was_visible = true;

    loop {
        // Next input-wait duration: the shortest of the periodic sixel redraw, visibility polling,
        // and the deadline of a pending draw that's being throttled.
        let wait = {
            let mut w = refresh;
            // A pending draw contributes its (throttled) deadline only when we could actually draw
            // it. While our tmux window is hidden, drawing is suppressed (see the draw decision),
            // so the pending flag must NOT drive the wait toward zero — otherwise the deadline is
            // perpetually "now", recv_timeout(0) returns immediately, and the loop spins a full
            // core until the window returns. When hidden, only the visibility poll (below) wakes us.
            let can_attempt_draw = !kitty_ph || was_visible;
            if (pending_full || pending_overlay) && can_attempt_draw {
                let remaining = last_draw
                    .map(|t| min_frame.saturating_sub(Instant::now().duration_since(t)))
                    .unwrap_or(Duration::ZERO);
                w = Some(w.map_or(remaining, |x| x.min(remaining)));
            }
            if let (true, Some(vp)) = (kitty_ph && vis_pane.is_some(), vis_poll) {
                let remaining = vp.saturating_sub(Instant::now().duration_since(last_vis_poll));
                w = Some(w.map_or(remaining, |x| x.min(remaining)));
            }
            // A pending prefetch wakes us a little after the last draw. Held/repeated flips keep
            // arriving faster than this, so they never hit the timeout and never pay for a prefetch.
            if let Some(remaining) = prefetch_delay(
                pending_prefetch,
                can_attempt_draw,
                pending_full || pending_overlay,
                state.help || state.copy.is_some(),
                last_draw.map(|t| t.elapsed()),
            ) {
                w = Some(w.map_or(remaining, |x| x.min(remaining)));
            }
            w
        };

        // Receive input (with a timeout if there's a wait duration). On timeout, proceed to the
        // draw decision with msgs empty.
        let msgs: Vec<Msg> = match wait {
            Some(d) => match rx.recv_timeout(d) {
                Ok(first) => drain_burst(first, &rx),
                Err(mpsc::RecvTimeoutError::Timeout) => Vec::new(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(first) => drain_burst(first, &rx),
                Err(_) => break,
            },
        };

        let mut quit = false;
        let mut reload = false;
        let mut dirty = false; // A key action etc. requires a full redraw (GPU re-rasterization) of the normal display.
        let mut overlay_only = false; // Only the copy-mode caret/selection changed = lightweight redraw reusing the base image.
        let mut help_changed = false; // Help visibility was toggled.

        let pages = current_page_count(&source, doc_pages);
        // Whether this iteration woke on a message rather than on the wait deadline. The idle
        // prefetch below only runs on a timeout, i.e. once input has actually stopped.
        let had_input = !msgs.is_empty();
        for m in msgs {
            match m {
                Msg::Quit => {
                    quit = true;
                    break;
                }
                Msg::Key(k) => {
                    if !matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                        continue;
                    }
                    // While a query is being typed, every key edits it.
                    if let Some(mut input) = state.search_input.take() {
                        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                        match k.code {
                            KeyCode::Enter => {
                                if start_search(
                                    input,
                                    true,
                                    &mut state,
                                    worker.as_ref(),
                                    &source,
                                    &args.file,
                                    &mut search_seq,
                                ) {
                                    dirty = true;
                                }
                                overlay_only = true;
                                continue;
                            }
                            KeyCode::Esc => cancel_search_input(&mut state),
                            KeyCode::Char('c') if ctrl => cancel_search_input(&mut state),
                            // Deleting past the start closes the prompt, as in vim and less.
                            KeyCode::Backspace => match input.pop() {
                                Some(_) => state.search_input = Some(input),
                                None => cancel_search_input(&mut state),
                            },
                            KeyCode::Char('u') if ctrl => state.search_input = Some(String::new()),
                            KeyCode::Char(c) if !ctrl => {
                                input.push(c);
                                state.search_input = Some(input);
                            }
                            _ => state.search_input = Some(input),
                        }
                        // Only the bottom line changes, so leave the image alone.
                        draw_overlay_text(backend.as_ref(), &mut state);
                        continue;
                    }
                    // While in copy mode, consume keys there (don't let them collide with normal navigation).
                    if let Some(mut cm) = state.copy.take() {
                        match handle_copy_key(&k, &mut cm) {
                            CopyOutcome::Yank => {
                                let text = cm.selected_text();
                                let n = text.chars().count();
                                copy_to_clipboard(&text);
                                state.status = Some(format!("copied {n} chars"));
                                overlay_only = true; // Don't put cm back = exit. View is unchanged, so lightweight redraw.
                            }
                            CopyOutcome::Exit => overlay_only = true,
                            CopyOutcome::Redraw => {
                                state.copy = Some(cm);
                                overlay_only = true; // Only caret/selection changed = no GPU redraw.
                            }
                            CopyOutcome::Ignore => state.copy = Some(cm),
                        }
                        continue;
                    }
                    // Esc clears the highlighted matches. Checked before the bindings so that a
                    // reader who bound Esc to quit leaves the search first, not the viewer.
                    if k.code == KeyCode::Esc && state.search.is_some() && !state.help {
                        clear_search(&mut state, worker.as_ref());
                        overlay_only = true;
                        continue;
                    }
                    match keymap.action_in(&k, state.search.is_some()) {
                        Some(Action::Quit) => {
                            quit = true;
                            break;
                        }
                        Some(Action::ToggleHelp) => {
                            state.help = !state.help;
                            help_changed = true;
                        }
                        // While help is shown, any key closes it (and that keypress is consumed).
                        _ if state.help => {
                            state.help = false;
                            help_changed = true;
                        }
                        Some(Action::EnterCopyMode) => {
                            // PDF: the document is on the worker thread, so the text layer is
                            // requested and copy mode opens when it arrives as `Msg::Text`.
                            if let Some(w) = worker.as_ref() {
                                w.text(state.page);
                                state.status = Some("reading text layer...".to_string());
                                overlay_only = true;
                            } else {
                                match build_text_layer(&source, &args.file, state.page) {
                                    Ok(glyphs) => match CopyMode::new(glyphs) {
                                        Some(cm) => state.copy = Some(cm),
                                        None => {
                                            state.status =
                                                Some("no selectable text on this page".to_string())
                                        }
                                    },
                                    Err(e) => {
                                        state.status = Some(format!("text layer error: {e:#}"))
                                    }
                                }
                                dirty = true;
                            }
                        }
                        Some(Action::Search) => {
                            state.search_input = Some(String::new());
                            draw_overlay_text(backend.as_ref(), &mut state);
                        }
                        Some(Action::SearchNext | Action::SearchPrev)
                            if state.search.as_ref().is_some_and(|s| s.stale) =>
                        {
                            let query = state.search.take().map(|s| s.query).unwrap_or_default();
                            if start_search(
                                query,
                                true,
                                &mut state,
                                worker.as_ref(),
                                &source,
                                &args.file,
                                &mut search_seq,
                            ) {
                                dirty = true;
                            }
                            overlay_only = true;
                        }
                        Some(a @ (Action::SearchNext | Action::SearchPrev)) => {
                            let forward = matches!(a, Action::SearchNext);
                            match state.search.as_mut().map(|s| s.step(forward)) {
                                Some(true) => {
                                    if show_match(&mut state) {
                                        dirty = true;
                                    } else {
                                        overlay_only = true;
                                    }
                                }
                                // Nothing found (yet): the status line already says so.
                                Some(false) => {}
                                None => {
                                    state.status =
                                        Some("nothing to repeat: search first".to_string());
                                    overlay_only = true;
                                }
                            }
                        }
                        Some(Action::ExportPdf) => {
                            let out = args.file.with_extension("pdf");
                            match export_to_pdf(&args.file, &ext, &out) {
                                Ok(()) => {
                                    state.status =
                                        Some(format!("exported PDF -> {}", out.display()))
                                }
                                Err(e) => state.status = Some(format!("PDF export failed: {e:#}")),
                            }
                            overlay_only = true;
                        }
                        Some(action) => {
                            apply_action(action, pages, &mut state);
                            dirty = true;
                        }
                        None => {}
                    }
                }
                Msg::Mouse(m) => {
                    match m.kind {
                        // Press: if not in copy mode, build the text layer, enter it, and anchor on the nearest character.
                        MouseEventKind::Down(MouseButton::Left) => {
                            if state.copy.is_none() {
                                if let Some(w) = worker.as_ref() {
                                    // PDF: the text layer comes from the worker, so remember where
                                    // the click landed and place the caret once it arrives.
                                    w.text(state.page);
                                    pending_click = Some((m.column, m.row));
                                } else if let Ok(glyphs) =
                                    build_text_layer(&source, &args.file, state.page)
                                {
                                    state.copy = CopyMode::new(glyphs);
                                }
                            }
                            if let Some(idx) = mouse_to_glyph(&state, m.column, m.row) {
                                if let Some(cm) = state.copy.as_mut() {
                                    cm.cursor = idx;
                                    cm.anchor = Some(idx);
                                    dirty = true;
                                }
                            }
                        }
                        // Drag: extend the caret (keep the anchor).
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if let Some(idx) = mouse_to_glyph(&state, m.column, m.row) {
                                if let Some(cm) = state.copy.as_mut() {
                                    cm.cursor = idx;
                                    overlay_only = true; // Only the selection changed = lightweight redraw.
                                }
                            }
                        }
                        // Release: if we actually dragged (there's a range), copy and exit.
                        // A single click just places the caret and continues (then you can select with the keyboard).
                        MouseEventKind::Up(MouseButton::Left) => {
                            if let Some(cm) = state.copy.take() {
                                let drag = matches!(cm.anchor, Some(a) if a != cm.cursor);
                                if drag {
                                    let text = cm.selected_text();
                                    let n = text.chars().count();
                                    copy_to_clipboard(&text);
                                    state.status = Some(format!("copied {n} chars"));
                                } else {
                                    state.copy = Some(cm);
                                }
                                overlay_only = true; // View unchanged = lightweight redraw.
                            }
                        }
                        // Wheel: page turn (down = next page, up = previous page). Redraw only when
                        // the page actually changes. In copy mode, glyph coordinates go stale, so exit.
                        MouseEventKind::ScrollDown => {
                            let prev = state.page;
                            apply_action(Action::NextPage, pages, &mut state);
                            if state.page != prev {
                                state.copy = None;
                                dirty = true;
                            }
                        }
                        MouseEventKind::ScrollUp => {
                            let prev = state.page;
                            apply_action(Action::PrevPage, pages, &mut state);
                            if state.page != prev {
                                state.copy = None;
                                dirty = true;
                            }
                        }
                        _ => {}
                    }
                }
                Msg::Reload => reload = true,
                Msg::GotoPage(p) => {
                    let p = p.min(pages.saturating_sub(1));
                    if p != state.page {
                        state.page = p;
                        state.center = None;
                        state.copy = None; // Its glyphs belong to the page being left.
                        dirty = true;
                    }
                }
                Msg::Typst(line) => {
                    // Surface typst/cmarker output in our status line. Show errors; clear on a clean
                    // compile. Ignore the routine "watching…/writing to…" chatter.
                    let l = line.trim();
                    let low = l.to_ascii_lowercase();
                    if low.contains("error") {
                        let shown: String = l.chars().take(200).collect();
                        state.status = Some(shown);
                        overlay_only = true;
                    } else if low.contains("compiled successfully") {
                        // Clear any previous error message (empty status blanks the line once).
                        state.status = Some(String::new());
                        overlay_only = true;
                    }
                }
                Msg::Rendered(frame) => {
                    inflight.retain(|p| *p != frame.page);
                    let shown = accept_rendered(
                        *frame,
                        &mut state,
                        backend.as_ref(),
                        &mut base_frame,
                        &mut cache,
                        display_seq,
                    );
                    if shown {
                        // First page on screen: this is where the startup figure is finally true.
                        report_startup(&mut startup_at);
                        // The image is already on screen, so paint the status line over it directly
                        // instead of flagging a redraw. Flagging one would re-enter the draw path,
                        // which — with `center` now set by this very frame — counts as a
                        // non-cacheable view and would post a fresh render request, whose result
                        // would flag another redraw, and so on without end.
                        draw_overlay_text(backend.as_ref(), &mut state);
                        pending_full = false;
                        pending_overlay = false;
                        last_draw = Some(Instant::now());
                        pending_prefetch = true;
                    }
                }
                Msg::Opened { pages, deps: found } => {
                    doc_pages = pages;
                    if let Source::Worker { deps, .. } = &source {
                        // The document's other files may live elsewhere. A directory that doesn't
                        // exist can't be watched, and that is fine.
                        for dir in found.iter().filter_map(|f| f.parent()) {
                            if dir != source.watch_dir() {
                                let _ = debouncer.watch(dir, RecursiveMode::NonRecursive);
                            }
                        }
                        let known = std::mem::replace(&mut *deps.lock().unwrap(), found.clone());
                        // New ones count toward the document's mtime from now on; note the new
                        // value so that their joining doesn't look like a change. With the same
                        // set, leave it: a save during the reload must still be noticed.
                        if known != found {
                            doc_mtime = page_mtime(&source, 0);
                        }
                    }
                    // Only a reopen that left the view past the end of a now-shorter document needs
                    // a redraw. Flagging one unconditionally would repeat the very first page: the
                    // initial draw has already asked for it by the time this arrives.
                    if state.page >= doc_pages {
                        state.page = doc_pages.saturating_sub(1);
                        state.center = None;
                        dirty = true;
                    }
                }
                Msg::Text { page, glyphs } => {
                    if page == state.page {
                        state.status = None;
                        match CopyMode::new(glyphs) {
                            Some(mut cm) => {
                                // Finish a click that arrived before the text layer did.
                                if let Some((col, row)) = pending_click.take() {
                                    state.copy = Some(cm);
                                    if let Some(idx) = mouse_to_glyph(&state, col, row) {
                                        if let Some(c) = state.copy.as_mut() {
                                            c.cursor = idx;
                                            c.anchor = Some(idx);
                                        }
                                    }
                                } else {
                                    cm.cursor = cm.cursor.min(cm.glyphs.len().saturating_sub(1));
                                    state.copy = Some(cm);
                                }
                                dirty = true;
                            }
                            None => {
                                pending_click = None;
                                state.status = Some("no selectable text on this page".to_string());
                                overlay_only = true;
                            }
                        }
                    }
                }
                Msg::SearchPage {
                    seq,
                    page,
                    hits,
                    done,
                } => {
                    match take_search_page(&mut state, seq, page, hits, done) {
                        Some((true, _)) => dirty = true,
                        Some((false, true)) => overlay_only = true,
                        // Only the count changed.
                        Some((false, false)) if !state.help && state.search_input.is_none() => {
                            draw_overlay_text(backend.as_ref(), &mut state)
                        }
                        _ => {}
                    }
                }
                Msg::WorkerError(e) => {
                    // A failed job yields no frame, so anything recorded as in flight would stay
                    // recorded forever and those pages would never be asked for again. Clearing is
                    // safe: a page already warm is skipped by the cache check anyway.
                    inflight.clear();
                    state.status = Some(format!("render error: {e}"));
                    overlay_only = true;
                }
            }
        }

        // Quit takes priority over re-conversion/drawing within the burst (exit before heavy work).
        if quit {
            break;
        }

        if reload {
            if let Source::Worker { .. } = &source {
                // Reopen only when the file's mtime actually changed. pdfium holds the file open, so
                // rendering bumps its atime and re-fires notify; without this guard the reopen +
                // redraw would self-trigger endlessly (pegging a core) after any regeneration of the
                // PDF. mtime is unchanged by our own reads, so the spurious reloads are skipped here.
                let current = page_mtime(&source, 0);
                if current.is_some() && current != doc_mtime {
                    doc_mtime = current;
                    // The worker owns the document, so it does the reopening and reports the new
                    // page count as `Msg::Opened` (which also clamps the current page). Frames
                    // rendered from the old edition are keyed by the old mtime, so they can't be
                    // mistaken for current ones, but drop them anyway to reclaim the memory.
                    cache.clear();
                    inflight.clear();
                    if let Some(w) = worker.as_ref() {
                        w.reopen();
                    }
                    dirty = true;
                }
            } else {
                // We're past compilation (debounced), so it's safe here to take the new page count
                // and delete the previous edition's pages (we're not mid-write).
                source.refresh_typst_pages();
                // If the edition shrank and the page number exceeds the current count, clamp it
                // (same as on the PDF side).
                let pc = current_page_count(&source, doc_pages);
                if state.page >= pc {
                    state.page = pc - 1;
                    state.center = None;
                }
                // For SVG/Typst, drawing changes the atime and re-fires notify (self-trigger).
                // Skip drawing if the page is unchanged and the mtime is the same.
                let path = source.page_path(state.page);
                let current = mtime_of(&path);
                let unchanged = current.is_none()
                    || (last_render.map(|(p, _)| p) == Some(state.page)
                        && current == last_render.map(|(_, m)| m));
                if !unchanged {
                    dirty = true;
                }
            }
            // If a reload changed the content, copy-mode glyph coordinates go stale, so exit.
            // The rendered pages also changed, so drop the frame cache (its entries key on the old
            // mtime and would otherwise linger until evicted).
            if dirty {
                state.copy = None;
                cache.clear();
                // The matches moved with the content. The worker looks again in the background
                // without moving the view; Typst waits for the reader to ask (see `Search::stale`).
                if worker.is_some() {
                    if let Some(s) = state.search.take() {
                        start_search(
                            s.query,
                            false,
                            &mut state,
                            worker.as_ref(),
                            &source,
                            &args.file,
                            &mut search_seq,
                        );
                    }
                } else if let Some(s) = state.search.as_mut() {
                    s.hits.clear();
                    s.current = None;
                    s.stale = true;
                }
            }
        }

        // Fold the draws needed this iteration into pending flags (actual drawing happens later,
        // rate-limited).
        if dirty {
            pending_full = true;
        }
        if overlay_only {
            pending_overlay = true;
        }
        // Right after closing help, the image needs to be redrawn.
        if help_changed && !state.help {
            pending_full = true;
        }

        // Draw decision. While help is shown, suppress image drawing (to prevent flicker; the
        // latest appears once it's closed), and throttle image drawing by min_frame so we don't
        // outpace the terminal (flood = crash prevention).
        if state.help {
            if help_changed {
                draw_help(backend.as_ref(), &keymap);
            }
            // Don't accumulate while shown (it's re-set via help_changed when closed).
            pending_full = false;
            pending_overlay = false;
        } else if (pending_full || pending_overlay) && (!kitty_ph || was_visible) {
            // Don't draw while our own window is hidden (prevents the image lingering on the
            // foreground window). Keep the pending flags and draw once it becomes visible again.
            let now = Instant::now();
            let can_draw = last_draw.is_none_or(|t| now.duration_since(t) >= min_frame);
            if can_draw {
                let mut full_drawn = false;
                if pending_full {
                    render_current(
                        &source,
                        worker.as_mut(),
                        &mut state,
                        renderer.as_ref(),
                        backend.as_ref(),
                        &mut last_render,
                        &mut base_frame,
                        &mut cache,
                        &mut display_seq,
                    );
                    full_drawn = true;
                } else if !redraw_overlay(backend.as_ref(), &state, &base_frame)
                    && has_overlay(&state)
                {
                    // Lightweight copy-mode redraw. Falling back to a full draw is only right when
                    // the selection is what needs repainting; outside copy mode this branch means
                    // "only the status line changed", and the page image on screen is still correct,
                    // so re-rasterizing it would be pure latency (`draw_overlay_text` below repaints
                    // the line by itself).
                    render_current(
                        &source,
                        worker.as_mut(),
                        &mut state,
                        renderer.as_ref(),
                        backend.as_ref(),
                        &mut last_render,
                        &mut base_frame,
                        &mut cache,
                        &mut display_seq,
                    );
                    full_drawn = true;
                }
                // Print the copy-mode status / control hint on the bottom line.
                draw_overlay_text(backend.as_ref(), &mut state);
                last_draw = Some(now);
                pending_full = false;
                pending_overlay = false;
                // The current page is on screen, so the neighbors are worth warming — but only once
                // input goes quiet (see the idle-prefetch block below). Rasterizing them here would
                // run before the next message is read, so during a held or repeated page flip it
                // adds a full page render to every flip instead of filling an idle gap. Skipped in
                // copy mode (a lightweight overlay redraw takes the branch above, not a full draw).
                if full_drawn && state.copy.is_none() {
                    pending_prefetch = true;
                }
            }
            // If not can_draw, leave it pending. The wait deadline will wake us, so it's drawn next iteration.
        }

        // Idle prefetch: input has stopped and nothing is waiting to be drawn, so warm ONE neighbor
        // page. Doing a single page per idle slice is what keeps the loop responsive — a keypress
        // arriving mid-warm waits for one page render, not for the whole neighborhood — and further
        // idle slices finish the rest.
        if !had_input
            && prefetch_delay(
                pending_prefetch,
                !kitty_ph || was_visible,
                pending_full || pending_overlay,
                state.help || state.copy.is_some(),
                last_draw.map(|t| t.elapsed()),
            ) == Some(Duration::ZERO)
        {
            pending_prefetch = prefetch_neighbors(
                &source,
                worker.as_ref(),
                &state,
                renderer.as_ref(),
                backend.as_ref(),
                &mut cache,
                pages,
                &mut inflight,
            );
        }

        // Periodic sixel redraw (restoring an image cleared by tmux). At the refresh interval,
        // independent of the draw rate.
        if let Some(r) = refresh {
            let now = Instant::now();
            if !state.help && now.duration_since(last_sixel) >= r {
                let _ = backend.redraw();
                last_sixel = now;
            }
        }

        // Visibility polling (countering cross-window lingering of tmux placeholder). Clear the
        // image when hidden, redraw when it returns.
        if let (true, Some(vp)) = (kitty_ph, vis_poll) {
            if let Some(pane) = vis_pane.as_deref() {
                let now = Instant::now();
                if now.duration_since(last_vis_poll) >= vp {
                    last_vis_poll = now;
                    if let Some(visible) = pane_window_active(pane) {
                        if !visible && was_visible {
                            // Switched to another window: clear the transferred image to stop it lingering in the foreground.
                            let _ = backend.clear();
                            was_visible = false;
                        } else if visible && !was_visible {
                            // Returned: redraw to restore the image.
                            was_visible = true;
                            pending_full = true;
                        }
                    }
                }
            }
        }
    }

    // Cleanup: disable mouse capture + leave raw mode + restore the terminal + stop the typst child process.
    if interactive {
        crossterm::execute!(std::io::stdout(), DisableMouseCapture).ok();
        crossterm::terminal::disable_raw_mode().ok();
    }
    backend.leave().ok();
    if let Some(child) = child.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    // Clean up the temp files this instance wrote to /tmp (PID-tagged, so other instances are untouched).
    source.cleanup();

    Ok(())
}

/// Current display state. `zoom` is a % relative to the fit factor. `center` is the viewport
/// center (page coordinates; None means page center). `last_vw`/`vh` are the most recent viewport
/// dimensions (the basis for pan amounts).
struct ViewState {
    page: usize,
    zoom: u32,
    center: Option<(f32, f32)>,
    last_vw: f32,
    last_vh: f32,
    /// Supersampling factor (1..=4). Multiplies the render resolution.
    scale: u32,
    /// Request to fit to the content boundary on the next draw (at draw time, the content bbox is
    /// consulted and reflected into zoom/center).
    pending_fit: Option<Fit>,
    /// Whether help (the shortcut list) is being shown.
    help: bool,
    /// Text selection (copy mode). None means normal display.
    copy: Option<CopyMode>,
    /// The most recently drawn in-page viewport [x, y, w, h]. Used to inverse-map mouse coords to page coords.
    last_viewport: Option<[f32; 4]>,
    /// The most recent copy-result message (printed once on the status line).
    status: Option<String>,
    /// The search whose matches are highlighted, if any.
    search: Option<Search>,
    /// The query being typed after `/`. While set, keys go to it.
    search_input: Option<String>,
}

/// A search over the whole document and the matches found so far.
struct Search {
    /// The query as typed, for the status line.
    query: String,
    /// Tags the results that belong to this search; results of an earlier one are ignored.
    seq: u64,
    /// (page, rectangles) of every match, ordered by page and then by position on the page.
    hits: Vec<(usize, search::Match)>,
    /// Index into `hits` of the match shown as current.
    current: Option<usize>,
    /// Every page has been searched.
    done: bool,
    /// Move to the first match once one is found. Set for a search the reader started, not for
    /// one repeated because the document changed.
    jump: bool,
    /// The document changed and the matches were dropped, to be looked for again on the next `n`
    /// or `N`. Used where searching means a full Typst compile on this thread: repeating it on
    /// every save would hold up the very preview the save is meant to refresh.
    stale: bool,
}

impl Search {
    /// Add one page's matches, keeping `hits` in page order. Returns whether this set the first
    /// current match and the view should move to it.
    ///
    /// Pages are searched from the one in view onwards, wrapping around, so the first page to
    /// report a match holds the nearest match ahead of the reader.
    fn add_page(&mut self, page: usize, hits: Vec<search::Match>) -> bool {
        let at = self.hits.partition_point(|(p, _)| *p < page);
        let n = hits.len();
        if let Some(c) = self.current.as_mut() {
            if *c >= at {
                *c += n;
            }
        }
        self.hits
            .splice(at..at, hits.into_iter().map(|h| (page, h)));
        if self.current.is_none() && n > 0 {
            self.current = Some(at);
            return std::mem::take(&mut self.jump);
        }
        false
    }

    /// Make the next (or previous) match current, wrapping around the document.
    fn step(&mut self, forward: bool) -> bool {
        let n = self.hits.len();
        if n == 0 {
            return false;
        }
        self.current = Some(match (self.current, forward) {
            (None, _) => 0,
            (Some(c), true) => (c + 1) % n,
            (Some(c), false) => (c + n - 1) % n,
        });
        true
    }

    /// The status line while the search is active.
    fn summary(&self) -> String {
        let more = if self.done { "" } else { "+" };
        if self.stale {
            return format!("/{}  document changed: n / N to search again", self.query);
        }
        match self.current {
            Some(c) => format!(
                "/{}  {}/{}{more}  (n / N next / prev, esc clear)",
                self.query,
                c + 1,
                self.hits.len()
            ),
            None if self.done => format!("/{}  not found", self.query),
            None => format!("/{}  searching...", self.query),
        }
    }
}

/// Text-selection (copy mode) state. `glyphs` is the current page's text layer (reading order),
/// `lines` is the glyph indices per visible line (each line in ascending x), `line_of` maps glyph
/// to line number. `cursor` is the caret position (glyph index), `anchor` is the selection start
/// (None means no selection).
struct CopyMode {
    glyphs: Vec<vecview_pdf::Glyph>,
    lines: Vec<Vec<usize>>,
    line_of: Vec<usize>,
    cursor: usize,
    anchor: Option<usize>,
}

impl CopyMode {
    /// Build a copy mode by grouping glyphs from the text layer into visible lines. None if glyphs
    /// is empty. Control characters (e.g. `\r`/`\n` that pdfium inserts between lines; they have no
    /// rect) are excluded, and line breaks are reconstructed from line geometry ([`selected_text`]
    /// inserts `\n` on a line change). Whitespace is kept since it's needed between words.
    fn new(glyphs: Vec<vecview_pdf::Glyph>) -> Option<Self> {
        let glyphs: Vec<vecview_pdf::Glyph> =
            glyphs.into_iter().filter(|g| !g.ch.is_control()).collect();
        if glyphs.is_empty() {
            return None;
        }
        // In reading order, bundle into lines, treating it as a line break when the y center
        // deviates from the previous line by more than half a character.
        let mut lines: Vec<Vec<usize>> = Vec::new();
        let mut line_of = vec![0usize; glyphs.len()];
        let mut cur_y = f32::NAN;
        for (i, g) in glyphs.iter().enumerate() {
            let cy = g.rect[1] + g.rect[3] / 2.0;
            let h = g.rect[3].max(1.0);
            let new_line = lines.is_empty() || (cy - cur_y).abs() > h * 0.5;
            if new_line {
                lines.push(Vec::new());
                cur_y = cy;
            }
            let li = lines.len() - 1;
            lines[li].push(i);
            line_of[i] = li;
        }
        Some(Self {
            glyphs,
            lines,
            line_of,
            cursor: 0,
            anchor: None,
        })
    }

    /// Glyph center x. Used to preserve the column for j/k.
    fn center_x(&self, idx: usize) -> f32 {
        let r = self.glyphs[idx].rect;
        r[0] + r[2] / 2.0
    }

    /// Move to the line above/below, to the glyph closest to the current x.
    fn move_line(&mut self, delta: i32) {
        let line = self.line_of[self.cursor];
        let target = line as i32 + delta;
        if target < 0 || target as usize >= self.lines.len() {
            return;
        }
        let x = self.center_x(self.cursor);
        let best = self.lines[target as usize]
            .iter()
            .copied()
            .min_by(|&a, &b| {
                (self.center_x(a) - x)
                    .abs()
                    .total_cmp(&(self.center_x(b) - x).abs())
            });
        if let Some(b) = best {
            self.cursor = b;
        }
    }

    /// The first/last glyph of the current line.
    fn line_edge(&mut self, end: bool) {
        let line = &self.lines[self.line_of[self.cursor]];
        if let Some(&i) = if end { line.last() } else { line.first() } {
            self.cursor = i;
        }
    }

    /// The selection range [start, end] (reading order, both ends inclusive). If unselected, the single caret character.
    fn range(&self) -> (usize, usize) {
        match self.anchor {
            Some(a) => (a.min(self.cursor), a.max(self.cursor)),
            None => (self.cursor, self.cursor),
        }
    }

    /// The selected text. Concatenated, inserting a newline where the line changes.
    fn selected_text(&self) -> String {
        let (s, e) = self.range();
        let mut out = String::new();
        let mut prev_line: Option<usize> = None;
        for i in s..=e {
            if let Some(pl) = prev_line {
                if self.line_of[i] != pl {
                    out.push('\n');
                }
            }
            out.push(self.glyphs[i].ch);
            prev_line = Some(self.line_of[i]);
        }
        out
    }
}

/// The fit direction toward the content (ink) boundary.
#[derive(Clone, Copy)]
enum Fit {
    /// Fit the full left-right extent of the content (fit horizontally; vertical may overflow and is reached by panning).
    Width,
    /// Fit the full top-bottom extent of the content (fit vertically).
    Height,
}

/// Key action.
#[derive(Clone, Copy)]
enum Action {
    Quit,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    /// Move the viewport in the (dx, dy) direction (sign only; the amount is derived from last_vw/vh).
    Pan(f32, f32),
    NextPage,
    PrevPage,
    FirstPage,
    LastPage,
    /// Fit to the content boundary (left-right / top-bottom).
    FitContent(Fit),
    /// Toggle showing/hiding the shortcut list.
    ToggleHelp,
    /// Enter text selection (copy mode).
    EnterCopyMode,
    /// Export the current document to PDF (Typst / Markdown only).
    ExportPdf,
    /// Type a query to search the document for.
    Search,
    /// Go to the next / previous match.
    SearchNext,
    SearchPrev,
}

/// How long input must stay quiet after a draw before a neighbor page is warmed. Comfortably longer
/// than the throttled flip interval, so a held or repeated page flip keeps arriving before this
/// deadline and never pays for a prefetch between frames.
const PREFETCH_IDLE: Duration = Duration::from_millis(120);

/// How long until the idle prefetch may run, or `None` if nothing should wake the loop for it.
///
/// This is the single definition shared by the event loop's wait and its prefetch gate. They have to
/// agree: `Some(ZERO)` makes the wait return immediately, so if the gate then declined to run, nothing
/// would clear `pending_prefetch` and the loop would spin a full core for as long as that lasted. Any
/// new reason to hold a prefetch back belongs here, not at either call site.
fn prefetch_delay(
    pending_prefetch: bool,
    can_attempt_draw: bool,
    draw_pending: bool,
    modal: bool,
    since_last_draw: Option<Duration>,
) -> Option<Duration> {
    if !pending_prefetch || !can_attempt_draw || draw_pending || modal {
        return None;
    }
    Some(since_last_draw.map_or(Duration::ZERO, |d| PREFETCH_IDLE.saturating_sub(d)))
}

/// How many pages either side of the current one the idle prefetch warms. At 2 a reader who pauses
/// between flips stays ahead of a run of flips in either direction; `FrameCache::CAP` is sized to
/// hold the current page plus this radius on both sides.
const PREFETCH_RADIUS: usize = 2;

/// Zoom factor (%). The minimum is fit (100), the maximum is 16x.
const ZOOM_MIN: u32 = 100;
const ZOOM_MAX: u32 = 1600;

/// The list of configurable actions: (config name, action, default keys). The config name is the
/// key under `[keys]` in config.toml, and the help display order follows this order. Defaults:
/// directional movement when zoomed = arrows, next/previous page = j/k, first/last page = h/l.
const ACTIONS: &[(&str, Action, &[&str])] = &[
    ("zoom_in", Action::ZoomIn, &["+", "="]),
    ("zoom_out", Action::ZoomOut, &["-", "_"]),
    ("zoom_reset", Action::ZoomReset, &["0"]),
    ("fit_width", Action::FitContent(Fit::Width), &["w"]),
    ("fit_height", Action::FitContent(Fit::Height), &["v"]),
    ("pan_left", Action::Pan(-1.0, 0.0), &["left"]),
    ("pan_right", Action::Pan(1.0, 0.0), &["right"]),
    ("pan_up", Action::Pan(0.0, -1.0), &["up"]),
    ("pan_down", Action::Pan(0.0, 1.0), &["down"]),
    ("next_page", Action::NextPage, &["j", "space", "pagedown"]),
    ("prev_page", Action::PrevPage, &["k", "pageup", "backspace"]),
    ("first_page", Action::FirstPage, &["h"]),
    ("last_page", Action::LastPage, &["l"]),
    ("copy_mode", Action::EnterCopyMode, &["y"]),
    ("search", Action::Search, &["/"]),
    ("search_next", Action::SearchNext, &["n"]),
    ("search_prev", Action::SearchPrev, &["N"]),
    ("export_pdf", Action::ExportPdf, &["e"]),
    ("help", Action::ToggleHelp, &["?"]),
    ("quit", Action::Quit, &["q", "ctrl+c"]),
];

/// Holds the key (code + whether Ctrl) -> action lookup table, plus the effective bindings for the
/// help display.
struct Keymap {
    /// Every action bound to a key, in ACTIONS order. A key can do two things: `n` may be both
    /// "next page" (by the reader's choice) and "next match", and which applies depends on whether
    /// a search is active.
    lookup: std::collections::HashMap<(KeyCode, bool), Vec<Action>>,
    /// (config name, actual key strings) in ACTIONS order. For the help display and config reference.
    help: Vec<(&'static str, Vec<String>)>,
}

impl Keymap {
    /// Build the keymap from defaults plus config-file overrides.
    fn load() -> Self {
        Self::build(&read_key_overrides())
    }

    /// Build the keymap by overlaying `overrides` (config name -> key strings) onto the defaults.
    fn build(overrides: &std::collections::HashMap<String, Vec<String>>) -> Self {
        let mut lookup = std::collections::HashMap::new();
        let mut help = Vec::new();
        for (name, action, defaults) in ACTIONS {
            let keys: Vec<String> = match overrides.get(*name) {
                Some(v) => v.clone(),
                None => defaults.iter().map(|s| s.to_string()).collect(),
            };
            for spec in &keys {
                match parse_key(spec) {
                    Some(key) => lookup.entry(key).or_insert_with(Vec::new).push(*action),
                    None => eprintln!("vecview: unknown key spec {spec:?} ({name})"),
                }
            }
            help.push((*name, keys));
        }
        Keymap { lookup, help }
    }

    /// Return the action corresponding to a key event, with no search active.
    #[cfg(test)]
    fn action(&self, k: &KeyEvent) -> Option<Action> {
        self.action_in(k, false)
    }

    /// Return the action corresponding to a key event. While `searching`, a key bound to a match
    /// movement does that; otherwise its other binding wins, and the last one bound if several.
    fn action_in(&self, k: &KeyEvent, searching: bool) -> Option<Action> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let actions = self.lookup.get(&(k.code, ctrl))?;
        let is_match_move = |a: &&Action| matches!(a, Action::SearchNext | Action::SearchPrev);
        let preferred = if searching {
            actions.iter().rev().find(is_match_move)
        } else {
            actions.iter().rev().find(|a| !is_match_move(a))
        };
        preferred.or_else(|| actions.last()).copied()
    }
}

/// The parsed config file, read at most once. `None` if it doesn't exist or fails to parse.
fn config_table() -> Option<&'static toml::Table> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<Option<toml::Table>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            let path = config_path()?;
            let text = std::fs::read_to_string(&path).ok()?;
            match text.parse::<toml::Table>() {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("vecview: config file parse error ({}): {e}", path.display());
                    None
                }
            }
        })
        .as_ref()
}

/// Read "config name -> sequence of key strings" from `[keys]` in the config file. Empty (defaults only) if it doesn't exist or fails to parse.
fn read_key_overrides() -> std::collections::HashMap<String, Vec<String>> {
    let mut out = std::collections::HashMap::new();
    let Some(keys) = config_table()
        .and_then(|t| t.get("keys"))
        .and_then(|v| v.as_table())
    else {
        return out;
    };
    for (action, val) in keys {
        let list: Vec<String> = match val {
            toml::Value::String(s) => vec![s.clone()],
            toml::Value::Array(a) => a
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect(),
            _ => continue,
        };
        out.insert(action.clone(), list);
    }
    out
}

/// The config file path. Precedence: VECVIEW_CONFIG environment variable >
/// $XDG_CONFIG_HOME/vecview/config.toml > ~/.config/vecview/config.toml; on Windows, where HOME is
/// usually unset, %APPDATA%\vecview\config.toml instead of the last.
fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VECVIEW_CONFIG") {
        return Some(PathBuf::from(p));
    }
    #[cfg(not(windows))]
    let home = || std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    #[cfg(windows)]
    let home = || std::env::var_os("APPDATA").map(PathBuf::from);
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(home)?;
    Some(base.join("vecview").join("config.toml"))
}

/// The reader's own stylesheet for HTML pages: `html.css` beside the config file.
#[cfg(feature = "html")]
fn html_css_path() -> Option<PathBuf> {
    Some(config_path()?.with_file_name("html.css"))
}

/// Config entries that back an environment variable: (section, key, env var). These are the
/// rendering/terminal knobs; `[keys]` is handled separately by `read_key_overrides`.
const CONFIG_ENV: &[(&str, &str, &str)] = &[
    ("render", "backend", "VECVIEW_BACKEND"),
    ("render", "scale", "VECVIEW_SCALE"),
    ("render", "aa_ss", "VECVIEW_AA_SS"),
    ("render", "md_page", "VECVIEW_MD_PAGE"),
    ("render", "html_width", "VECVIEW_HTML_WIDTH"),
    ("render", "pdfium_lib", "VECVIEW_PDFIUM_LIB"),
    ("terminal", "cell_px", "VECVIEW_CELL_PX"),
    ("terminal", "min_frame_ms", "VECVIEW_MIN_FRAME_MS"),
    ("terminal", "redraw_ms", "VECVIEW_REDRAW_MS"),
    ("terminal", "vis_poll_ms", "VECVIEW_VIS_POLL_MS"),
    ("terminal", "sixel_native", "VECVIEW_SIXEL_NATIVE"),
];

/// Render a config value as an environment-variable string. `None` for values that shouldn't set
/// the variable at all.
fn config_value_to_env(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        // Flag-style variables are presence-tested, so only `true` sets one; `false` must leave it
        // unset rather than set it to something falsy-looking.
        toml::Value::Boolean(b) => b.then(|| "1".to_string()),
        _ => None,
    }
}

/// Whether an environment variable counts as set for precedence purposes. The empty string counts
/// as unset: the `vv()` shell wrapper passes `VECVIEW_CELL_PX=""` to mean "auto-detect", and that
/// must not mask the config file.
fn env_is_set(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

/// Keep Mesa's `VK_LAYER_MESA_device_select` implicit layer out of our Vulkan instance.
///
/// The layer works out the "default" GPU by connecting to the display server named in
/// `WAYLAND_DISPLAY` and waiting for its reply. Under WSL that server is WSLg, which can accept the
/// connection and never answer, so vv hung forever while creating the renderer — before printing
/// anything. vv renders headlessly and picks its adapter itself, so it has no use for the layer.
/// Someone who chose a GPU through `MESA_VK_DEVICE_SELECT` needs the layer, so leave it on for them.
/// Must run while still single-threaded, as `set_var` requires.
fn disable_vk_device_select() {
    if env_is_set("MESA_VK_DEVICE_SELECT") || env_is_set("NODEVICE_SELECT") {
        return;
    }
    std::env::set_var("NODEVICE_SELECT", "1");
}

/// Fill in the rendering/terminal environment variables from the config file, for those the
/// environment doesn't already set.
///
/// Precedence is CLI argument > environment variable > config file > built-in default. The
/// environment adapts to the context of a single run (SSH, tmux, herdr — each needs a different
/// cell size and frame interval), while the config file holds the standing preference, so the
/// environment has to take priority or that per-run adaptation stops working.
///
/// Implemented by injecting into the environment rather than threading a config struct through the
/// crates: every reader (`cell_px`, `aa_supersample`, …) caches its lookup in a `OnceLock`, so
/// seeding the variables before the first read makes the config apply with no changes downstream.
/// Must be called at the top of `main` while still single-threaded, since `set_var` is not
/// thread-safe.
fn apply_config_env() {
    let Some(table) = config_table() else {
        return;
    };
    warn_unknown_config_keys(table);
    for (section, key, var) in CONFIG_ENV {
        if env_is_set(var) {
            continue;
        }
        let Some(val) = table
            .get(*section)
            .and_then(|s| s.as_table())
            .and_then(|s| s.get(*key))
        else {
            continue;
        };
        if let Some(s) = config_value_to_env(val) {
            std::env::set_var(var, s);
        }
    }
}

/// Warn about sections and keys the config file defines but vecview doesn't read, so a typo fails
/// loudly instead of being silently ignored.
fn warn_unknown_config_keys(table: &toml::Table) {
    for (section, val) in table {
        if section == "keys" {
            continue;
        }
        let Some(sub) = val.as_table() else {
            eprintln!("vecview: config: ignoring top-level `{section}` (expected a [section])");
            continue;
        };
        if !CONFIG_ENV.iter().any(|(s, _, _)| s == section) {
            eprintln!("vecview: config: ignoring unknown section [{section}]");
            continue;
        }
        for key in sub.keys() {
            if !CONFIG_ENV.iter().any(|(s, k, _)| s == section && k == key) {
                eprintln!("vecview: config: ignoring unknown key `{key}` in [{section}]");
            }
        }
    }
}

/// Parse a key-spec string into (KeyCode, whether Ctrl). E.g. "q", "+", "left", "space", "ctrl+c".
/// Named keys are case-insensitive; single-character keys use the symbol and case as-is.
fn parse_key(spec: &str) -> Option<(KeyCode, bool)> {
    let spec = spec.trim();
    let (ctrl, rest) = match spec
        .strip_prefix("ctrl+")
        .or_else(|| spec.strip_prefix("Ctrl+"))
    {
        Some(r) => (true, r),
        None => (false, spec),
    };
    let code = match rest.to_ascii_lowercase().as_str() {
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "space" => KeyCode::Char(' '),
        "tab" => KeyCode::Tab,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        _ => {
            // Single-character key (symbol or alphanumeric). Use the original case/symbol as-is.
            let mut chars = rest.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some((code, ctrl))
}

fn apply_action(action: Action, pages: usize, state: &mut ViewState) {
    match action {
        Action::Quit => {}
        // Multiplicative (about 1.5x each step). Fit (100%) is the minimum; below that only widens the white background, so it's disallowed.
        Action::ZoomIn => state.zoom = (state.zoom * 3 / 2).clamp(ZOOM_MIN, ZOOM_MAX),
        Action::ZoomOut => state.zoom = (state.zoom * 2 / 3).clamp(ZOOM_MIN, ZOOM_MAX),
        Action::ZoomReset => {
            state.zoom = ZOOM_MIN;
            state.center = None;
        }
        Action::Pan(dx, dy) => {
            if let Some((cx, cy)) = state.center {
                let step_x = (state.last_vw * 0.15).max(1.0);
                let step_y = (state.last_vh * 0.15).max(1.0);
                state.center = Some((cx + dx * step_x, cy + dy * step_y));
            }
        }
        Action::NextPage => {
            if state.page + 1 < pages {
                state.page += 1;
                state.center = None;
            }
        }
        Action::PrevPage => {
            if state.page > 0 {
                state.page -= 1;
                state.center = None;
            }
        }
        Action::FirstPage => {
            if state.page != 0 {
                state.page = 0;
                state.center = None;
            }
        }
        Action::LastPage => {
            let last = pages.saturating_sub(1);
            if state.page != last {
                state.page = last;
                state.center = None;
            }
        }
        // The content bbox is only known at draw time (the page must be read), so just raise the
        // request and reflect it into zoom/center at draw time (render_pdf / render_and_display).
        Action::FitContent(fit) => state.pending_fit = Some(fit),
        // Help, copy mode, and PDF export are handled in the main loop (their draw/input paths
        // differ from normal display).
        Action::ToggleHelp => {}
        Action::EnterCopyMode => {}
        Action::ExportPdf => {}
        Action::Search | Action::SearchNext | Action::SearchPrev => {}
    }
}

/// Generate the shortcut list (help display) from the current keymap. The config names are exactly
/// the keys under `[keys]` in config.toml, so this doubles as a config reference.
fn help_lines(keymap: &Keymap) -> Vec<String> {
    let mut lines = vec!["vecview - keyboard shortcuts".to_string(), String::new()];
    for (name, keys) in &keymap.help {
        lines.push(format!("  {name:<12} {}", keys.join(", ")));
    }
    lines.push(String::new());
    lines.push("  mouse:".to_string());
    lines.push("    wheel          next / prev page".to_string());
    lines.push("    drag           select text & copy on release".to_string());
    lines.push(String::new());
    lines.push("  copy mode (text selection):".to_string());
    lines.push("    hjkl / arrows  move caret    0 / $   line start / end".to_string());
    lines.push("    g / G          doc start/end space   start/clear selection".to_string());
    lines.push("    enter or y     copy & exit   esc / q cancel".to_string());
    lines.push(String::new());
    lines.push("  search:".to_string());
    lines.push(
        "    type, then enter to search the whole document; n / N move, esc clears".to_string(),
    );
    lines.push(String::new());
    let path = config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.config/vecview/config.toml".to_string());
    lines.push(format!("  config: {path}"));
    lines.push("    rebind under [keys] with  <action> = [\"key\", ...]".to_string());
    lines.push("  press any key to close".to_string());
    lines
}

/// Draw the help screen. Clear the image and lay out the text in the top-left.
fn draw_help(backend: &dyn OutputBackend, keymap: &Keymap) {
    use std::io::Write;
    let _ = backend.clear();
    let mut out = std::io::stdout().lock();
    for (i, line) in help_lines(keymap).iter().enumerate() {
        // Move to the start of the line (pane-relative) and print. Specify the column explicitly too, since we're in raw mode.
        let _ = write!(out, "\x1b[{};3H{line}", i + 2);
    }
    let _ = out.flush();
}

/// The result of a single keypress in copy mode.
enum CopyOutcome {
    /// Redraw (the cursor/selection moved).
    Redraw,
    /// Copy the selection and exit copy mode.
    Yank,
    /// Exit copy mode without copying.
    Exit,
    /// Do nothing (unassigned key).
    Ignore,
}

/// Key handling in copy mode. Movement is vim/tmux-style (hjkl/arrows, 0/$, g/G), space starts a
/// selection, enter/y yanks, esc/q cancels.
fn handle_copy_key(k: &KeyEvent, cm: &mut CopyMode) -> CopyOutcome {
    // In raw mode, Ctrl-C arrives as a key event. Exit so we don't trap it inside copy mode.
    if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
        return CopyOutcome::Exit;
    }
    let last = cm.glyphs.len() - 1;
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => CopyOutcome::Exit,
        KeyCode::Enter | KeyCode::Char('y') => CopyOutcome::Yank,
        // Toggle starting/clearing the selection.
        KeyCode::Char(' ') | KeyCode::Char('v') => {
            cm.anchor = match cm.anchor {
                Some(_) => None,
                None => Some(cm.cursor),
            };
            CopyOutcome::Redraw
        }
        KeyCode::Char('h') | KeyCode::Left => {
            cm.cursor = cm.cursor.saturating_sub(1);
            CopyOutcome::Redraw
        }
        KeyCode::Char('l') | KeyCode::Right => {
            cm.cursor = (cm.cursor + 1).min(last);
            CopyOutcome::Redraw
        }
        KeyCode::Char('j') | KeyCode::Down => {
            cm.move_line(1);
            CopyOutcome::Redraw
        }
        KeyCode::Char('k') | KeyCode::Up => {
            cm.move_line(-1);
            CopyOutcome::Redraw
        }
        KeyCode::Char('0') | KeyCode::Home => {
            cm.line_edge(false);
            CopyOutcome::Redraw
        }
        KeyCode::Char('$') | KeyCode::End => {
            cm.line_edge(true);
            CopyOutcome::Redraw
        }
        KeyCode::Char('g') => {
            cm.cursor = 0;
            CopyOutcome::Redraw
        }
        KeyCode::Char('G') => {
            cm.cursor = last;
            CopyOutcome::Redraw
        }
        _ => CopyOutcome::Ignore,
    }
}

/// Start searching the document for `query`. Returns whether the view moved to a match and needs a
/// full redraw. `jump` is false when repeating a search after the document changed, so the view
/// stays where the reader is.
///
/// Documents on the render worker are searched there, page by page, and the results arrive as
/// [`Msg::SearchPage`]. Typst and Markdown are compiled to PDF once and searched here.
fn start_search(
    query: String,
    jump: bool,
    state: &mut ViewState,
    worker: Option<&RenderWorker>,
    source: &Source,
    file: &Path,
    seq: &mut u64,
) -> bool {
    let needle = search::needle(&query);
    if needle.is_empty() {
        clear_search(state, worker);
        return false;
    }
    if matches!(source, Source::Svg(_)) {
        state.search = None;
        state.status = Some("an SVG file has no text to search".to_string());
        return false;
    }
    *seq += 1;
    state.search = Some(Search {
        query,
        seq: *seq,
        hits: Vec::new(),
        current: None,
        done: false,
        jump,
        stale: false,
    });
    if let Some(w) = worker {
        w.search(*seq, needle, state.page);
        return false;
    }
    // The compile below blocks this thread, so say what is happening first.
    if let Some(s) = &state.search {
        use std::io::Write;
        let (_, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let mut out = std::io::stdout().lock();
        let _ = write!(out, "\x1b[{rows};1H\x1b[2K{}", s.summary());
        let _ = out.flush();
    }
    match typst_search(source, file, &needle) {
        Ok(mut per_page) => {
            let n = per_page.len();
            let from = state.page.min(n.saturating_sub(1));
            let mut full = false;
            // Fed in the order the worker would report them, so the same nearest-ahead rule
            // picks the first current match.
            for (k, p) in (from..n).chain(0..from).enumerate() {
                let hits = std::mem::take(&mut per_page[p]);
                if let Some((f, _)) = take_search_page(state, *seq, p, hits, k + 1 == n) {
                    full |= f;
                }
            }
            if let Some(s) = state.search.as_mut() {
                s.done = true; // Also for a document with no pages at all.
            }
            full
        }
        Err(e) => {
            state.search = None;
            state.status = Some(format!("search failed: {e:#}"));
            false
        }
    }
}

/// Take one page of results for the search tagged `seq`. Returns `None` for results of a search
/// that is no longer current, otherwise (full redraw needed, overlay redraw needed).
fn take_search_page(
    state: &mut ViewState,
    seq: u64,
    page: usize,
    hits: Vec<search::Match>,
    done: bool,
) -> Option<(bool, bool)> {
    let s = state.search.as_mut().filter(|s| s.seq == seq)?;
    let on_view = page == state.page && !hits.is_empty();
    let jump = s.add_page(page, hits);
    s.done |= done;
    let full = jump && show_match(state);
    Some((full, on_view || jump))
}

/// Bring the current match into view. Returns whether that needs a full redraw (another page, or
/// a pan while zoomed in) rather than just repainting the highlights.
fn show_match(state: &mut ViewState) -> bool {
    let Some((page, rects)) = state
        .search
        .as_ref()
        .and_then(|s| s.hits.get(s.current?))
        .cloned()
    else {
        return false;
    };
    let mut full = false;
    if state.page != page {
        state.page = page;
        state.center = None;
        state.copy = None; // Its glyphs belong to the page being left.
        full = true;
    }
    if state.zoom > ZOOM_MIN && !rects.is_empty() {
        let x0 = rects.iter().map(|r| r[0]).fold(f32::INFINITY, f32::min);
        let y0 = rects.iter().map(|r| r[1]).fold(f32::INFINITY, f32::min);
        let x1 = rects
            .iter()
            .map(|r| r[0] + r[2])
            .fold(f32::NEG_INFINITY, f32::max);
        let y1 = rects
            .iter()
            .map(|r| r[1] + r[3])
            .fold(f32::NEG_INFINITY, f32::max);
        let visible = !full
            && state.last_viewport.is_some_and(|[vx, vy, vw, vh]| {
                x0 >= vx && y0 >= vy && x1 <= vx + vw && y1 <= vy + vh
            });
        if !visible {
            state.center = Some(((x0 + x1) / 2.0, (y0 + y1) / 2.0));
            full = true;
        }
    }
    full
}

/// Drop the search and its highlights.
fn clear_search(state: &mut ViewState, worker: Option<&RenderWorker>) {
    if state.search.take().is_some() {
        if let Some(w) = worker {
            w.search(0, Vec::new(), 0); // An empty needle stops the worker's search.
        }
    }
    state.status = Some(String::new()); // Blank the status line once.
}

/// Close the query prompt without searching, leaving any earlier search as it was.
fn cancel_search_input(state: &mut ViewState) {
    state.search_input = None;
    // With a search still active its summary replaces the prompt; otherwise blank the line.
    if state.search.is_none() {
        state.status = Some(String::new());
    }
}

/// Every page's matches for a Typst or Markdown document, in page order.
fn typst_search(source: &Source, file: &Path, needle: &[char]) -> Result<Vec<Vec<search::Match>>> {
    let doc = typst_text_pdf(source, file)?;
    // usvg's unit per PDF point is the same on every page, so one ratio serves them all.
    let ratio = svg_ratio(source, &doc, 0);
    (0..doc.page_count())
        .map(|p| {
            let mut glyphs = doc.page_text(p)?;
            if let Some(r) = ratio {
                scale_glyphs(&mut glyphs, r);
            }
            Ok(search::find(&glyphs, needle))
        })
        .collect()
}

/// Compile a Typst or Markdown document to PDF and open it, for the characters and positions its
/// SVG pages lack (Typst's SVG turns glyphs into paths). PID-tagged to avoid collisions with
/// other instances, and removed with the page files on exit.
fn typst_text_pdf(source: &Source, file: &Path) -> Result<vecview_pdf::Pdf> {
    let Source::Typst { dir, stem, tag, .. } = source else {
        bail!("not a Typst or Markdown document");
    };
    let pdf_path = dir.join(format!("vecview-{stem}-{tag}-text.pdf"));
    // Markdown is displayed through the wrapper `spawn_markdown_watch` wrote beside the pages, which
    // reads the `.md` from anywhere on disk. A `.typ` uses the same project root as the preview, so
    // assets at the root (leading-slash paths) resolve here too.
    let (main, root) = match extension(file).as_str() {
        "md" | "markdown" => (
            dir.join(format!("vecview-{stem}-{tag}-main.typ")),
            Some(md_root(file)),
        ),
        _ => (file.to_path_buf(), typst_root(file)),
    };
    let mut cmd = Command::new("typst");
    cmd.arg("compile")
        .arg(&main)
        .arg(&pdf_path)
        .arg("--format")
        .arg("pdf");
    if let Some(root) = root {
        cmd.arg("--root").arg(root);
    }
    let ok = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to launch typst compile (text PDF)")?
        .success();
    if !ok {
        bail!("typst compile (text PDF) failed");
    }
    vecview_pdf::Pdf::open(&pdf_path).context("cannot open text PDF")
}

/// The factor from the text PDF's points to the units of page `page` as displayed.
///
/// Display uses SVG (usvg), and usvg normalizes the SVG's pt specifications to px at 96dpi, so the
/// display and viewport are in "pt × 96/72" units while glyph rects are in PDF pt. Unless both are
/// in the same unit, highlights drift further off the lower/right they go. Taken from the SVG the
/// renderer actually uses and the PDF page size, independent of usvg's DPI.
fn svg_ratio(source: &Source, doc: &vecview_pdf::Pdf, page: usize) -> Option<(f32, f32)> {
    let (pdf_w, pdf_h) = doc.page_size(page).ok()?;
    let svg = SvgDocument::open(source.page_path(page).to_str()?).ok()?;
    let pg = svg.render_page(0).ok()?;
    (pdf_w > 0.0 && pdf_h > 0.0).then(|| (pg.width / pdf_w, pg.height / pdf_h))
}

fn scale_glyphs(glyphs: &mut [vecview_pdf::Glyph], (rx, ry): (f32, f32)) {
    for g in glyphs {
        g.rect[0] *= rx;
        g.rect[1] *= ry;
        g.rect[2] *= rx;
        g.rect[3] *= ry;
    }
}

/// Build the text layer (glyphs in reading order) when entering copy mode. For PDF, the open
/// document; for Typst, temporarily generate a PDF whose pt dimensions match the display SVG and
/// read that. A standalone SVG has no text layer.
fn build_text_layer(
    source: &Source,
    typ_path: &Path,
    page: usize,
) -> Result<Vec<vecview_pdf::Glyph>> {
    match source {
        // The PDF path doesn't come through here: its document lives on the render worker, so the
        // caller asks that thread for the text layer and receives it as `Msg::Text`.
        Source::Worker { .. } => bail!("the text layer is served by the render worker"),
        Source::Typst { .. } => {
            let doc = typst_text_pdf(source, typ_path)?;
            let mut glyphs = doc.page_text(page)?;
            if let Some(r) = svg_ratio(source, &doc, page) {
                scale_glyphs(&mut glyphs, r);
            }
            Ok(glyphs)
        }
        // A standalone SVG (including Typst-derived ones) often has no <text>, so no text layer can be built.
        Source::Svg(_) => Ok(Vec::new()),
    }
}

/// Convert a mouse cell coordinate (col,row) to the index of the nearest glyph. Estimate the page
/// coordinate from the most recent viewport and the terminal cell count, and return the glyph with
/// the smallest center distance.
fn mouse_to_glyph(state: &ViewState, col: u16, row: u16) -> Option<usize> {
    let cm = state.copy.as_ref()?;
    let [vx, vy, vw, vh] = state.last_viewport?;
    let (cols, rows) = crossterm::terminal::size().ok()?;
    if cols == 0 || rows == 0 {
        return None;
    }
    // Cell-center fraction -> page coordinate. Assumes the image covers the whole pane (cols×rows).
    let px = vx + (col as f32 + 0.5) / cols as f32 * vw;
    let py = vy + (row as f32 + 0.5) / rows as f32 * vh;
    cm.glyphs
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            glyph_dist2(a.rect, px, py).total_cmp(&glyph_dist2(b.rect, px, py))
        })
        .map(|(i, _)| i)
}

/// The squared distance from point (px,py) to the center of a glyph rect.
fn glyph_dist2(r: [f32; 4], px: f32, py: f32) -> f32 {
    let cx = r[0] + r[2] / 2.0;
    let cy = r[1] + r[3] / 2.0;
    (cx - px) * (cx - px) + (cy - py) * (cy - py)
}

/// Send the selected text to the clipboard via OSC 52. Inside tmux, wrap it in passthrough.
/// Independent of X11/Wayland, and lands in the host-side clipboard even over SSH.
fn copy_to_clipboard(text: &str) {
    use base64::Engine;
    use std::io::Write;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let seq = format!("\x1b]52;c;{b64}\x07");
    let mut out = std::io::stdout().lock();
    if std::env::var_os("TMUX").is_some() {
        // tmux passthrough: double the inner ESC and wrap in \ePtmux;...\e\\.
        let inner = seq.replace('\x1b', "\x1b\x1b");
        let _ = write!(out, "\x1bPtmux;{inner}\x1b\\");
    } else {
        let _ = write!(out, "{seq}");
    }
    let _ = out.flush();
}

/// Blend the selection highlight and caret directly into the RGBA image. Page coords -> output
/// pixels are obtained by the inverse transform of the viewport.
fn overlay_selection(rgba: &mut [u8], out_w: u32, out_h: u32, viewport: [f32; 4], cm: &CopyMode) {
    let [vx, vy, vw, vh] = viewport;
    let sx = out_w as f32 / vw.max(1.0);
    let sy = out_h as f32 / vh.max(1.0);
    let selecting = cm.anchor.is_some();
    let (s, e) = cm.range();
    if selecting {
        // Merge the selected glyphs into one span per run of adjacent characters on a line, and
        // tint that. Tinting each glyph separately leaves the gaps between them unpainted, which
        // reads as a moth-eaten highlight — and, by turning a flat region into fine stripes, makes
        // the frame markedly more expensive to compress for transfer (measured at roughly three
        // times the usual zlib cost while a selection was live).
        let mut span: Option<[f32; 4]> = None; // [x0, y0, x1, y1] in page coordinates.
        for g in &cm.glyphs[s..=e] {
            let r = g.rect;
            if r[2] <= 0.0 || r[3] <= 0.0 {
                continue; // A character with no rect, such as a line break.
            }
            let (gx0, gy0, gx1, gy1) = (r[0], r[1], r[0] + r[2], r[1] + r[3]);
            match span.as_mut() {
                // Same line (baselines within half a character height) and near enough to be a
                // continuation — the tolerance covers inter-word spaces, which look wrong left
                // unhighlighted mid-selection.
                Some(sp)
                    if (gy0 - sp[1]).abs() < r[3] * 0.5 && gx0 <= sp[2] + r[3] && gx1 >= sp[0] =>
                {
                    sp[1] = sp[1].min(gy0);
                    sp[2] = sp[2].max(gx1);
                    sp[3] = sp[3].max(gy1);
                }
                _ => {
                    if let Some(sp) = span {
                        blend_span(rgba, out_w, out_h, sp, viewport, SELECTION);
                    }
                    span = Some([gx0, gy0, gx1, gy1]);
                }
            }
        }
        if let Some(sp) = span {
            blend_span(rgba, out_w, out_h, sp, viewport, SELECTION);
        }
    }
    // Caret (vertical line).
    let cr = cm.glyphs[cm.cursor].rect;
    let cx = (cr[0] - vx) * sx;
    let cy0 = (cr[1] - vy) * sy;
    let ch = cr[3].max(8.0) * sy;
    let cw = (sx * 1.5).max(2.0);
    blend_rect(
        rgba,
        out_w,
        out_h,
        [cx, cy0, cx + cw, cy0 + ch],
        [255, 40, 40],
        0.9,
    );
}

/// Tints (colour, opacity) for the copy-mode selection, search matches and the current match.
const SELECTION: ([u8; 3], f32) = ([40, 120, 255], 0.38);
const MATCH: ([u8; 3], f32) = ([255, 210, 0], 0.45);
const CURRENT_MATCH: ([u8; 3], f32) = ([255, 100, 0], 0.55);

/// Tint one span [x0, y0, x1, y1], given in page coordinates, by projecting it through `viewport`
/// first.
fn blend_span(
    rgba: &mut [u8],
    out_w: u32,
    out_h: u32,
    span: [f32; 4],
    viewport: [f32; 4],
    (color, alpha): ([u8; 3], f32),
) {
    let [vx, vy, vw, vh] = viewport;
    let sx = out_w as f32 / vw.max(1.0);
    let sy = out_h as f32 / vh.max(1.0);
    let rect = [
        (span[0] - vx) * sx,
        (span[1] - vy) * sy,
        (span[2] - vx) * sx,
        (span[3] - vy) * sy,
    ];
    blend_rect(rgba, out_w, out_h, rect, color, alpha);
}

/// Whether the page in view carries anything drawn over it (search matches, a copy-mode
/// selection), so that it has to be shown from a clean base frame rather than straight from the
/// cache.
fn has_overlay(state: &ViewState) -> bool {
    state.copy.is_some()
        || state
            .search
            .as_ref()
            .is_some_and(|s| s.hits.iter().any(|(p, _)| *p == state.page))
}

/// Draw the search matches on this page, then the copy-mode selection, over a clean frame.
fn overlay(rgba: &mut [u8], out_w: u32, out_h: u32, viewport: [f32; 4], state: &ViewState) {
    if let Some(s) = &state.search {
        for (i, (page, rects)) in s.hits.iter().enumerate() {
            if *page != state.page {
                continue;
            }
            let tint = if s.current == Some(i) {
                CURRENT_MATCH
            } else {
                MATCH
            };
            for r in rects {
                // A little room around the glyphs, so the tint does not cut into their edges.
                let pad = r[3] * 0.1;
                let span = [r[0] - pad, r[1] - pad, r[0] + r[2] + pad, r[1] + r[3] + pad];
                blend_span(rgba, out_w, out_h, span, viewport, tint);
            }
        }
    }
    if let Some(cm) = &state.copy {
        overlay_selection(rgba, out_w, out_h, viewport, cm);
    }
}

/// Alpha-blend `color` into the rect [x0,y0,x1,y1] (output pixels) with coefficient `a`.
fn blend_rect(rgba: &mut [u8], w: u32, h: u32, rect: [f32; 4], color: [u8; 3], a: f32) {
    let [x0, y0, x1, y1] = rect;
    let xa = x0.min(x1).floor().max(0.0) as u32;
    let xb = (x0.max(x1).ceil() as i64).clamp(0, w as i64) as u32;
    let ya = y0.min(y1).floor().max(0.0) as u32;
    let yb = (y0.max(y1).ceil() as i64).clamp(0, h as i64) as u32;
    for y in ya..yb {
        for x in xa..xb {
            let idx = ((y * w + x) * 4) as usize;
            if idx + 3 >= rgba.len() {
                continue;
            }
            for c in 0..3 {
                let bg = rgba[idx + c] as f32;
                let fg = color[c] as f32;
                rgba[idx + c] = (bg * (1.0 - a) + fg * a).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Print the copy-mode status (the most recent copy result) or a control hint on the bottom line.
fn draw_overlay_text(backend: &dyn OutputBackend, state: &mut ViewState) {
    use std::io::Write;
    let _ = backend;
    let (_, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let line = if let Some(input) = &state.search_input {
        format!("/{input}")
    } else if let Some(msg) = state.status.take() {
        msg
    } else if state.copy.is_some() {
        "-- COPY: hjkl/arrows move, space select, enter yank, esc cancel --".to_string()
    } else if let Some(s) = &state.search {
        s.summary()
    } else {
        return;
    };
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b[{rows};1H\x1b[2K{line}");
    let _ = out.flush();
}

/// Base-image cache (before the selection overlay) used to avoid GPU re-rasterization on caret
/// moves in copy mode. Reused only while in copy mode, where all keys are consumed by copy mode
/// and the view doesn't change. Redrawing a complex figure on every keypress would hammer the GPU
/// and could take down the terminal with it.
struct BaseFrame {
    out_w: u32,
    out_h: u32,
    viewport: [f32; 4],
    rgba: Vec<u8>,
}

/// Lightweight redraw when only the copy-mode caret/selection changed. Reuse the most recent base
/// image and overlay just the selection (no GPU redraw, no SVG reload). Returns false if there's
/// no cache, and the caller falls back to a full draw.
fn redraw_overlay(
    backend: &dyn OutputBackend,
    state: &ViewState,
    base: &Option<BaseFrame>,
) -> bool {
    let Some(bf) = base else { return false };
    let mut rgba = bf.rgba.clone();
    overlay(&mut rgba, bf.out_w, bf.out_h, bf.viewport, state);
    backend.display(&rgba, bf.out_w, bf.out_h).is_ok()
}

/// A rendered page frame kept for instant re-display. `rgba` is the base image (before any
/// copy-mode overlay) at the given output size and viewport.
struct RenderedFrame {
    rgba: Vec<u8>,
    out_w: u32,
    out_h: u32,
    viewport: [f32; 4],
}

/// A recently rendered page frame plus the key it was rendered for.
struct CachedFrame {
    page: usize,
    mtime: SystemTime,
    zoom: u32,
    frame: RenderedFrame,
}

/// Small LRU of rendered page frames so flipping back and forth — and, via prefetch, the next flip
/// forward — skips the SVG parse + GPU rasterize entirely. Keyed by everything a fresh,
/// page-centered render depends on: page index, the page file's mtime (invalidates on recompile),
/// the output pixel size, and the zoom. Page flips reset the center to the page center, so the
/// viewport is fully determined by this key.
#[derive(Default)]
struct FrameCache {
    entries: Vec<CachedFrame>,
}

impl FrameCache {
    /// Hold the current page plus `PREFETCH_RADIUS` neighbors on each side, with room to spare.
    ///
    /// Eviction is oldest-first, so too thin a margin pushes out a page that is still on screen:
    /// reading back and forth refills the neighborhood from both directions, and each refill
    /// inserts. The spare slots absorb that. Each entry is a full-resolution RGBA buffer — about
    /// 14 MB at 1792x1950 — so this is the memory bound as well.
    const CAP: usize = 2 * PREFETCH_RADIUS + 4;

    fn get(
        &self,
        page: usize,
        mtime: SystemTime,
        out_w: u32,
        out_h: u32,
        zoom: u32,
    ) -> Option<&RenderedFrame> {
        self.entries
            .iter()
            .find(|e| {
                e.page == page
                    && e.mtime == mtime
                    && e.zoom == zoom
                    && e.frame.out_w == out_w
                    && e.frame.out_h == out_h
            })
            .map(|e| &e.frame)
    }

    fn insert(&mut self, page: usize, mtime: SystemTime, zoom: u32, frame: RenderedFrame) {
        // Drop any prior entry for the same page/zoom/size (e.g. an older mtime after a recompile),
        // then evict the oldest if at capacity.
        self.entries.retain(|e| {
            !(e.page == page
                && e.zoom == zoom
                && e.frame.out_w == frame.out_w
                && e.frame.out_h == frame.out_h)
        });
        if self.entries.len() >= Self::CAP {
            self.entries.remove(0);
        }
        self.entries.push(CachedFrame {
            page,
            mtime,
            zoom,
            frame,
        });
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// The mtime that keys the cache for a page: the per-page SVG file for SVG/Typst, or for a worker
/// document (one file for all pages) the latest of its file and the files it is made of.
fn page_mtime(source: &Source, page: usize) -> Option<SystemTime> {
    match source {
        Source::Worker { file, deps } => {
            let deps = deps.lock().unwrap();
            std::iter::once(file)
                .chain(deps.iter())
                .filter_map(|f| mtime_of(f))
                .max()
        }
        _ => mtime_of(&source.page_path(page)),
    }
}

/// Rasterize an already-parsed SVG page at the given center (page center if `None`) and zoom.
/// Shared by the live draw and the prefetch path.
fn rasterize_svg(
    page: &Page,
    renderer: &Renderer,
    out_w: u32,
    out_h: u32,
    zoom: u32,
    center: Option<(f32, f32)>,
) -> Result<(Vec<u8>, [f32; 4])> {
    let pw = page.width.max(1.0);
    let ph = page.height.max(1.0);
    let c = center.unwrap_or((pw / 2.0, ph / 2.0));
    let viewport = viewport_for(pw, ph, out_w, out_h, zoom, c);
    let rgba = renderer.render(page, out_w, out_h, viewport)?;
    Ok((rgba, viewport))
}

/// Render a page to an off-screen frame at the page center (no state mutation, no display), to warm
/// the cache for a neighbor page. SVG/Typst path.
fn render_svg_frame(
    svg_path: &Path,
    renderer: &Renderer,
    out_w: u32,
    out_h: u32,
    zoom: u32,
) -> Result<RenderedFrame> {
    let doc = SvgDocument::open(
        svg_path
            .to_str()
            .ok_or_else(|| anyhow!("path is not UTF-8"))?,
    )?;
    let page = doc.render_page(0)?;
    let (rgba, viewport) = rasterize_svg(&page, renderer, out_w, out_h, zoom, None)?;
    Ok(RenderedFrame {
        rgba,
        out_w,
        out_h,
        viewport,
    })
}

/// Warm the cache with the neighbors of the current page, nearest first.
// Each argument is a distinct piece of loop-owned state; bundling them would only obscure it.
#[allow(clippy::too_many_arguments)]
///
/// Returns whether more warming remains, so the caller can come back on a later idle slice.
///
/// The two source kinds differ in where the work happens. PDF pages go to the render worker, so
/// this only posts requests and returns immediately no matter how many pages are involved; the
/// frames arrive later as [`Msg::Rendered`]. SVG/Typst still rasterize inline on the GPU renderer,
/// and a page render costs far more than a cache-hit redraw, so those warm exactly one page per
/// call — a keypress landing mid-warm then waits for a single page rather than the whole
/// neighborhood.
fn prefetch_neighbors(
    source: &Source,
    worker: Option<&RenderWorker>,
    state: &ViewState,
    renderer: Option<&Renderer>,
    backend: &dyn OutputBackend,
    cache: &mut FrameCache,
    pages: usize,
    inflight: &mut Vec<usize>,
) -> bool {
    let (out_w, out_h) = available_area(backend.name(), state.scale);
    // Nearest neighbors first, alternating forward and back, so the pages most likely to be asked
    // for next are warmed by the earliest idle slices.
    let mut targets = Vec::new();
    for d in 1..=PREFETCH_RADIUS {
        if state.page + d < pages {
            targets.push(state.page + d);
        }
        if state.page >= d {
            targets.push(state.page - d);
        }
    }
    // PDF: post every page that is neither warm nor already asked for, then we're done. Posting is
    // just a channel send, so the whole neighborhood costs nothing on this thread.
    if let Some(w) = worker {
        for p in targets {
            let Some(mt) = page_mtime(source, p) else {
                continue;
            };
            if cache.get(p, mt, out_w, out_h, state.zoom).is_some() || inflight.contains(&p) {
                continue;
            }
            inflight.push(p);
            w.prefetch(ViewRequest {
                page: p,
                zoom: state.zoom,
                // Page-centered and unfitted: exactly the view a plain page flip lands on, which is
                // what makes the result reusable from the cache.
                center: None,
                fit: None,
                out_w,
                out_h,
                mtime: mt,
                cacheable: true,
            });
        }
        return false;
    }

    // SVG/Typst: rasterize one page inline and report whether to come back for the rest.
    for p in targets {
        let Some(mt) = page_mtime(source, p) else {
            continue;
        };
        if cache.get(p, mt, out_w, out_h, state.zoom).is_some() {
            continue;
        }
        // VECVIEW_TIMING: time each warmed page, so the log shows whether a flip that had to render
        // live was one the prefetch simply hadn't reached yet.
        let t0 = std::env::var_os("VECVIEW_TIMING")
            .is_some()
            .then(std::time::Instant::now);
        let path = source.page_path(p);
        if !path.exists() {
            continue;
        }
        let Some(r) = renderer else { continue };
        match render_svg_frame(&path, r, out_w, out_h, state.zoom) {
            Ok(f) => {
                cache.insert(p, mt, state.zoom, f);
                if let Some(t0) = t0 {
                    eprintln!(
                        "vv-timing prefetch page {} = {:.1} ms",
                        p + 1,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                // Hand control back to the event loop; the next idle slice takes the following page.
                return true;
            }
            // Give up on a page that fails to render rather than retrying it every idle slice.
            Err(_) => return false,
        }
    }
    false
}

/// Render and display the current page. PDF via pdfium, SVG/Typst via the GPU renderer.
/// On failure (e.g. the file isn't generated yet), silently skip.
///
/// Fast path: when the view is a fresh page-centered render (no pan/zoom-in-progress, no pending
/// fit, not in copy mode), a matching cache entry is displayed as-is, skipping parse + rasterize.
/// Otherwise it renders live and, when the render is cacheable, stores the result.
// Each argument is a distinct piece of loop-owned draw state; bundling them would only obscure it.
#[allow(clippy::too_many_arguments)]
fn render_current(
    source: &Source,
    worker: Option<&mut RenderWorker>,
    state: &mut ViewState,
    renderer: Option<&Renderer>,
    backend: &dyn OutputBackend,
    last_render: &mut Option<(usize, SystemTime)>,
    base: &mut Option<BaseFrame>,
    cache: &mut FrameCache,
    display_seq: &mut u64,
) {
    // VECVIEW_TIMING: time the whole draw so a cache hit (display only) can be compared against a
    // miss (parse + rasterize + display). The backend's display() logs its own slice separately.
    let t0 = std::env::var_os("VECVIEW_TIMING")
        .is_some()
        .then(std::time::Instant::now);
    let (out_w, out_h) = available_area(backend.name(), state.scale);
    let on_worker = matches!(source, Source::Worker { .. });
    // A fresh, page-centered render is fully determined by the cache key. Panning/zoom-in-progress
    // (center set) and a pending fit depend on extra state, so they bypass the cache.
    //
    // Serving and storing differ over copy mode. It can't be served a cached frame directly because
    // the selection has to be overlaid first, but what would be *stored* is the clean page image,
    // which copy mode doesn't alter. Excluding it from storage as well used to mean re-rasterizing
    // the page on entering copy mode, on every flip made while in it, and again on the way out.
    let servable = state.center.is_none() && state.pending_fit.is_none() && !has_overlay(state);
    let cacheable = state.center.is_none() && state.pending_fit.is_none();
    let mtime = page_mtime(source, state.page);

    if servable {
        if let Some(mt) = mtime {
            if let Some(frame) = cache.get(state.page, mt, out_w, out_h, state.zoom) {
                let vp = frame.viewport;
                state.last_vw = vp[2];
                state.last_vh = vp[3];
                state.center = Some((vp[0] + vp[2] / 2.0, vp[1] + vp[3] / 2.0));
                state.last_viewport = Some(vp);
                // Nothing is overlaid, so there is no base to keep. One left from an earlier page
                // would be shown by the next overlay-only redraw in place of this one.
                *base = None;
                match backend.display(&frame.rgba, frame.out_w, frame.out_h) {
                    // Match the live SVG/Typst path, which records the drawn (page, mtime); PDF
                    // leaves last_render untouched.
                    Ok(()) if !on_worker => *last_render = Some((state.page, mt)),
                    Ok(()) => {}
                    Err(e) => eprintln!("vecview: render error: {e:#}"),
                }
                if let Some(t0) = t0 {
                    eprintln!(
                        "vv-timing draw page {} = {:.1} ms (cache hit)",
                        state.page + 1,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                return;
            }
        }
    }

    // Copy mode changes only the overlay, not the page image, so a cached frame can serve as the
    // clean base instead of rasterizing the same page again — that re-render is pure latency
    // between the keypress and the caret appearing, and copy mode pays it on every page flip too.
    //
    // Reuse is safe in two cases: the view is page-centered (`center` unset — what a page flip
    // leaves behind, and cached frames are rendered exactly that way), or the cached viewport
    // matches what's on screen. A pan or zoom fails both, and the normal path below then produces a
    // frame that matches the current view.
    if has_overlay(state) && state.pending_fit.is_none() {
        if let Some(mt) = mtime {
            let hit = cache
                .get(state.page, mt, out_w, out_h, state.zoom)
                .filter(|f| state.center.is_none() || state.last_viewport == Some(f.viewport));
            if let Some(frame) = hit {
                let (fw, fh, vp) = (frame.out_w, frame.out_h, frame.viewport);
                let clean = frame.rgba.clone();
                // Adopt the viewport before overlaying: mouse-to-glyph mapping reads it, so leaving
                // the previous page's viewport in place would land clicks on the wrong characters.
                state.last_vw = vp[2];
                state.last_vh = vp[3];
                state.center = Some((vp[0] + vp[2] / 2.0, vp[1] + vp[3] / 2.0));
                state.last_viewport = Some(vp);
                let mut shown = clean.clone();
                overlay(&mut shown, fw, fh, vp, state);
                *base = Some(BaseFrame {
                    out_w: fw,
                    out_h: fh,
                    viewport: vp,
                    rgba: clean,
                });
                if let Err(e) = backend.display(&shown, fw, fh) {
                    eprintln!("vecview: render error: {e:#}");
                }
                if let Some(t0) = t0 {
                    eprintln!(
                        "vv-timing draw page {} = {:.1} ms (copy overlay, cache hit)",
                        state.page + 1,
                        t0.elapsed().as_secs_f64() * 1000.0
                    );
                }
                return;
            }
        }
    }

    // Cache miss (or a non-cacheable view). PDF is handed to the worker and drawn when the frame
    // comes back as `Msg::Rendered`; the point of the worker is that this returns immediately and
    // the loop stays free to read input while the page rasterizes.
    if on_worker {
        let Some(w) = worker else { return };
        *display_seq = w.show(ViewRequest {
            page: state.page,
            zoom: state.zoom,
            center: state.center,
            // Taken, not copied: the fit is consumed by this request and applied to the frame that
            // comes back, matching how the synchronous path consumed it.
            fit: state.pending_fit.take(),
            out_w,
            out_h,
            mtime: mtime.unwrap_or(SystemTime::UNIX_EPOCH),
            cacheable,
        });
        return;
    }

    let result = {
        let path = source.page_path(state.page);
        if !path.exists() {
            return;
        }
        let Some(renderer) = renderer else { return };
        let r = render_and_display(&path, renderer, backend, state, base);
        if r.is_ok() {
            *last_render = mtime.map(|m| (state.page, m));
        }
        r
    };

    match result {
        Ok(frame) => {
            if cacheable {
                if let Some(mt) = mtime {
                    cache.insert(state.page, mt, state.zoom, frame);
                }
            }
            if let Some(t0) = t0 {
                eprintln!(
                    "vv-timing draw page {} = {:.1} ms (rendered)",
                    state.page + 1,
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
        Err(e) => eprintln!("vecview: render error: {e:#}"),
    }
}

/// Report the VECVIEW_TIMING startup figure the first time a page reaches the screen, then disarm
/// it. Taken at that point rather than after the initial draw call because the PDF path's first
/// frame is rasterized off-thread and isn't on screen when that call returns.
fn report_startup(at: &mut Option<Instant>) {
    let Some(t0) = at.take() else { return };
    if std::env::var_os("VECVIEW_TIMING").is_some() {
        eprintln!(
            "vv-timing startup (launch -> first page on screen) = {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
    }
}

/// Take a frame back from the render worker. Returns whether it was put on screen.
///
/// It goes into the cache either way — the page is likely to be revisited — but it is only put on
/// screen when it still matches the view we're on. A frame whose request has been superseded (the
/// user flipped again while it rasterized) would otherwise flash a page already moved past.
///
/// The caller must take the returned value as the answer to "did this frame reach the screen"
/// rather than re-deriving it: treating a frame that was dropped here as drawn would cancel the
/// pending redraw for the page actually in view, leaving the display stuck on the previous one.
fn accept_rendered(
    frame: RenderedPage,
    state: &mut ViewState,
    backend: &dyn OutputBackend,
    base: &mut Option<BaseFrame>,
    cache: &mut FrameCache,
    display_seq: u64,
) -> bool {
    let RenderedPage {
        page,
        rgba,
        out_w,
        out_h,
        viewport,
        zoom,
        mtime,
        cacheable,
        for_display,
        seq,
    } = frame;

    let showable = for_display && seq == display_seq && page == state.page;
    if showable {
        // A fit request is resolved on the worker (it needs the content box), so the zoom it
        // settled on is authoritative here.
        state.zoom = zoom;
        state.last_vw = viewport[2];
        state.last_vh = viewport[3];
        state.center = Some((
            viewport[0] + viewport[2] / 2.0,
            viewport[1] + viewport[3] / 2.0,
        ));
        state.last_viewport = Some(viewport);
        // With an overlay, keep the clean base for later caret or match moves, and draw the
        // overlay on a throwaway clone.
        let shown = if has_overlay(state) {
            *base = Some(BaseFrame {
                out_w,
                out_h,
                viewport,
                rgba: rgba.clone(),
            });
            let mut s = rgba.clone();
            overlay(&mut s, out_w, out_h, viewport, state);
            Some(s)
        } else {
            *base = None;
            None
        };
        let result = match &shown {
            Some(s) => backend.display(s, out_w, out_h),
            None => backend.display(&rgba, out_w, out_h),
        };
        if let Err(e) = result {
            eprintln!("vecview: render error: {e:#}");
        }
    }

    if cacheable {
        cache.insert(
            page,
            mtime,
            zoom,
            RenderedFrame {
                rgba,
                out_w,
                out_h,
                viewport,
            },
        );
    }
    showable
}

/// Fill outside the page (the letterbox) with a dark color. Because pdfium paints even outside the
/// page with the white clear_color, match the SVG renderer (`LETTERBOX` = 0.10 gray equivalent) to
/// make the page boundary visible. Forward-transform the page rect [0,0,pw,ph] (pt) from viewport
/// to output pixels and repaint only outside it. When zoomed in (the page covers the output), the
/// rect contains the whole output, so this does nothing.
fn fill_letterbox(rgba: &mut [u8], out_w: u32, out_h: u32, viewport: [f32; 4], pw: f32, ph: f32) {
    let [vx, vy, vw, vh] = viewport;
    let sx = out_w as f32 / vw.max(1.0);
    let sy = out_h as f32 / vh.max(1.0);
    let x0 = ((0.0 - vx) * sx).round();
    let y0 = ((0.0 - vy) * sy).round();
    let x1 = ((pw - vx) * sx).round();
    let y1 = ((ph - vy) * sy).round();
    const C: u8 = 26; // LETTERBOX(0.10) to 8-bit (0.10*255 ≈ 26).
    for y in 0..out_h {
        let inside_y = (y as f32) >= y0 && (y as f32) < y1;
        for x in 0..out_w {
            if inside_y && (x as f32) >= x0 && (x as f32) < x1 {
                continue; // Inside the page: leave as-is.
            }
            let idx = ((y * out_w + x) * 4) as usize;
            rgba[idx] = C;
            rgba[idx + 1] = C;
            rgba[idx + 2] = C;
            rgba[idx + 3] = 255;
        }
    }
}

/// Headless render (`--render`): draw one page to RGBA with no terminal and no interaction, and
/// output it as PNG. The render path is the same as interactive mode (PDF=pdfium, SVG/Typst=wgpu),
/// and the output is the actual pixels of `--size`.
fn render_headless(args: &Args) -> Result<()> {
    let (out_w, out_h) = match args.size.as_deref() {
        Some(s) => {
            parse_size(s).ok_or_else(|| anyhow!("invalid --size format (e.g. 800x1000): {s}"))?
        }
        None => bail!("--render requires --size (e.g. --size 800x1000)"),
    };
    let output = args.output.as_deref().unwrap_or("-");
    let zoom = args.zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    let page_idx = args.page.saturating_sub(1);

    let ext = extension(&args.file);
    let rgba = match ext.as_str() {
        e if opens_on_worker(e) => {
            render_worker::render_once(&args.file, page_idx, zoom, out_w, out_h)?
        }
        "svg" => {
            let renderer = Renderer::new().context("renderer initialization")?;
            render_svg_file(&args.file, &renderer, out_w, out_h, zoom)?
        }
        "typ" => render_typ_headless(&args.file, page_idx, out_w, out_h, zoom)?,
        "md" | "markdown" => render_md_headless(&args.file, page_idx, out_w, out_h, zoom)?,
        other => bail!("{}", unsupported(other)),
    };
    write_png(&rgba, out_w, out_h, output)
}

/// Headlessly run a one-shot Typst compile (`typst compile`) to generate SVG and draw the
/// requested page. The output is created in the temp directory as `vv-render-<stem>-<pid>-{p}.svg`
/// and cleaned up after drawing.
fn render_typ_headless(
    file: &Path,
    page: usize,
    out_w: u32,
    out_h: u32,
    zoom: u32,
) -> Result<Vec<u8>> {
    if which_typst().is_none() {
        bail!("typst is not on PATH. Typst rendering requires typst.");
    }
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("vv");
    let root = typst_root(file);
    compile_typst_headless(file, root.as_deref(), stem, page, out_w, out_h, zoom)
}

/// Headlessly render one page of a Markdown file: generate a temp typst wrapper that renders it via
/// the cmarker package, compile it, and draw the page. Same cleanup as the typst path.
fn render_md_headless(
    file: &Path,
    page: usize,
    out_w: u32,
    out_h: u32,
    zoom: u32,
) -> Result<Vec<u8>> {
    if which_typst().is_none() {
        bail!("typst is not on PATH. Markdown rendering uses typst + the cmarker package.");
    }
    let dir = std::env::temp_dir();
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("vv");
    let tag = std::process::id();
    // Named with the same prefix the compile cleanup sweeps, so the wrapper is removed too.
    let wrapper = dir.join(format!("vv-render-{stem}-{tag}-main.typ"));
    std::fs::write(&wrapper, cmarker_wrapper_src(file)?)
        .context("failed to write markdown wrapper")?;
    // --root "/" so typst may read the .md (and absolute-path images) outside the temp dir.
    compile_typst_headless(
        &wrapper,
        Some(&md_root(file)),
        stem,
        page,
        out_w,
        out_h,
        zoom,
    )
}

/// Shared by [`render_typ_headless`] / [`render_md_headless`]: compile `main` with `typst compile`
/// (optional `--root`), then rasterize page `page` of the emitted SVGs. Temp SVGs (and any temp
/// `vv-render-<stem>-<pid>-*` files such as a markdown wrapper) are cleaned up afterward.
fn compile_typst_headless(
    main: &Path,
    root: Option<&Path>,
    stem: &str,
    page: usize,
    out_w: u32,
    out_h: u32,
    zoom: u32,
) -> Result<Vec<u8>> {
    let dir = std::env::temp_dir();
    let tag = std::process::id();
    let template = dir.join(format!("vv-render-{stem}-{tag}-{{p}}.svg"));
    let mut cmd = Command::new("typst");
    cmd.arg("compile");
    if let Some(r) = root {
        cmd.arg("--root").arg(r);
    }
    let ok = cmd
        .arg(main)
        .arg(&template)
        .arg("--format")
        .arg("svg")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit()) // Show compile errors.
        .status()
        .context("failed to launch typst compile")?
        .success();
    // Delete the temp files we emitted (all page SVGs plus any wrapper).
    let cleanup = || {
        let prefix = format!("vv-render-{stem}-{tag}-");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&prefix))
                {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    };
    if !ok {
        cleanup();
        bail!("typst compile failed");
    }
    let page_svg = dir.join(format!("vv-render-{stem}-{tag}-{}.svg", page + 1));
    if !page_svg.exists() {
        cleanup();
        bail!(
            "page out of range, or SVG was not generated: page {}",
            page + 1
        );
    }
    let renderer = Renderer::new().context("renderer initialization")?;
    let res = render_svg_file(&page_svg, &renderer, out_w, out_h, zoom);
    cleanup();
    res
}

/// The root a Markdown wrapper is compiled with, so that typst may read the `.md` (and the images
/// it names by absolute path) from anywhere: `/` on Unix; on Windows the root of the `.md`'s drive,
/// where typst's paths start with `/` too (see `typst_abs_path`).
fn md_root(md: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::Component;
        let abs = canonicalize(md).unwrap_or_else(|_| md.to_path_buf());
        if let Some(Component::Prefix(p)) = abs.components().next() {
            // "C:" + "\\" = "C:\\" (Path::join("\\") would replace the path, not extend it).
            let mut root = p.as_os_str().to_owned();
            root.push("\\");
            return PathBuf::from(root);
        }
    }
    let _ = md;
    PathBuf::from("/")
}

/// An absolute path as typst names it under the root `md_root` gives: as is on Unix; on Windows
/// without the drive, with `/` between the parts (typst rejects a `\`).
fn typst_abs_path(abs: &Path) -> String {
    #[cfg(windows)]
    {
        use std::path::Component;
        let parts: Vec<_> = abs
            .components()
            .filter_map(|c| match c {
                Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        return format!("/{}", parts.join("/"));
    }
    #[allow(unreachable_code)]
    abs.to_string_lossy().into_owned()
}

/// Build the source of a temp typst file that renders a Markdown file via the cmarker package.
/// `typst watch`/`compile` tracks the `read()` dependency, so editing the `.md` triggers a rebuild.
fn cmarker_wrapper_src(md: &Path) -> Result<String> {
    let md_abs = canonicalize(md).unwrap_or_else(|_| md.to_path_buf());
    // Escape the path for a typst string literal.
    let esc = typst_abs_path(&md_abs)
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    // Page geometry. Default to a paged size (A4) so a long document splits into pages that vv's
    // page navigation (j/k, PageUp/Down) can flip through, instead of one giant scroll-only page.
    // VECVIEW_MD_PAGE overrides: "auto" = single continuous page; otherwise a typst paper name
    // (e.g. "a4", "us-letter").
    let page_set = match std::env::var("VECVIEW_MD_PAGE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
    {
        Some(s) if s == "auto" => "#set page(width: 21cm, height: auto, margin: 1.5cm)".to_string(),
        Some(s) if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            format!("#set page(paper: \"{s}\", margin: 1.5cm)")
        }
        _ => "#set page(paper: \"a4\", margin: 1.5cm)".to_string(),
    };
    Ok(format!(
        "#import \"@preview/cmarker:0.1.9\"\n\
         {page_set}\n\
         #set text(size: 11pt)\n\
         #cmarker.render(read(\"{esc}\"))\n"
    ))
}

/// Open an SVG file and draw it to RGBA at the page-center, given-zoom viewport (shared by headless).
fn render_svg_file(
    path: &Path,
    renderer: &Renderer,
    out_w: u32,
    out_h: u32,
    zoom: u32,
) -> Result<Vec<u8>> {
    let doc = SvgDocument::open(path.to_str().ok_or_else(|| anyhow!("path is not UTF-8"))?)?;
    let page = doc.render_page(0)?;
    let pw = page.width.max(1.0);
    let ph = page.height.max(1.0);
    let viewport = viewport_for(pw, ph, out_w, out_h, zoom, (pw / 2.0, ph / 2.0));
    renderer.render(&page, out_w, out_h, viewport)
}

/// Write RGBA8 (out_w×out_h) as PNG to `output`. If `output` is `-`, write to stdout.
fn write_png(rgba: &[u8], w: u32, h: u32, output: &str) -> Result<()> {
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder};
    use std::io::Write;
    let encode = |writer: &mut dyn std::io::Write| -> Result<()> {
        PngEncoder::new(writer)
            .write_image(rgba, w, h, ExtendedColorType::Rgba8)
            .map_err(|e| anyhow!("PNG encode failed: {e}"))
    };
    if output == "-" {
        let mut out = std::io::stdout().lock();
        encode(&mut out)?;
        out.flush()?;
    } else {
        let f = std::fs::File::create(output)
            .with_context(|| format!("cannot create output file: {output}"))?;
        let mut w = std::io::BufWriter::new(f);
        encode(&mut w)?;
        w.flush()?;
    }
    Ok(())
}

/// Parse `"WxH"` (separator `x`/`X`) into (width, height) pixels. 0 is disallowed; clamp the upper bound to 16384.
fn parse_size(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once(['x', 'X'])?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    Some((w.min(16384), h.min(16384)))
}

/// Among `vecview-<stem>-<pid>-…` files in `dir`, delete those whose `<pid>` process is no longer
/// alive (i.e. files left behind without cleanup after a past crash, etc.). Files of other running
/// instances are kept since their PID is alive. See `process_alive` for the OSes where it works.
fn sweep_dead_typst_pages(dir: &Path, stem: &str) {
    let prefix = format!("vecview-{stem}-");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // Strip "vecview-<stem>-" and extract the following digit string (the PID).
        let Some(rest) = name.strip_prefix(&prefix) else {
            continue;
        };
        let pid_str: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if !process_alive(pid) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether the PID's process is alive. On Linux, judge by the presence of `/proc/<pid>`; on Windows,
/// whose temp folder is never cleared by itself, by opening the process and asking whether it has
/// exited. On other OSes, always return true (the safe side = don't delete) and perform no cleanup.
fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError, ERROR_ACCESS_DENIED, STILL_ACTIVE,
        };
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain Win32 calls on a handle opened and closed here.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // No such process, unless it belongs to someone we may not look at.
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            !ok || code == STILL_ACTIVE as u32
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        true
    }
}

/// Launch `typst watch <file> <tmp>-{p}.svg` and return (Source, child process).
fn spawn_typst_watch(typ: &Path) -> Result<(Source, Child)> {
    if which_typst().is_none() {
        bail!("typst is not on PATH. Typst preview requires typst.");
    }
    let stem = typ
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("vecview")
        .to_string();
    let dir = std::env::temp_dir();
    // The output path is process-specific (PID). Files don't collide even when the same document
    // is opened in multiple instances.
    let tag = std::process::id();
    // Clean up only leftovers from same-named documents whose process is dead (left behind after a
    // past crash, etc.). Files of other running instances are kept since their PID is alive. This
    // runs before watching starts, so no notification fires.
    sweep_dead_typst_pages(&dir, &stem);
    // One file per page ({p}), named with the page count ({t}) so the current edition can be told
    // apart from older ones (see `typst_current_total`).
    let template = dir.join(format!("vecview-{stem}-{tag}-{{p}}-of-{{t}}.svg"));

    let mut cmd = Command::new("typst");
    cmd.arg("watch")
        .arg(typ)
        .arg(&template)
        .arg("--format")
        .arg("svg");
    // Set typst's project root so leading-slash image paths (e.g. `image("/analysis/x.svg")`)
    // resolve against the project root rather than the document's own directory (typst's default).
    if let Some(root) = typst_root(typ) {
        cmd.arg("--root").arg(root);
    }
    let child = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped()) // Captured and surfaced in vv's status line (see the reader thread).
        .spawn()
        .context("failed to launch typst watch")?;

    Ok((
        Source::Typst {
            dir,
            stem,
            tag,
            total: Arc::new(AtomicUsize::new(0)),
        },
        child,
    ))
}

/// Launch a live Markdown preview. Writes a temp typst wrapper that renders the `.md` via the
/// cmarker package, then runs `typst watch` on it. typst tracks the `read()` dependency, so editing
/// the `.md` recompiles and updates the preview, reusing the whole Typst pipeline (`Source::Typst`).
fn spawn_markdown_watch(md: &Path) -> Result<(Source, Child)> {
    if which_typst().is_none() {
        bail!("typst is not on PATH. Markdown preview renders via typst + the cmarker package.");
    }
    let stem = md
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("vecview")
        .to_string();
    let dir = std::env::temp_dir();
    let tag = std::process::id();
    sweep_dead_typst_pages(&dir, &stem);
    // The wrapper shares the page-file prefix so Source::cleanup() removes it on exit too. It is a
    // `.typ`, so owns() (which requires `.svg`) won't mistake it for a page.
    let wrapper = dir.join(format!("vecview-{stem}-{tag}-main.typ"));
    std::fs::write(&wrapper, cmarker_wrapper_src(md)?)
        .context("failed to write markdown wrapper")?;
    let template = dir.join(format!("vecview-{stem}-{tag}-{{p}}-of-{{t}}.svg"));

    // --root "/" so typst may read the .md (and absolute-path images) outside the temp dir.
    let child = Command::new("typst")
        .arg("watch")
        .arg("--root")
        .arg(md_root(md))
        .arg(&wrapper)
        .arg(&template)
        .arg("--format")
        .arg("svg")
        .stdout(Stdio::null())
        .stderr(Stdio::piped()) // Captured and surfaced in vv's status line (see the reader thread).
        .spawn()
        .context("failed to launch typst watch (markdown)")?;

    Ok((
        Source::Typst {
            dir,
            stem,
            tag,
            total: Arc::new(AtomicUsize::new(0)),
        },
        child,
    ))
}

/// Export a Typst or Markdown document to PDF via `typst compile`. Markdown is wrapped with the
/// cmarker package (same as the live preview) and compiled with `--root /`. stderr is captured (not
/// inherited) so this is safe to call while the interactive display is active.
fn export_to_pdf(file: &Path, ext: &str, out: &Path) -> Result<()> {
    if which_typst().is_none() {
        bail!("typst is not on PATH. PDF export requires typst.");
    }
    match ext {
        "typ" => {
            let root = typst_root(file);
            typst_compile_pdf(file, root.as_deref(), out)
        }
        "md" | "markdown" => {
            let dir = std::env::temp_dir();
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("vv");
            let tag = std::process::id();
            let wrapper = dir.join(format!("vv-export-{stem}-{tag}.typ"));
            std::fs::write(&wrapper, cmarker_wrapper_src(file)?)
                .context("failed to write markdown wrapper")?;
            let r = typst_compile_pdf(&wrapper, Some(&md_root(file)), out);
            let _ = std::fs::remove_file(&wrapper);
            r
        }
        other => bail!("PDF export supports only .typ and .md/.markdown (not .{other})"),
    }
}

/// `--text`: print each page's text followed by a form feed. A PDF is read as is; Typst and
/// Markdown are compiled to a temporary PDF first (Typst's SVG has no text, only paths).
fn dump_text(file: &Path, ext: &str) -> Result<()> {
    use std::io::Write;
    let temp = match ext {
        "pdf" => None,
        "typ" | "md" | "markdown" => {
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("vv");
            let out =
                std::env::temp_dir().join(format!("vv-text-{stem}-{}.pdf", std::process::id()));
            export_to_pdf(file, ext, &out)?;
            Some(out)
        }
        other => bail!("--text supports only .pdf, .typ and .md/.markdown (not .{other})"),
    };
    let result = (|| {
        let doc = vecview_pdf::Pdf::open(temp.as_deref().unwrap_or(file))?;
        let mut out = String::new();
        for p in 0..doc.page_count() {
            out.push_str(&search::plain(&doc.page_text(p)?));
            out.push('\x0c');
        }
        Ok::<_, anyhow::Error>(out)
    })();
    if let Some(t) = &temp {
        let _ = std::fs::remove_file(t);
    }
    std::io::stdout().write_all(result?.as_bytes())?;
    Ok(())
}

/// Run `typst compile <main> <out> --format pdf` (optional `--root`), capturing stderr so it never
/// leaks onto the terminal; a compile error is surfaced via the returned `Err`.
fn typst_compile_pdf(main: &Path, root: Option<&Path>, out: &Path) -> Result<()> {
    let mut cmd = Command::new("typst");
    cmd.arg("compile");
    if let Some(r) = root {
        cmd.arg("--root").arg(r);
    }
    let output = cmd
        .arg(main)
        .arg(out)
        .arg("--format")
        .arg("pdf")
        .output()
        .context("failed to launch typst compile (pdf)")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let detail = err
            .lines()
            .find(|l| l.to_lowercase().contains("error"))
            .unwrap_or_else(|| err.lines().next().unwrap_or(""))
            .trim();
        bail!("typst PDF compile failed: {detail}");
    }
    Ok(())
}

/// `std::fs::canonicalize`, but on Windows without the `\\?\` (or `\\?\UNC\`) prefix it adds: the
/// paths other programs (typst, editors, file URLs) give and expect have none, and comparing or
/// hashing a path with one against a path without it would fail.
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let canon = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        let s = canon.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
    }
    Ok(canon)
}

fn mtime_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn which_typst() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        // `std::env::consts::EXE_SUFFIX` is ".exe" on Windows, where the file is typst.exe.
        let candidate = dir.join(format!("typst{}", std::env::consts::EXE_SUFFIX));
        candidate.is_file().then_some(candidate)
    })
}

/// Best-effort typst project root for a document, used for `--root`. typst resolves leading-slash
/// absolute paths (e.g. `image("/analysis/x.svg")`) against the root and bounds file access to it;
/// its default is the document's own directory, which breaks documents whose assets live at the
/// project root while the `.typ` sits in a subdirectory.
///
/// Walk up from the document for a project marker (`typst.toml`, then a `.git` entry); the first
/// match — always an ancestor of the document, so a valid root — wins. With no marker, fall back to
/// the current directory when the document lives under it (so `vv sub/doc.typ` from a project root
/// still works). `None` keeps typst's default. Honors an explicit `TYPST_ROOT` if already set.
fn typst_root(doc: &Path) -> Option<PathBuf> {
    if std::env::var_os("TYPST_ROOT").is_some() {
        return None; // Respect the user's explicit choice; typst reads it itself.
    }
    let canon = canonicalize(doc).ok()?;
    let start = canon.parent()?;
    for dir in start.ancestors() {
        if dir.join("typst.toml").is_file() || dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
    }
    let cwd = canonicalize(std::env::current_dir().ok()?).ok()?;
    start.starts_with(&cwd).then_some(cwd)
}

/// Load the SVG and render/display the viewport for the current zoom/pan state.
fn render_and_display(
    svg_path: &Path,
    renderer: &Renderer,
    backend: &dyn OutputBackend,
    state: &mut ViewState,
    base: &mut Option<BaseFrame>,
) -> Result<RenderedFrame> {
    let doc = SvgDocument::open(
        svg_path
            .to_str()
            .ok_or_else(|| anyhow!("path is not UTF-8"))?,
    )?;
    let page = doc.render_page(0)?;
    let pw = page.width.max(1.0);
    let ph = page.height.max(1.0);

    // The output is always the pane (display area) size. Zoom is expressed by the size of the
    // viewport rect.
    let (out_w, out_h) = available_area(backend.name(), state.scale);

    // If there's a content-fit request, compute zoom/center from the content boundary and delegate
    // to the normal viewport computation.
    if let Some(fit) = state.pending_fit.take() {
        if let Some(bbox) = content_bbox(&page) {
            apply_fit(fit, bbox, pw, ph, out_w, out_h, state);
        }
    }

    // Compute the viewport from the center (page center if unset) and rasterize.
    let (rgba, viewport) = rasterize_svg(&page, renderer, out_w, out_h, state.zoom, state.center)?;
    state.last_vw = viewport[2];
    state.last_vh = viewport[3];
    // Save the clamped viewport center so subsequent panning doesn't break at the edges.
    state.center = Some((
        viewport[0] + viewport[2] / 2.0,
        viewport[1] + viewport[3] / 2.0,
    ));
    state.last_viewport = Some(viewport);

    // With an overlay, keep the clean base (reused across caret and match moves) and draw the
    // overlay on a throwaway clone.
    if has_overlay(state) {
        *base = Some(BaseFrame {
            out_w,
            out_h,
            viewport,
            rgba: rgba.clone(),
        });
        let mut shown = rgba.clone();
        overlay(&mut shown, out_w, out_h, viewport, state);
        backend.display(&shown, out_w, out_h)?;
    } else {
        *base = None;
        backend.display(&rgba, out_w, out_h)?;
    }
    Ok(RenderedFrame {
        rgba,
        out_w,
        out_h,
        viewport,
    })
}

/// Determine the resolution (pixels) to rasterize at.
///
/// With tmux placeholder placement, the terminal doesn't report pixel dimensions (width/height=0),
/// leaving no choice but to rely on cell count × an estimated cell size (8x16). In environments
/// where the actual cell size is larger than the estimate (HiDPI, etc.), this stays low-resolution
/// and gets stretched and blurred on the terminal side. So, only for placeholder, rasterize at
/// higher resolution and let the terminal's downscaling sharpen it (supersampling). The factor is
/// VECVIEW_SCALE (`scale`, default 1=native, 1..=4). A high factor grows transfer size with the
/// square of the factor and can crash the terminal under continuous operation, so the default is
/// native. Direct placement (a=T) and the framebuffer display native pixels, so always keep them
/// at native scale.
fn available_area(backend_name: &str, scale: u32) -> (u32, u32) {
    if backend_name.starts_with("framebuffer") {
        if let Some(sz) = read_fb_virtual_size() {
            return sz;
        }
    }
    // Over-render only for placeholder, where the image is downscaled into cols×rows cells.
    let ss = if backend_name.contains("placeholder") {
        scale
    } else {
        1
    };
    // The terminal's pixel size (estimated from cell count if unavailable, with a fixed value as a
    // last resort). The estimated cell size can be overridden with VECVIEW_CELL_PX=WxH. Over
    // SSH+tmux etc., pixel dimensions don't propagate (width/height=0) and the actual cell size
    // differs from the estimate, so Sixel displays shrunken; tuning it once per environment lets
    // the pane be filled correctly thereafter.
    // Cell size: VECVIEW_CELL_PX → TIOCGWINSZ → a one-shot terminal query (covers tmux), else 8x16.
    let (cell_w, cell_h) = cell_px().unwrap_or((8, 16));
    // On Windows window_size() always fails (no pixel size there); the cell count still comes.
    let ws = crossterm::terminal::window_size().or_else(|_| {
        crossterm::terminal::size().map(|(columns, rows)| crossterm::terminal::WindowSize {
            rows,
            columns,
            width: 0,
            height: 0,
        })
    });
    if let Ok(ws) = ws {
        if ws.width > 0 && ws.height > 0 {
            return (ws.width as u32, ws.height as u32);
        }
        if ws.columns > 0 && ws.rows > 0 {
            // With tmux passthrough sixel, when the image reaches the bottom of the pane (= the
            // bottom of the physical screen), the whole screen scrolls and even neighboring panes
            // break. Leave the bottom 1 row free so it doesn't reach the bottom edge.
            let rows = if backend_name.contains("passthrough") {
                (ws.rows as u32).saturating_sub(1).max(1)
            } else {
                ws.rows as u32
            };
            return (ws.columns as u32 * cell_w * ss, rows * cell_h * ss);
        }
    }
    (1280 * ss, 800 * ss)
}

/// Estimated cell size (width, height) for terminals that don't report pixel dimensions. Default
/// 8×16. Can be overridden with the `VECVIEW_CELL_PX="WxH"` environment variable (e.g. `10x17`).
/// Each value is clamped to 1..=128.
fn fallback_cell_px() -> (u32, u32) {
    std::env::var("VECVIEW_CELL_PX")
        .ok()
        .and_then(|s| parse_cell_px(&s))
        .unwrap_or((8, 16))
}

/// Whether the window the given tmux pane belongs to is currently active (in the foreground). None
/// if undeterminable. Used for the visibility check that clears the image when switching to another
/// window with tmux placeholder kitty.
fn pane_window_active(pane: &str) -> Option<bool> {
    let out = Command::new("tmux")
        .args(["display-message", "-p", "-t", pane, "#{window_active}"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim() == "1")
}

/// Add everything already queued on the channel to the received first message to form a burst.
/// Coalesces consecutive Reloads/keys into a single draw, and doesn't miss a Quit queued behind them.
fn drain_burst(first: Msg, rx: &mpsc::Receiver<Msg>) -> Vec<Msg> {
    let mut msgs = vec![first];
    while let Ok(m) = rx.try_recv() {
        msgs.push(m);
    }
    msgs
}

/// The minimum interval (ms) for image transfer during continuous input. Overridden by
/// `VECVIEW_MIN_FRAME_MS`, minimum 16. Smaller is smoother to follow but raises the risk of
/// outpacing the terminal and crashing it. The default is backend-dependent (`default`): tmux
/// passthrough (kitty placeholder / sixel) is heavy to transfer and piles up on the terminal side,
/// so be conservative; direct placement is native and light, so use a smaller value.
fn min_frame_ms(default: u64) -> u64 {
    std::env::var("VECVIEW_MIN_FRAME_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.max(16))
        .unwrap_or(default)
}

/// The periodic redraw interval (ms) for passthrough sixel. Overridden by `VECVIEW_REDRAW_MS`,
/// default 1000, minimum 100. Smaller restores faster after the image is cleared, but increases
/// the transfer volume of sixel resends accordingly.
fn redraw_interval_ms() -> u64 {
    std::env::var("VECVIEW_REDRAW_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.max(100))
        .unwrap_or(1000)
}

/// The visibility-polling interval (ms) for the tmux placeholder path. OFF by default: each tick
/// spawns `tmux display-message` to detect whether our window is active, and that query makes tmux
/// refresh the client (forcing the terminal to recomposite the large placeholder image), which pins
/// a CPU core even while idle. Enable with `VECVIEW_VIS_POLL_MS=<ms>` (minimum 100) only if the
/// lingering image when you switch tmux windows bothers you and your terminal tolerates the redraw.
fn vis_poll_ms() -> Option<u64> {
    match std::env::var("VECVIEW_VIS_POLL_MS") {
        Ok(s) => match s.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(v) => Some(v.max(100)),
            Err(_) => None,
        },
        Err(_) => None,
    }
}

/// Parse "WxH" (separator `x` or `X`) into (width, height). Each value is clamped to 1..=128.
fn parse_cell_px(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.trim().split_once(['x', 'X'])?;
    let w: u32 = w.trim().parse().ok()?;
    let h: u32 = h.trim().parse().ok()?;
    Some((w.clamp(1, 128), h.clamp(1, 128)))
}

/// Decide the supersampling factor. Precedence: CLI argument, then the VECVIEW_SCALE environment
/// variable, then a default of 1. All are clamped to 1..=4. The default is 1 (native) because, on
/// the tmux placeholder path, a high factor grows the per-frame transfer size with the square of the
/// factor, making it easy for the terminal (Ghostty, etc.) to fail to keep up with image updates and
/// crash under continuous operation. Specify 2 or higher in environments that want sharpness and can
/// take it.
fn resolve_scale(arg: Option<u32>) -> u32 {
    arg.or_else(|| {
        std::env::var("VECVIEW_SCALE")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
    })
    .unwrap_or(1)
    .clamp(1, 4)
}

/// Compute the bounding rect [x, y, w, h] of the content (ink) from all path vertices in the page
/// (including control points). Since pdftocairo's SVG has no full-page background rect, this is the
/// actual content boundary. None if there are no visible paths. Including control points makes it
/// slightly wider than the exact curve boundary, but it's sufficient for fitting purposes.
fn content_bbox(page: &Page) -> Option<[f32; 4]> {
    let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
    let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut acc = |[x, y]: [f32; 2]| {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    };
    for cmd in &page.commands {
        match cmd {
            DrawCommand::Path(p) => {
                for seg in &p.segments {
                    match *seg {
                        PathSegment::MoveTo(a) | PathSegment::LineTo(a) => acc(a),
                        PathSegment::QuadTo(c, a) => {
                            acc(c);
                            acc(a);
                        }
                        PathSegment::CubicTo(c1, c2, a) => {
                            acc(c1);
                            acc(c2);
                            acc(a);
                        }
                        PathSegment::Close => {}
                    }
                }
            }
            DrawCommand::Image(img) => {
                let [x, y, w, h] = img.rect;
                acc([x, y]);
                acc([x + w, y + h]);
            }
        }
    }
    (min_x.is_finite() && max_x > min_x && max_y > min_y).then_some([
        min_x,
        min_y,
        max_x - min_x,
        max_y - min_y,
    ])
}

/// Zoom and center that fit the content boundary `bbox`. Width = full left-right, Height = full
/// top-bottom. Zoom is computed as a ratio relative to the fit factor (s0=100%) and clamped to
/// range. Kept free of `ViewState` so the render worker, which has no view state, can fit too.
pub(crate) fn fit_zoom_center(
    fit: Fit,
    bbox: [f32; 4],
    pw: f32,
    ph: f32,
    out_w: u32,
    out_h: u32,
) -> (u32, (f32, f32)) {
    let [bx, by, bw, bh] = bbox;
    let bw = bw.max(1.0);
    let bh = bh.max(1.0);
    let s0 = (out_w as f32 / pw).min(out_h as f32 / ph); // The whole-page-fit (=100%) factor.
    let s = match fit {
        Fit::Width => out_w as f32 / bw,
        Fit::Height => out_h as f32 / bh,
    };
    let zoom = ((s / s0) * 100.0).round();
    (
        (zoom as i64).clamp(ZOOM_MIN as i64, ZOOM_MAX as i64) as u32,
        (bx + bw / 2.0, by + bh / 2.0),
    )
}

/// Set `state`'s zoom/center to fit the content boundary `bbox`.
fn apply_fit(
    fit: Fit,
    bbox: [f32; 4],
    pw: f32,
    ph: f32,
    out_w: u32,
    out_h: u32,
    state: &mut ViewState,
) {
    let (zoom, center) = fit_zoom_center(fit, bbox, pw, ph, out_w, out_h);
    state.zoom = zoom;
    state.center = Some(center);
}

/// Print the sizes the terminal reports and the render resolution derived from them, then exit (for investigating resolution).
fn probe_and_exit(backend: Option<&str>, scale: u32) -> ! {
    let b = detect_backend(backend);
    println!("backend            = {}", b.name());
    println!("scale (SS factor)  = {scale}");
    println!(
        "TMUX env           = {}",
        std::env::var_os("TMUX").is_some()
    );
    match config_path() {
        Some(p) if config_table().is_some() => {
            println!("config file        = {} (loaded)", p.display())
        }
        Some(p) => println!(
            "config file        = {} (absent or unparseable)",
            p.display()
        ),
        None => println!("config file        = none (no HOME/XDG_CONFIG_HOME/APPDATA)"),
    }
    // Effective values after the config file has been folded in, so this shows what actually applies.
    let effective: Vec<String> = CONFIG_ENV
        .iter()
        .filter_map(|(_, _, var)| {
            std::env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| format!("{var}={v}"))
        })
        .collect();
    println!(
        "effective settings = {}",
        if effective.is_empty() {
            "(all defaults)".to_string()
        } else {
            effective.join(" ")
        }
    );
    match crossterm::terminal::window_size() {
        Ok(ws) => {
            println!(
                "window_size        = columns={} rows={} width(px)={} height(px)={}",
                ws.columns, ws.rows, ws.width, ws.height
            );
            if ws.columns > 0 && ws.rows > 0 && ws.width > 0 && ws.height > 0 {
                println!(
                    "cell size(px)      = {} x {}",
                    ws.width as u32 / ws.columns as u32,
                    ws.height as u32 / ws.rows as u32
                );
            } else {
                println!("cell size(px)      = unknown (pixel values are 0 -> falls back to 8x16 estimate)");
            }
        }
        Err(e) => println!("window_size        = error: {e}"),
    }
    let (cw, ch) = fallback_cell_px();
    println!("fallback cell(px)  = {cw} x {ch}  <- used only if detection fails");
    // Detect the real cell size (may query the terminal via CSI 16 t); needs raw mode so the reply
    // isn't echoed/line-buffered.
    let raw = crossterm::terminal::enable_raw_mode().is_ok();
    let detected = cell_px();
    if raw {
        crossterm::terminal::disable_raw_mode().ok();
    }
    match detected {
        Some((dw, dh)) => println!(
            "detected cell(px)  = {dw} x {dh}  <- TIOCGWINSZ / CSI 16t query / VECVIEW_CELL_PX"
        ),
        None => println!("detected cell(px)  = none (using fallback)"),
    }
    let (w, h) = available_area(b.name(), scale);
    println!("available_area(px) = {w} x {h}  <- rasterizing at this resolution");
    std::process::exit(0);
}

fn read_fb_virtual_size() -> Option<(u32, u32)> {
    let s = std::fs::read_to_string("/sys/class/graphics/fb0/virtual_size").ok()?;
    let (w, h) = s.trim().split_once(',')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Compute the in-page viewport rect [x, y, w, h] to display. At zoom=100 the whole page fits the
/// display area (fit); raising zoom shrinks the viewport and magnifies around the center `center`.
/// The viewport's aspect ratio is matched to the output (out_w/out_h) to prevent distortion.
fn viewport_for(
    pw: f32,
    ph: f32,
    out_w: u32,
    out_h: u32,
    zoom: u32,
    center: (f32, f32),
) -> [f32; 4] {
    let pw = pw.max(1.0);
    let ph = ph.max(1.0);
    let s0 = (out_w as f32 / pw).min(out_h as f32 / ph);
    let s = s0 * (zoom as f32 / 100.0);
    let vw = out_w as f32 / s;
    let vh = out_h as f32 / s;
    [
        clamp_origin(center.0, vw, pw),
        clamp_origin(center.1, vh, ph),
        vw,
        vh,
    ]
}

/// Decide the viewport origin on one axis. When the viewport is smaller than the page (zoomed in),
/// keep the origin within the page so the white outside the page isn't shown. When larger (at or
/// below fit), center it (letterbox).
fn clamp_origin(center: f32, v: f32, p: f32) -> f32 {
    if v >= p {
        (p - v) / 2.0
    } else {
        (center - v / 2.0).clamp(0.0, p - v)
    }
}

#[cfg(test)]
mod tests {
    /// typst gets the Markdown file as `/dir/file.md` under the root of its drive.
    #[cfg(windows)]
    #[test]
    fn markdown_paths_for_typst_on_windows() {
        let dir = super::canonicalize(std::env::temp_dir()).unwrap();
        let md = dir.join(format!("vv-md-{}.md", std::process::id()));
        std::fs::write(&md, "# x").unwrap();
        let root = super::md_root(&md);
        assert_eq!(root.parent(), None, "a drive root: {}", root.display());
        assert!(md.starts_with(&root));
        let typst = super::typst_abs_path(&md);
        assert!(typst.starts_with('/') && !typst.contains('\\'), "{typst}");
        assert_eq!(root.join(typst.trim_start_matches('/')), md);
        assert!(!super::canonicalize(&md)
            .unwrap()
            .to_string_lossy()
            .starts_with(r"\\?\"));
        let _ = std::fs::remove_file(&md);
    }

    use super::{
        apply_fit, content_bbox, parse_cell_px, parse_key, prefetch_delay, resolve_scale,
        viewport_for, Action, Fit, Keymap, Search, Source, ViewState, PREFETCH_IDLE,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::collections::HashMap;
    use std::time::Duration;
    use vecview_core::{DrawCommand, Page, PathData, PathSegment};

    /// Write an empty page file `name` in `dir`, dated `age_s` seconds ago.
    fn page_file(dir: &std::path::Path, name: &str, age_s: u64) {
        let f = std::fs::File::create(dir.join(name)).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_s))
            .unwrap();
    }

    /// A fresh, empty directory for one test, removed when dropped.
    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("vv-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            TestDir(d)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn typst_source(dir: &std::path::Path) -> Source {
        Source::Typst {
            dir: dir.to_path_buf(),
            stem: "doc".into(),
            tag: 7,
            total: Default::default(),
        }
    }

    #[test]
    fn editing_one_page_keeps_the_pages_typst_did_not_rewrite() {
        // typst rewrites only the changed page, so page 3 keeps an old mtime but is still current.
        let dir = TestDir::new("one-page-edit");
        page_file(dir.path(), "vecview-doc-7-1-of-3.svg", 60);
        page_file(dir.path(), "vecview-doc-7-2-of-3.svg", 0);
        page_file(dir.path(), "vecview-doc-7-3-of-3.svg", 60);
        let src = typst_source(dir.path());
        src.refresh_typst_pages();
        assert_eq!(src.page_count(), 3);
        assert!(src.page_path(2).exists());
    }

    #[test]
    fn a_new_page_count_replaces_the_previous_edition() {
        let dir = TestDir::new("new-count");
        for p in 1..=3 {
            page_file(dir.path(), &format!("vecview-doc-7-{p}-of-3.svg"), 60);
        }
        for p in 1..=2 {
            page_file(dir.path(), &format!("vecview-doc-7-{p}-of-2.svg"), 0);
        }
        // Another instance's page, and this instance's text-layer PDF, are left alone.
        page_file(dir.path(), "vecview-doc-8-1-of-3.svg", 60);
        page_file(dir.path(), "vecview-doc-7-text.pdf", 60);
        let src = typst_source(dir.path());
        src.refresh_typst_pages();
        assert_eq!(src.page_count(), 2);
        assert_eq!(
            src.page_path(1),
            dir.path().join("vecview-doc-7-2-of-2.svg")
        );
        assert!(!dir.path().join("vecview-doc-7-3-of-3.svg").exists());
        assert!(dir.path().join("vecview-doc-8-1-of-3.svg").exists());
        assert!(dir.path().join("vecview-doc-7-text.pdf").exists());
    }

    fn key(code: KeyCode, ctrl: bool) -> KeyEvent {
        let m = if ctrl {
            KeyModifiers::CONTROL
        } else {
            KeyModifiers::NONE
        };
        KeyEvent::new(code, m)
    }

    #[test]
    fn parse_key_forms() {
        assert_eq!(parse_key("q"), Some((KeyCode::Char('q'), false)));
        assert_eq!(parse_key("+"), Some((KeyCode::Char('+'), false)));
        assert_eq!(parse_key("?"), Some((KeyCode::Char('?'), false)));
        assert_eq!(parse_key("ctrl+c"), Some((KeyCode::Char('c'), true)));
        assert_eq!(parse_key("left"), Some((KeyCode::Left, false)));
        assert_eq!(parse_key("space"), Some((KeyCode::Char(' '), false)));
        assert_eq!(parse_key("PageDown"), Some((KeyCode::PageDown, false)));
        assert_eq!(parse_key("esc"), Some((KeyCode::Esc, false)));
        assert_eq!(parse_key("foo"), None); // An unknown multi-character name is disallowed.
    }

    #[test]
    fn default_bindings_match_request() {
        // Defaults: arrows = pan, j/k = next/previous page, h/l = first/last page.
        let km = Keymap::build(&HashMap::new());
        assert!(matches!(
            km.action(&key(KeyCode::Up, false)),
            Some(Action::Pan(0.0, -1.0))
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Down, false)),
            Some(Action::Pan(0.0, 1.0))
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Left, false)),
            Some(Action::Pan(-1.0, 0.0))
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Right, false)),
            Some(Action::Pan(1.0, 0.0))
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Char('j'), false)),
            Some(Action::NextPage)
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Char('k'), false)),
            Some(Action::PrevPage)
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Char('h'), false)),
            Some(Action::FirstPage)
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Char('l'), false)),
            Some(Action::LastPage)
        ));
        assert!(matches!(
            km.action(&key(KeyCode::Char('c'), true)),
            Some(Action::Quit)
        ));
        // Esc is not bound to quit: it is the copy-mode cancel key, and a stray extra Esc after
        // leaving copy mode must not close the viewer.
        assert!(km.action(&key(KeyCode::Esc, false)).is_none());
        // The old hjkl pan is unassigned by default (h/l are different actions, j/k are pages).
        assert!(matches!(
            km.action(&key(KeyCode::Char('j'), false)),
            Some(Action::NextPage)
        ));
    }

    #[test]
    fn override_replaces_action_keys() {
        // Set next_page to space only. j becomes unassigned.
        let mut ov = HashMap::new();
        ov.insert("next_page".to_string(), vec!["space".to_string()]);
        let km = Keymap::build(&ov);
        assert!(matches!(
            km.action(&key(KeyCode::Char(' '), false)),
            Some(Action::NextPage)
        ));
        assert!(km.action(&key(KeyCode::Char('j'), false)).is_none());
        // prev_page, which wasn't overridden, stays at the default k.
        assert!(matches!(
            km.action(&key(KeyCode::Char('k'), false)),
            Some(Action::PrevPage)
        ));
    }

    #[test]
    fn n_moves_between_matches_only_while_a_search_is_active() {
        // A reader who put "next page" on n keeps it until they search.
        let mut ov = HashMap::new();
        ov.insert(
            "next_page".to_string(),
            vec!["n".to_string(), "space".to_string()],
        );
        let km = Keymap::build(&ov);
        let n = key(KeyCode::Char('n'), false);
        assert!(matches!(km.action_in(&n, false), Some(Action::NextPage)));
        assert!(matches!(km.action_in(&n, true), Some(Action::SearchNext)));
        // With the defaults n only ever means "next match".
        let km = Keymap::build(&HashMap::new());
        assert!(matches!(km.action_in(&n, false), Some(Action::SearchNext)));
        assert!(matches!(
            km.action(&key(KeyCode::Char('/'), false)),
            Some(Action::Search)
        ));
    }

    fn search() -> Search {
        Search {
            query: "x".to_string(),
            seq: 1,
            hits: Vec::new(),
            current: None,
            done: false,
            jump: true,
            stale: false,
        }
    }

    #[test]
    fn matches_stay_in_page_order_as_pages_arrive_out_of_order() {
        let m = |x: f32| vec![[x, 0.0, 1.0, 1.0]];
        let mut s = search();
        // Searching from page 2 of 4: pages arrive as 2, 3, 0, 1.
        assert!(!s.add_page(2, vec![]));
        assert!(s.add_page(3, vec![m(30.0), m(31.0)])); // First match: jump to it.
        assert_eq!(s.current, Some(0));
        assert!(!s.add_page(0, vec![m(0.0)])); // Earlier pages shift the current index...
        assert!(!s.add_page(1, vec![m(10.0)]));
        assert_eq!(s.current, Some(2)); // ...so it still points at the first match on page 3.
        let pages: Vec<usize> = s.hits.iter().map(|(p, _)| *p).collect();
        assert_eq!(pages, [0, 1, 3, 3]);
        // n and N wrap around the document.
        assert!(s.step(true) && s.step(true));
        assert_eq!(s.current, Some(0));
        assert!(s.step(false));
        assert_eq!(s.current, Some(3));
    }

    #[test]
    fn a_repeated_search_marks_the_match_but_does_not_move() {
        let mut s = Search {
            jump: false,
            ..search()
        };
        assert!(!s.add_page(0, vec![vec![[0.0, 0.0, 1.0, 1.0]]]));
        assert_eq!(s.current, Some(0));
        assert!(!search().step(true)); // Nothing found: nothing to step to.
    }

    fn path(segments: Vec<PathSegment>) -> DrawCommand {
        DrawCommand::Path(PathData {
            segments,
            fill: None,
            stroke: None,
        })
    }

    fn state() -> ViewState {
        ViewState {
            page: 0,
            zoom: 100,
            center: None,
            last_vw: 0.0,
            last_vh: 0.0,
            scale: 2,
            pending_fit: None,
            help: false,
            copy: None,
            last_viewport: None,
            status: None,
            search: None,
            search_input: None,
        }
    }

    fn glyph(ch: char, x: f32, y: f32) -> vecview_pdf::Glyph {
        vecview_pdf::Glyph {
            ch,
            rect: [x, y, 8.0, 10.0],
        }
    }

    #[test]
    fn copy_mode_groups_lines_and_drops_control_chars() {
        // Two lines (y=0 and y=20), with pdfium-derived \r\n (zero-rect control characters) in between.
        let glyphs = vec![
            glyph('a', 0.0, 0.0),
            glyph('b', 8.0, 0.0),
            vecview_pdf::Glyph {
                ch: '\r',
                rect: [0.0, 0.0, 0.0, 0.0],
            },
            vecview_pdf::Glyph {
                ch: '\n',
                rect: [0.0, 0.0, 0.0, 0.0],
            },
            glyph('c', 0.0, 20.0),
            glyph('d', 8.0, 20.0),
        ];
        let cm = super::CopyMode::new(glyphs).unwrap();
        // Control characters are excluded, and the 4 visible characters split into 2 lines.
        assert_eq!(cm.glyphs.len(), 4);
        assert_eq!(cm.lines.len(), 2);
        assert_eq!(cm.lines[0], vec![0, 1]);
        assert_eq!(cm.lines[1], vec![2, 3]);
    }

    #[test]
    fn copy_mode_selected_text_inserts_newline_on_line_change() {
        let glyphs = vec![
            glyph('a', 0.0, 0.0),
            glyph('b', 8.0, 0.0),
            glyph('c', 0.0, 20.0),
        ];
        let mut cm = super::CopyMode::new(glyphs).unwrap();
        cm.anchor = Some(0);
        cm.cursor = 2; // Select all.
        assert_eq!(cm.selected_text(), "ab\nc");
        // If unselected, only the single caret character.
        cm.anchor = None;
        cm.cursor = 1;
        assert_eq!(cm.selected_text(), "b");
    }

    #[test]
    fn copy_mode_vertical_move_keeps_column() {
        // Two lines, 3 characters each. On the upper line at the 2nd character, move down -> near the 2nd character of the lower line.
        let glyphs = vec![
            glyph('a', 0.0, 0.0),
            glyph('b', 8.0, 0.0),
            glyph('c', 16.0, 0.0),
            glyph('d', 0.0, 20.0),
            glyph('e', 8.0, 20.0),
            glyph('f', 16.0, 20.0),
        ];
        let mut cm = super::CopyMode::new(glyphs).unwrap();
        cm.cursor = 1; // 'b' (x≈8).
        cm.move_line(1);
        assert_eq!(cm.glyphs[cm.cursor].ch, 'e'); // Same column on the lower line.
        cm.move_line(-1);
        assert_eq!(cm.glyphs[cm.cursor].ch, 'b');
    }

    #[test]
    fn content_bbox_spans_all_vertices() {
        // The bounding rect covering all vertices (including control points) of two paths.
        let page = Page {
            width: 1000.0,
            height: 1000.0,
            commands: vec![
                path(vec![
                    PathSegment::MoveTo([200.0, 300.0]),
                    PathSegment::LineTo([400.0, 300.0]),
                ]),
                path(vec![
                    PathSegment::MoveTo([300.0, 400.0]),
                    PathSegment::CubicTo([350.0, 450.0], [700.0, 500.0], [600.0, 700.0]),
                ]),
            ],
        };
        // x:200..700, y:300..700 -> [200,300, 500,400].
        assert_eq!(content_bbox(&page), Some([200.0, 300.0, 500.0, 400.0]));
    }

    #[test]
    fn content_bbox_empty_is_none() {
        let page = Page {
            width: 100.0,
            height: 100.0,
            commands: vec![],
        };
        assert_eq!(content_bbox(&page), None);
    }

    #[test]
    fn fit_width_fills_output_width_and_centers_on_content() {
        // Page 1000x1000 into 1000x1000 output (s0=1). Content [200,300,600,400].
        // Width fit: s=out_w/bw=1000/600=1.667 -> zoom=167%, center = content center (500,500).
        let mut s = state();
        apply_fit(
            Fit::Width,
            [200.0, 300.0, 600.0, 400.0],
            1000.0,
            1000.0,
            1000,
            1000,
            &mut s,
        );
        assert_eq!(s.zoom, 167);
        assert_eq!(s.center, Some((500.0, 500.0)));
    }

    #[test]
    fn fit_height_fills_output_height() {
        // Height fit: s=out_h/bh=1000/400=2.5 -> zoom=250%, center = content center.
        let mut s = state();
        apply_fit(
            Fit::Height,
            [200.0, 300.0, 600.0, 400.0],
            1000.0,
            1000.0,
            1000,
            1000,
            &mut s,
        );
        assert_eq!(s.zoom, 250);
        assert_eq!(s.center, Some((500.0, 500.0)));
    }

    #[test]
    fn parse_cell_px_accepts_x_separator_and_clamps() {
        assert_eq!(parse_cell_px("10x17"), Some((10, 17)));
        assert_eq!(parse_cell_px(" 12 X 24 "), Some((12, 24)));
        assert_eq!(parse_cell_px("0x999"), Some((1, 128))); // clamped to 1..=128
        assert_eq!(parse_cell_px("8"), None);
        assert_eq!(parse_cell_px("axb"), None);
    }

    #[test]
    fn scale_precedence_arg_over_env_with_clamp() {
        // The argument takes top priority. Out-of-range values are clamped to 1..=4.
        assert_eq!(resolve_scale(Some(3)), 3);
        assert_eq!(resolve_scale(Some(9)), 4);
        assert_eq!(resolve_scale(Some(0)), 1);
    }

    #[test]
    fn fit_shows_whole_page_centered() {
        // A 2:1 page into 1000x1000. The fit factor is width-limited at s0=5, viewport = 200x200,
        // and center (100,50), giving [0, -50, 200, 200] (margins top and bottom).
        let vp = viewport_for(200.0, 100.0, 1000, 1000, 100, (100.0, 50.0));
        assert_eq!(vp, [0.0, -50.0, 200.0, 200.0]);
    }

    #[test]
    fn zoom_in_shrinks_viewport_around_center() {
        // At 200%, a square 100x100 page into 1000x1000. s0=10, s=20, viewport=50x50,
        // center (50,50) -> [25, 25, 50, 50].
        let vp = viewport_for(100.0, 100.0, 1000, 1000, 200, (50.0, 50.0));
        assert_eq!(vp, [25.0, 25.0, 50.0, 50.0]);
    }

    #[test]
    fn prefetch_waits_out_the_idle_period_then_runs() {
        let long_ago = Some(PREFETCH_IDLE * 2);
        assert_eq!(
            prefetch_delay(true, true, false, false, None),
            Some(Duration::ZERO)
        );
        assert_eq!(
            prefetch_delay(true, true, false, false, long_ago),
            Some(Duration::ZERO)
        );
        let recent = Duration::from_millis(20);
        assert_eq!(
            prefetch_delay(true, true, false, false, Some(recent)),
            Some(PREFETCH_IDLE - recent)
        );
    }

    #[test]
    fn prefetch_never_asks_for_a_wakeup_it_would_not_use() {
        // Each of these holds the prefetch back. Returning Some(ZERO) for any of them would make the
        // event loop's wait return at once with nothing to do, spinning a core: help or copy mode
        // staying open is how that used to happen.
        let idle = Some(PREFETCH_IDLE * 2);
        assert_eq!(
            prefetch_delay(false, true, false, false, idle),
            None,
            "nothing pending"
        );
        assert_eq!(
            prefetch_delay(true, false, false, false, idle),
            None,
            "window hidden"
        );
        assert_eq!(
            prefetch_delay(true, true, true, false, idle),
            None,
            "draw pending"
        );
        assert_eq!(
            prefetch_delay(true, true, false, true, idle),
            None,
            "help or copy mode"
        );
    }

    #[test]
    fn viewport_clamped_inside_page_at_edge() {
        // Even when panning to the edge, while zoomed in the viewport doesn't overflow outside the page (white).
        // 100x100, 200%, viewport 50x50, center at the bottom-right corner (100,100) -> origin clamped at [50,50].
        let vp = viewport_for(100.0, 100.0, 1000, 1000, 200, (100.0, 100.0));
        assert_eq!(vp, [50.0, 50.0, 50.0, 50.0]);
    }
}
