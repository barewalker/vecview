//! Kitty Graphics Protocol backend. Transfers RGBA8 directly with `f=32`.
//!
//! It has two placement modes:
//! - **Direct placement** (non-tmux): `a=T` displays the image directly at the cursor position.
//! - **Unicode placeholder** (tmux): the image is transferred as a virtual placement (`U=1`), and
//!   "text cells" are drawn using the `U+10EEEE` placeholder character with row/column diacritics.
//!   tmux tracks these as ordinary text cells, so the image stays correctly within the pane
//!   boundaries. This mode is used inside tmux because `a=T` direct placement would otherwise
//!   always end up at the top-left of the window, since tmux does not understand the pane
//!   placement of graphics. Requires `set -g allow-passthrough on` on the tmux side.

use std::cell::{Cell, RefCell};
use std::io::Write;

use anyhow::Result;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use vecview_core::OutputBackend;

/// Compresses RGBA with zlib (RFC 1950). Prepares data to send via kitty graphics `o=z`. The
/// compression level favors speed (mostly-white pages compress well even at a low level). Writing
/// to a Vec never fails.
fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    let _ = enc.write_all(data);
    enc.finish().unwrap_or_default()
}

/// Maximum length of one chunk of the base64 payload (Kitty's recommended 4096 bytes).
const CHUNK: usize = 4096;

/// Horizontal bands the placeholder image is split into.
///
/// Each band is transmitted as its own image, and a redraw only resends the bands whose pixels
/// actually changed. The redraw that matters is the caret moving through a copy-mode selection:
/// it alters a line or two, yet used to retransmit the whole page — 2.7 MB compressed for a page
/// with photographs, at ~22 ms of zlib per keystroke. Per-band, that becomes a fraction of it.
///
/// Bounded by the 4 bits the band occupies in the image ID (see [`KittyBackend::band_id`]). Finer
/// bands localize a change better but add a transfer's worth of protocol overhead each, and 8 over
/// a typical pane already puts a band at well under ten rows.
const BANDS: usize = 8;

/// Unicode placeholder character U+10EEEE.
const PLACEHOLDER: char = '\u{10EEEE}';

pub struct KittyBackend {
    /// Wrap each APC in tmux's DCS passthrough (`\ePtmux;`…). Real tmux only — herdr and bare
    /// kitty-capable terminals parse the raw APC directly, so this stays false for them.
    passthrough: bool,
    /// Place the image as a virtual placement (`U=1`) plus Unicode placeholder cells instead of a
    /// direct (`a=T`) placement. Required by any pane multiplexer (tmux, herdr) so the image is
    /// tracked as text cells and clipped within the pane. It also lets herdr — which never reports
    /// a pixel cell size to the pane — size the image by the cell grid (`c=`/`r=`) instead of by
    /// pixels; direct/pixel placement can't be positioned without a known cell size.
    placeholder: bool,
    /// Base of the image IDs (23 bits) unique to this vecview instance. Kitty image IDs are global
    /// to the terminal, so when multiple vecviews run across multiple windows, a fixed ID would
    /// cause them to overwrite and wrongly delete each other's images. We derive a unique value
    /// from the PID and encode it in the placeholder's foreground color (24-bit truecolor). For
    /// double buffering we alternate this with the value that has bit23 set ([`next_id`](Self::next_id)).
    base_id: u32,
    /// The buffer to use next (false=base_id, true=base_id|0x800000). Flips on every display.
    toggle: RefCell<bool>,
    /// The image ID currently displayed (the previous frame). To be freed after the next frame is drawn.
    live: RefCell<Option<u32>>,
    /// The most recent placeholder cell footprint (cols, rows). Only on a change do we clear the
    /// whole screen to sweep away the previous frame's leftover cells.
    last_footprint: RefCell<Option<(u32, u32)>>,
    /// Image ID on screen for each band of the placeholder image, or `None` if that band has never
    /// been sent. Indexed by band. See [`BANDS`].
    band_live: RefCell<Vec<Option<u32>>>,
    /// The pixels of the previous placeholder frame, kept solely to find which bands changed.
    /// Costs one full-resolution buffer of memory and a memcmp per frame, and saves compressing
    /// and transmitting the bands that are identical — a trade that pays off by a wide margin, as
    /// compression dominates the frame time.
    last_frame: RefCell<Option<Vec<u8>>>,
    /// Bytes actually written for the frame being drawn, accumulated across bands. Reported under
    /// VECVIEW_TIMING, where it is the number that says whether band-skipping is doing its job.
    sent_bytes: Cell<usize>,
    /// Bands transmitted for the frame being drawn, out of [`BANDS`].
    sent_bands: Cell<usize>,
}

impl KittyBackend {
    /// A bare kitty-capable terminal (`tmux=false`) or real tmux (`tmux=true`). tmux needs both DCS
    /// passthrough and placeholder placement.
    pub fn new(tmux: bool) -> Self {
        Self::with_modes(tmux, tmux)
    }

    /// herdr (and any multiplexer that parses raw kitty APC yet still needs pane-tracked
    /// placement): placeholder placement, no tmux DCS wrapping.
    pub fn placeholder_raw() -> Self {
        Self::with_modes(false, true)
    }

    fn with_modes(passthrough: bool, placeholder: bool) -> Self {
        // Fit the PID into 23 bits to use as the base ID (avoiding 0). Leave bit23 free, as it is
        // used for the double-buffer toggle. The chance of colliding with another concurrent
        // instance is effectively zero.
        let base_id = (std::process::id() & 0x007F_FFFF).max(1);
        Self {
            passthrough,
            placeholder,
            base_id,
            toggle: RefCell::new(false),
            live: RefCell::new(None),
            last_footprint: RefCell::new(None),
            band_live: RefCell::new(vec![None; BANDS]),
            last_frame: RefCell::new(None),
            sent_bytes: Cell::new(0),
            sent_bands: Cell::new(0),
        }
    }

    /// Image ID for one band of the placeholder image, under buffer `toggle`.
    ///
    /// The ID has to fit in the 24 bits addressable by the placeholder cell's foreground color, and
    /// now has to distinguish bands as well, so the layout is: instance (19 bits, from the PID) |
    /// band (4 bits) | toggle (1 bit). The instance part is narrower than the single-image `base_id`
    /// but still leaves collision between concurrent vecviews effectively impossible.
    fn band_id(&self, band: usize, toggle: bool) -> u32 {
        let instance = (self.base_id & 0x0007_FFFF).max(1);
        (instance << 5) | (((band as u32) & 0xF) << 1) | u32::from(toggle)
    }

    /// The image ID to use for the next frame (alternating between base_id and base_id|bit23). With
    /// double buffering, the new frame is transferred under a different ID than the old frame, and
    /// the old ID is freed after drawing, so we switch without clearing the screen during transfer
    /// (preventing flicker). Each ID is always freed before reuse, so nothing accumulates on the
    /// terminal side.
    fn next_id(&self) -> u32 {
        let mut t = self.toggle.borrow_mut();
        *t = !*t;
        if *t {
            self.base_id | 0x0080_0000
        } else {
            self.base_id
        }
    }

    /// Writes an APC that frees the image and placement for the given ID (d=I,i=id). It only deletes
    /// our own ID, so it does not affect other instances' images.
    fn delete_id(&self, out: &mut impl Write, id: u32) -> std::io::Result<()> {
        let body = format!("_Ga=d,d=I,i={id}");
        self.write_apc(out, body.as_bytes())
    }

    /// Frees both image IDs used by this instance (on clear/exit).
    fn delete_own(&self, out: &mut impl Write) -> std::io::Result<()> {
        self.delete_id(out, self.base_id)?;
        self.delete_id(out, self.base_id | 0x0080_0000)?;
        // The placeholder path addresses images per band under a different ID layout, so those have
        // to be swept too or they outlive the session on the terminal side.
        for band in 0..BANDS {
            self.delete_id(out, self.band_id(band, false))?;
            self.delete_id(out, self.band_id(band, true))?;
        }
        Ok(())
    }

    /// Writes out an APC graphics sequence (wrapping it for tmux if necessary).
    /// `body` is the `_G...` part (the content, without the leading ESC or trailing ST).
    fn write_apc(&self, out: &mut impl Write, body: &[u8]) -> std::io::Result<()> {
        if self.passthrough {
            out.write_all(b"\x1bPtmux;")?;
            // Embed the entire inner APC sequence (including the ESC), doubling each ESC.
            let mut seq = Vec::with_capacity(body.len() + 4);
            seq.extend_from_slice(b"\x1b");
            seq.extend_from_slice(body);
            seq.extend_from_slice(b"\x1b\\");
            for &b in &seq {
                if b == 0x1b {
                    out.write_all(b"\x1b\x1b")?;
                } else {
                    out.write_all(&[b])?;
                }
            }
            out.write_all(b"\x1b\\")?;
        } else {
            out.write_all(b"\x1b")?;
            out.write_all(body)?;
            out.write_all(b"\x1b\\")?;
        }
        Ok(())
    }

    /// Transfers the image data in 4096-byte chunks. `first_control` is the control-key string
    /// attached to the first chunk (e.g. `a=T,f=32,s=W,v=H`).
    fn transmit(
        &self,
        out: &mut impl Write,
        rgba: &[u8],
        first_control: &str,
    ) -> std::io::Result<()> {
        // RGBA tends to be mostly a single color (white background), so zlib compression (o=z) is
        // dramatically effective. s/v (pixel dimensions) stay at the uncompressed size. This greatly
        // reduces the amount transferred over tmux passthrough.
        let payload = STANDARD.encode(zlib_compress(rgba));
        self.sent_bytes.set(self.sent_bytes.get() + payload.len());
        let bytes = payload.as_bytes();
        let chunks: Vec<&[u8]> = bytes.chunks(CHUNK).collect();
        let last = chunks.len().saturating_sub(1);
        for (i, chunk) in chunks.iter().enumerate() {
            let more = if i == last { 0 } else { 1 };
            let mut body = Vec::new();
            if i == 0 {
                write!(body, "_G{first_control},o=z,m={more};")?;
            } else {
                write!(body, "_Gm={more};")?;
            }
            body.extend_from_slice(chunk);
            self.write_apc(out, &body)?;
        }
        Ok(())
    }

    /// Direct placement (non-tmux): with double buffering, the new image is overlaid at the same
    /// origin while the old image stays displayed, and the old image is freed only after being
    /// covered. Since we don't clear the whole screen with 2J, there is no blank frame (flicker)
    /// between erasing and the new image arriving.
    fn display_direct(
        &self,
        out: &mut impl Write,
        rgba: &[u8],
        w: u32,
        h: u32,
    ) -> std::io::Result<()> {
        let new_id = self.next_id();
        let old = *self.live.borrow();
        // Move the cursor back to the origin and overlay the new image at the same size while the
        // old image stays displayed (it covers it, so there is no blank).
        out.write_all(b"\x1b[H")?;
        self.transmit(out, rgba, &format!("a=T,q=2,i={new_id},f=32,s={w},v={h}"))?;
        // The new image now covers it, so free the old image (the terminal always holds 1-2 images).
        if let Some(old_id) = old {
            if old_id != new_id {
                self.delete_id(out, old_id)?;
            }
        }
        *self.live.borrow_mut() = Some(new_id);
        Ok(())
    }

    /// Unicode placeholder placement (tmux, herdr): transfers the image as a virtual placement and
    /// draws placeholder cells. The cells are ordinary text, so the multiplexer places them
    /// correctly within the pane.
    ///
    /// The image goes out as [`BANDS`] horizontal strips, each its own kitty image, and a band whose
    /// pixels are identical to the previous frame is skipped entirely — neither compressed nor sent,
    /// and its cells left untouched. Compression dominates the cost of a frame, so a redraw that
    /// changes a line or two (the caret moving through a selection) drops from the price of a whole
    /// page to that of one strip.
    fn display_placeholder(
        &self,
        out: &mut impl Write,
        rgba: &[u8],
        w: u32,
        h: u32,
    ) -> std::io::Result<()> {
        let (cols, rows) = cell_footprint(w, h);

        // Only when the cell footprint changes (terminal resize etc.) do we clear the whole screen
        // to sweep away the previous frame's extra cells. Normally the size is the same, so we don't
        // clear and instead overwrite the new cells in place below. Clearing the whole screen with
        // 2J every frame would leave the screen blank between erasing and the new image arriving,
        // causing flicker (transfer is especially slow over SSH+tmux).
        let resized = *self.last_footprint.borrow() != Some((cols, rows));
        if resized {
            out.write_all(b"\x1b[2J\x1b[H")?;
            // The cells are gone, so nothing on screen can be reused.
            self.band_live
                .borrow_mut()
                .iter_mut()
                .for_each(|b| *b = None);
            *self.last_frame.borrow_mut() = None;
        }

        let stride = (w * 4) as usize;
        let mut buf = [0u8; 4];
        for band in 0..BANDS {
            // Split by cell rows and derive the pixel rows from them, so band edges land on cell
            // boundaries even when the image is taller than rows*cell_h (supersampling).
            let r0 = (rows as usize * band / BANDS) as u32;
            let r1 = (rows as usize * (band + 1) / BANDS) as u32;
            if r1 <= r0 {
                continue; // Fewer rows than bands: this one is empty.
            }
            let y0 = (h as u64 * r0 as u64 / rows as u64) as usize;
            let y1 = (h as u64 * r1 as u64 / rows as u64) as usize;
            let span = y0 * stride..y1 * stride;

            let old = self.band_live.borrow()[band];
            // Unchanged pixels mean the band already on screen is still correct.
            let unchanged = old.is_some()
                && self.last_frame.borrow().as_ref().is_some_and(|p| {
                    p.len() == rgba.len() && p[span.clone()] == rgba[span.clone()]
                });
            if unchanged {
                continue;
            }

            // Alternate the ID per band so the band on screen stays displayed while its replacement
            // transfers — the same double buffering as the single-image path, band by band.
            let id = self.band_id(band, !matches!(old, Some(o) if o & 1 == 1));
            self.sent_bands.set(self.sent_bands.get() + 1);
            self.transmit(
                out,
                &rgba[span],
                &format!(
                    "a=T,q=2,U=1,i={id},f=32,s={w},v={},c={cols},r={}",
                    y1 - y0,
                    r1 - r0
                ),
            )?;

            // Point this band's cells at the new ID (id = r<<16 | g<<8 | b). Row diacritics are
            // relative to the band, since each band is a separate image starting at its own row 0.
            let (r, g, b) = ((id >> 16) & 0xff, (id >> 8) & 0xff, id & 0xff);
            write!(out, "\x1b[38;2;{r};{g};{b}m")?;
            for y in r0..r1 {
                // To the start of the line (in tmux this is pane-relative cursor movement).
                write!(out, "\x1b[{};1H", y + 1)?;
                for x in 0..cols {
                    out.write_all(PLACEHOLDER.encode_utf8(&mut buf).as_bytes())?;
                    out.write_all(diacritic(y - r0).encode_utf8(&mut buf).as_bytes())?;
                    out.write_all(diacritic(x).encode_utf8(&mut buf).as_bytes())?;
                }
            }
            out.write_all(b"\x1b[0m")?;

            // Free the band's previous image now that no cell references it. Each band holds at most
            // two images, so repeated redraws can't accumulate on the terminal side.
            if let Some(old_id) = old {
                if old_id != id {
                    self.delete_id(out, old_id)?;
                }
            }
            self.band_live.borrow_mut()[band] = Some(id);
        }

        // Keep this frame as the reference for the next comparison, reusing the existing allocation
        // when the size matches (it does on every frame that isn't a resize).
        {
            let mut slot = self.last_frame.borrow_mut();
            match slot.as_mut() {
                Some(p) if p.len() == rgba.len() => p.copy_from_slice(rgba),
                _ => *slot = Some(rgba.to_vec()),
            }
        }
        *self.last_footprint.borrow_mut() = Some((cols, rows));
        Ok(())
    }
}

impl OutputBackend for KittyBackend {
    fn name(&self) -> &str {
        match (self.passthrough, self.placeholder) {
            (true, _) => "kitty (tmux placeholder)",
            (false, true) => "kitty (herdr placeholder)",
            (false, false) => "kitty",
        }
    }

    fn is_supported(&self) -> bool {
        true
    }

    fn enter(&self) -> Result<()> {
        // Switch to the alternate screen + hide the cursor. On exit, the original screen is restored
        // and nothing drawn remains.
        let mut out = std::io::stdout().lock();
        out.write_all(b"\x1b[?1049h\x1b[?25l")?;
        out.flush()?;
        Ok(())
    }

    fn leave(&self) -> Result<()> {
        let mut out = std::io::stdout().lock();
        // Delete our own already-transferred images (both buffers), then show the cursor and leave
        // the alternate screen. We only delete our own IDs, so another vecview's images in another
        // window remain.
        self.delete_own(&mut out)?;
        out.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l")?;
        out.flush()?;
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        // Clearing the screen alone leaves Kitty images behind, so first delete our own images
        // (both buffers) while preserving other instances'.
        let mut out = std::io::stdout().lock();
        self.delete_own(&mut out)?;
        out.write_all(b"\x1b[2J\x1b[H")?;
        out.flush()?;
        // Since we deleted the images, reset the double-buffer state so the next display performs a
        // clean full-clear + redraw (leaving no leftover cells or references to freed IDs). The
        // per-band state has to go with it: keeping it would let the next frame skip a band as
        // "unchanged" when the image behind it no longer exists.
        *self.live.borrow_mut() = None;
        *self.last_footprint.borrow_mut() = None;
        self.band_live
            .borrow_mut()
            .iter_mut()
            .for_each(|b| *b = None);
        *self.last_frame.borrow_mut() = None;
        Ok(())
    }

    fn display(&self, rgba: &[u8], width: u32, height: u32) -> Result<()> {
        let timing = std::env::var_os("VECVIEW_TIMING").is_some();
        let t0 = timing.then(std::time::Instant::now);
        self.sent_bytes.set(0);
        self.sent_bands.set(0);
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        if self.placeholder {
            self.display_placeholder(&mut out, rgba, width, height)?;
        } else {
            self.display_direct(&mut out, rgba, width, height)?;
        }
        out.flush()?;
        // VECVIEW_TIMING: report the encode + write-to-terminal cost (this is vecview's own cost; it
        // excludes the multiplexer's async decode/composite, which happens after the bytes are sent).
        if let Some(t0) = t0 {
            eprintln!(
                "vv-timing display {width}x{height} = {:.1} ms ({}/{} bands, {} bytes sent)",
                t0.elapsed().as_secs_f64() * 1000.0,
                self.sent_bands.get(),
                BANDS,
                self.sent_bytes.get()
            );
        }
        Ok(())
    }
}

/// Computes the number of cells (columns/rows) the image should occupy from the terminal's cell
/// size. Caps it by the size of the diacritics table and the terminal's cell count.
fn cell_footprint(w: u32, h: u32) -> (u32, u32) {
    // cols/rows come from the (reliable) character grid; the pixel cell size from the shared
    // detector (env / TIOCGWINSZ / terminal query) so it matches available_area's resolution.
    // terminal::size(), not window_size(): the latter fails on Windows (no pixel size there).
    let (max_cols, max_rows) = match crossterm::terminal::size() {
        Ok((c, r)) if c > 0 && r > 0 => (c as u32, r as u32),
        _ => (80, 24),
    };
    let (cell_w, cell_h) = crate::cell_px().unwrap_or((8, 16));
    let cols = (w / cell_w)
        .max(1)
        .min(max_cols)
        .min(DIACRITICS.len() as u32);
    let rows = (h / cell_h)
        .max(1)
        .min(max_rows)
        .min(DIACRITICS.len() as u32);
    (cols, rows)
}

/// Returns the n-th row/column diacritic (out-of-range values are clamped to the last).
fn diacritic(n: u32) -> char {
    let idx = (n as usize).min(DIACRITICS.len() - 1);
    char::from_u32(DIACRITICS[idx]).unwrap_or('\u{0305}')
}

/// Kitty's row/column diacritics table (`gen/rowcolumn-diacritics.txt`). The N-th diacritic
/// represents the value N (row/column number).
const DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE, 0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7,
    0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2,
    0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE,
    0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA,
    0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1,
    0xA8E2, 0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF, 0xAAC1,
    0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38, 0x1D185, 0x1D186,
    0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242, 0x1D243, 0x1D244,
];
