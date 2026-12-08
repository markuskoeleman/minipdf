#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(debug_assertions)]
macro_rules! app_log {
    ($($arg:tt)*) => { eprintln!($($arg)*) };
}

#[cfg(not(debug_assertions))]
macro_rules! app_log {
    ($($arg:tt)*) => {{}};
}

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs,
    num::NonZeroU32,
    path::PathBuf,
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

mod synthetic_bold;

// Release GUI launches should not keep a terminal session attached. When the
// binary is invoked as the command of a terminal emulator (rather than from an
// already-open interactive shell), detaching makes that command process exit
// so the terminal emulator can close its window. An interactive shell itself
// cannot be closed safely by a child process.
#[cfg(all(target_os = "linux", not(debug_assertions)))]
fn detach_release_terminal() {
    let has_tty = unsafe {
        libc::isatty(libc::STDIN_FILENO) == 1
            || libc::isatty(libc::STDOUT_FILENO) == 1
            || libc::isatty(libc::STDERR_FILENO) == 1
    };

    if has_tty {
        // Fork before creating any GUI or MuPDF state. The original process
        // exits so a terminal emulator running minipdf as its command can close;
        // the child becomes a new session and cannot keep the terminal attached.
        unsafe {
            let pid = libc::fork();
            if pid > 0 {
                libc::_exit(0);
            } else if pid == 0 {
                let _ = libc::setsid();
            }
            // If fork fails, continue in the original process; stdio is still
            // redirected below, so the viewer remains silent.
        }
    }
}

#[cfg(not(all(target_os = "linux", not(debug_assertions))))]
fn detach_release_terminal() {}

// Release GUI launches should never write diagnostics to inherited streams,
// including output emitted by native dependencies.
#[cfg(all(unix, not(debug_assertions)))]
fn silence_release_stdio() {
    use std::{
        fs::OpenOptions,
        os::fd::AsRawFd,
    };

    let Ok(null_device) = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    else {
        return;
    };

    let fd = null_device.as_raw_fd();
    unsafe {
        let _ = libc::dup2(fd, libc::STDIN_FILENO);
        let _ = libc::dup2(fd, libc::STDOUT_FILENO);
        let _ = libc::dup2(fd, libc::STDERR_FILENO);
    }
}

#[cfg(not(all(unix, not(debug_assertions))))]
fn silence_release_stdio() {}

use font8x8::{BASIC_FONTS, UnicodeFonts};
use fontdue::{Font as RasterFont, FontSettings};
use mupdf::link::LinkDestination;
use mupdf::{Colorspace, Device, Document, Matrix, Outline as MuPdfOutline, Page, Pixmap, Rect};
use softbuffer::{Context, Rect as BufferRect, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
    window::{Window, WindowId},
};

// Keep a small horizontal gutter, but let the rendered page use the full
// available height. The background stays black in both normal and inverted
// modes; inversion is applied only to pixels belonging to the PDF page.
const PAGE_MARGIN_X_PX: u32 = 28;
const PAGE_MARGIN_Y_PX: u32 = 0;
// Gap between facing pages in adaptive book view.
const BOOK_PAGE_GAP_PX: u32 = 28;
const BACKGROUND: u32 = 0x0000_0000;
const RGB_INVERT_MASK: u32 = 0x00FF_FFFF;
const OUTLINE_MARGIN_X: usize = 40;
const OUTLINE_MARGIN_TOP: usize = 14;
const OUTLINE_MARGIN_RIGHT: usize = 12;
const OUTLINE_HEADER_HEIGHT: usize = 22;
const OUTLINE_ROW_HEIGHT: usize = 21;
const OUTLINE_INDENT_PX: usize = 18;
// The outline is an opaque view, not a translucent overlay over the PDF.
const OUTLINE_BACKGROUND: u32 = 0x0000_0000;
// Reserve this column on every row so enabling hints never shifts titles.
const OUTLINE_HINT_GUTTER_PX: usize = 56;
// Keep this exact physical-key order for both page-link and outline hints.
// The semicolon key is intentionally included as the final label character.
const HINT_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm;";

// Search is opt-in. While it is active, scan a few milliseconds at a time so
// input and redraw events continue to be processed between page searches.
const SEARCH_SCAN_BUDGET: Duration = Duration::from_millis(2);
const SEARCH_SCAN_INTERVAL: Duration = Duration::from_millis(5);
const SEARCH_MAX_HITS_PER_PAGE: u32 = 4096;
const SEARCH_MAX_TOTAL_HITS: usize = 250_000;

// Auto-trim analysis is deliberately tiny: one grayscale preview whose longest
// side is at most 320 px. Only the resulting four page-space coordinates are
// cached; the preview pixmap is dropped immediately.
const CROP_ANALYSIS_MAX_SIDE: f32 = 320.0;
const CROP_BACKGROUND_DELTA: u8 = 12;
const CROP_PADDING_POINTS: f32 = 8.0;

struct PageBitmap {
    page: usize,
    viewport_width: u32,
    viewport_height: u32,
    width: u32,
    height: u32,
    // Pixels are converted once from MuPDF's RGB pixmap into Softbuffer's
    // 0x00RRGGBB representation. The same cache serves normal frames and
    // restoring small outline damage regions.
    pixels: Vec<u32>,
    inverted: bool,
    bold_text: bool,
    crop_enabled: bool,
    // Mapping from MuPDF page coordinates to this cached pixmap. These values
    // let link hints be painted after the page bitmap has been copied, without
    // rerendering or modifying the cached PDF pixels.
    scale: f32,
    // Retained separately for cache-reuse validation. Book View now renders
    // every page at this independently fitted scale, never at its partner's scale.
    single_page_scale: f32,
    page_to_bitmap_x: f32,
    page_to_bitmap_y: f32,
}

// Outline entries live in a compact arena. Children and parents are node IDs,
// so moving through a large tree never clones titles or allocates path vectors.
struct OutlineNode {
    title: String,
    destination: Option<LinkDestination>,
    page_number: Option<usize>,
    page_label: Option<String>,
    parent: Option<usize>,
    children: Vec<usize>,
    depth: usize,
}

struct OutlineData {
    nodes: Vec<OutlineNode>,
    roots: Vec<usize>,
}

#[derive(Clone, Copy)]
struct VisibleOutlineEntry {
    node_id: usize,
    parent_visible: Option<usize>,
    depth: usize,
}

#[derive(Clone)]
struct OutlineState {
    selected: usize,
    scroll_offset: usize,
    expanded: HashSet<usize>,
    visible: Vec<VisibleOutlineEntry>,
}

struct CachedGlyph {
    xmin: i32,
    ymin: i32,
    width: usize,
    height: usize,
    advance: f32,
    bitmap: Vec<u8>,
}

// A small cached system-font rasterizer makes labels and outline text crisp
// without bringing in a widget or graphics stack. font8x8 remains a fallback
// for minimal systems without an installed monospace font.
struct TextRenderer {
    font: Option<RasterFont>,
    glyphs: HashMap<char, CachedGlyph>,
    font_size: f32,
    ascent: f32,
    line_height: f32,
    advance: f32,
}

#[derive(Clone, Copy)]
struct PageLink {
    bounds: Rect,
    destination: LinkDestination,
}

#[derive(Clone, Copy)]
enum HintAnchor {
    PageRect { page_index: usize, bounds: Rect },
    OutlineRow(usize),
}

#[derive(Clone)]
struct HintTarget {
    label: String,
    destination: LinkDestination,
    anchor: HintAnchor,
}

#[derive(Clone)]
enum HintOrigin {
    Page,
    Outline(OutlineState),
}

struct HintState {
    open_new_instance: bool,
    origin: HintOrigin,
    typed: String,
    targets: Vec<HintTarget>,
}

struct SearchPromptState {
    query: String,
}

#[derive(Clone, Copy)]
struct SearchMatch {
    page_index: usize,
    bounds: Rect,
}

struct SearchState {
    query: String,
    matches: Vec<SearchMatch>,
    // Each page's matches occupy one contiguous range in `matches`. This keeps
    // painting a page proportional to the hits on that page, not the whole PDF.
    page_ranges: Vec<Option<(usize, usize)>>,
    start_page: usize,
    scanned_pages: usize,
    current_match: Option<usize>,
    pending_steps: i64,
    complete: bool,
    truncated: bool,
    message: Option<String>,
}

impl SearchState {
    fn new(query: String, start_page: usize, page_count: usize) -> Self {
        Self {
            query,
            matches: Vec::with_capacity(64),
            page_ranges: vec![None; page_count],
            start_page,
            scanned_pages: 0,
            current_match: None,
            pending_steps: 0,
            complete: false,
            truncated: false,
            message: None,
        }
    }

    fn move_by(&mut self, delta: i64) -> bool {
        if delta == 0 {
            return false;
        }

        // Once navigation reaches the edge of the results scanned so far,
        // queue further n/N presses until more pages are searched. Opposite
        // presses cancel queued movement instead of unexpectedly moving back
        // after another result arrives.
        if self.pending_steps != 0 {
            self.pending_steps = self.pending_steps.saturating_add(delta);
            return false;
        }

        if self.matches.is_empty() {
            if !self.complete {
                self.pending_steps = delta;
            }
            return false;
        }

        let current = self.current_match.unwrap_or(0) as i64;
        let candidate = current.saturating_add(delta);
        let count = self.matches.len() as i64;
        if (0..count).contains(&candidate) {
            self.current_match = Some(candidate as usize);
            return true;
        }

        if self.complete {
            self.current_match = Some(candidate.rem_euclid(count) as usize);
            return true;
        }

        self.pending_steps = self.pending_steps.saturating_add(delta);
        false
    }

    // Consume queued n/N movements as results arrive. Use arithmetic rather
    // than a per-step loop so a burst of repeated key events remains O(1).
    // At end-of-document, remaining movement wraps through the result set.
    fn settle_pending_steps(&mut self) -> bool {
        let previous = self.current_match;
        if self.current_match.is_none() && !self.matches.is_empty() {
            self.current_match = Some(0);
        }

        let count = self.matches.len();
        if let Some(mut current) = self.current_match {
            if self.pending_steps > 0 {
                let available = (count - 1 - current) as i64;
                let consumed = self.pending_steps.min(available);
                current += consumed as usize;
                self.pending_steps -= consumed;
            } else if self.pending_steps < 0 {
                let available = current as i64;
                let consumed = self.pending_steps.max(-available);
                current -= (-consumed) as usize;
                self.pending_steps -= consumed;
            }

            if self.complete && self.pending_steps != 0 && count > 0 {
                let displacement = self.pending_steps.rem_euclid(count as i64) as usize;
                current = (current + displacement) % count;
                self.pending_steps = 0;
            }
            self.current_match = Some(current);
        } else if self.complete {
            self.pending_steps = 0;
        }

        self.current_match != previous
    }
}

enum UiMode {
    Normal,
    Outline(OutlineState),
    Hints(HintState),
    SearchPrompt(SearchPromptState),
}

// Damage describes logical changes between consecutive frames. When Softbuffer
// returns an older buffer, draw() merges recent requests so that buffer can be
// reconstructed before it is presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingDamage {
    None,
    Full,
    OutlineBody,
    // A small fixed set keeps repeated j/k presses allocation-free, including
    // when a returned Wayland buffer is several frames old.
    OutlineRows { rows: [usize; 128], len: u8 },
}

fn merge_damage(a: PendingDamage, b: PendingDamage) -> PendingDamage {
    use PendingDamage::*;
    match (a, b) {
        (Full, _) | (_, Full) => Full,
        (OutlineBody, _) | (_, OutlineBody) => OutlineBody,
        (None, other) | (other, None) => other,
        (
            OutlineRows { rows: a_rows, len: a_len },
            OutlineRows { rows: b_rows, len: b_len },
        ) => {
            let mut rows = [0usize; 128];
            let mut len = 0usize;
            for row in a_rows[..a_len as usize]
                .iter()
                .chain(b_rows[..b_len as usize].iter())
                .copied()
            {
                if rows[..len].contains(&row) {
                    continue;
                }
                if len == rows.len() {
                    return OutlineBody;
                }
                rows[len] = row;
                len += 1;
            }
            OutlineRows { rows, len: len as u8 }
        }
    }
}

fn outline_rows_damage(first: usize, second: Option<usize>) -> PendingDamage {
    let mut rows = [0usize; 128];
    rows[0] = first;
    let len = if let Some(second) = second.filter(|row| *row != first) {
        rows[1] = second;
        2
    } else {
        1
    };
    PendingDamage::OutlineRows { rows, len }
}

#[derive(Clone, Copy)]
struct StartupOptions {
    page_index: usize,
    invert_colors: bool,
    bold_text: bool,
    crop_enabled: bool,
    book_view: bool,
}

struct App {
    document: Document,
    pdf_path: PathBuf,
    page_count: usize,
    page_index: usize,
    outline: OutlineData,
    page_links: Vec<Option<Vec<PageLink>>>,
    search: Option<SearchState>,
    text_renderer: TextRenderer,
    mode: UiMode,
    context: Context<OwnedDisplayHandle>,
    window: Option<Rc<Window>>,
    surface: Option<Surface<OwnedDisplayHandle, Rc<Window>>>,
    surface_size: Option<(u32, u32)>,
    // `cached_page` is always the requested/current page. In book view,
    // `cached_companion` holds its adjacent partner (previous or next page).
    cached_page: Option<PageBitmap>,
    cached_companion: Option<PageBitmap>,
    // Cache successful and unsuccessful spread-fit checks for the current
    // page/viewport/settings combination, avoiding repeated neighbor loads.
    book_pair_checked: Option<(usize, u32, u32, bool, bool)>,
    book_view: bool,
    pending_damage: PendingDamage,
    // Newest logical frame damage first. Softbuffer buffers commonly have age
    // 1 or 2, but retain a few frames so unusual backend ages remain correct.
    damage_history: Vec<PendingDamage>,
    // Reused scratch space for the one or two damage rectangles submitted per frame.
    damage_rects: Vec<BufferRect>,
    // One small optional rectangle per page. `None` means not analysed yet.
    crop_bounds_cache: Vec<Option<Rect>>,
    invert_colors: bool,
    bold_text: bool,
    crop_enabled: bool,
    bold_fonts: synthetic_bold::FontRegistry,
    #[cfg(debug_assertions)]
    timing_enabled: bool,
    // Vim-style navigation: `gg` is a timed two-key sequence; Shift+g jumps to the end.
    g_sequence_started: Option<Instant>,
    shift_pressed: bool,
}

impl PageBitmap {
    fn set_inverted(&mut self, inverted: bool) {
        if self.inverted != inverted {
            for pixel in &mut self.pixels {
                *pixel ^= RGB_INVERT_MASK;
            }
            self.inverted = inverted;
        }
    }
}

impl TextRenderer {
    fn new() -> Self {
        const FONT_CANDIDATES: &[&str] = &[
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/TTF/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
            "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
            "/usr/share/fonts/TTF/NotoSansMono-Regular.ttf",
            "/usr/share/fonts/opentype/nerd-fonts/JetBrainsMonoNerdFont-Regular.ttf",
        ];

        let mut candidates = Vec::with_capacity(FONT_CANDIDATES.len() + 1);
        if let Some(path) = std::env::var_os("MINIPDF_FONT") {
            candidates.push(PathBuf::from(path));
        }
        candidates.extend(FONT_CANDIDATES.iter().map(|path| PathBuf::from(*path)));

        let mut loaded_font = None;
        for path in candidates {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            match RasterFont::from_bytes(bytes, FontSettings::default()) {
                Ok(font) => {
                    loaded_font = Some(font);
                    break;
                }
                Err(_error) => app_log!(
                    "minipdf: could not load UI font {}: {_error:?}",
                    path.display()
                ),
            }
        }

        if let Some(font) = loaded_font {
            // A 13 px monospace face is crisp at ordinary Wayland scale factors
            // and fits comfortably inside the 21 px outline rows.
            let font_size = 13.0;
            let line = font.horizontal_line_metrics(font_size);
            let ascent = line.map(|metrics| metrics.ascent).unwrap_or(11.0);
            let line_height = line
                .map(|metrics| metrics.new_line_size)
                .unwrap_or(15.0);
            let advance = font.rasterize('M', font_size).0.advance_width.max(1.0);
            Self {
                font: Some(font),
                glyphs: HashMap::new(),
                font_size,
                ascent,
                line_height,
                advance,
            }
        } else {
            app_log!(
                "minipdf: no system monospace font found; using the built-in 8x8 fallback (set MINIPDF_FONT to a .ttf file to choose a font)"
            );
            Self {
                font: None,
                glyphs: HashMap::new(),
                // Double-size fallback glyphs fill the outline rows and make
                // hint characters substantially easier to distinguish.
                font_size: 16.0,
                ascent: 16.0,
                line_height: 16.0,
                advance: 18.0,
            }
        }
    }

    fn text_width(&self, text: &str) -> i32 {
        (text.chars().count() as f32 * self.advance).ceil() as i32
    }

    fn ensure_glyph(&mut self, character: char) {
        if self.glyphs.contains_key(&character) {
            return;
        }
        if let Some(font) = &self.font {
            let (metrics, bitmap) = font.rasterize(character, self.font_size);
            self.glyphs.insert(
                character,
                CachedGlyph {
                    xmin: metrics.xmin,
                    ymin: metrics.ymin,
                    width: metrics.width,
                    height: metrics.height,
                    advance: metrics.advance_width,
                    bitmap,
                },
            );
        }
    }
}

impl App {
    fn new(
        document: Document,
        pdf_path: PathBuf,
        page_count: usize,
        context: Context<OwnedDisplayHandle>,
        outline: OutlineData,
        startup: StartupOptions,
    ) -> Self {
        let mut bold_fonts = synthetic_bold::FontRegistry::default();
        bold_fonts.set_enabled(startup.bold_text);

        Self {
            document,
            pdf_path,
            page_count,
            page_index: startup.page_index.min(page_count.saturating_sub(1)),
            outline,
            page_links: vec![None; page_count],
            search: None,
            text_renderer: TextRenderer::new(),
            mode: UiMode::Normal,
            context,
            window: None,
            surface: None,
            surface_size: None,
            cached_page: None,
            cached_companion: None,
            book_pair_checked: None,
            book_view: startup.book_view,
            pending_damage: PendingDamage::Full,
            damage_history: Vec::with_capacity(8),
            damage_rects: Vec::with_capacity(128),
            crop_bounds_cache: vec![None; page_count],
            invert_colors: startup.invert_colors,
            bold_text: startup.bold_text,
            crop_enabled: startup.crop_enabled,
            bold_fonts,
            #[cfg(debug_assertions)]
            timing_enabled: std::env::var_os("MINIPDF_TIMING").is_some(),
            g_sequence_started: None,
            shift_pressed: false,
        }
    }

    fn request_redraw(&mut self) {
        self.pending_damage = PendingDamage::Full;
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn request_outline_body_redraw(&mut self) {
        self.pending_damage = merge_damage(self.pending_damage, PendingDamage::OutlineBody);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn request_outline_rows_redraw(&mut self, first: usize, second: Option<usize>) {
        let requested = outline_rows_damage(first, second);
        self.pending_damage = merge_damage(self.pending_damage, requested);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn request_outline_hint_redraw(&mut self) {
        let requested = match &self.mode {
            UiMode::Hints(hints) => {
                let mut rows = [0usize; 128];
                let mut len = 0usize;
                let mut overflow = false;
                for target in &hints.targets {
                    let HintAnchor::OutlineRow(row) = target.anchor else {
                        continue;
                    };
                    if rows[..len].contains(&row) {
                        continue;
                    }
                    if len == rows.len() {
                        overflow = true;
                        break;
                    }
                    rows[len] = row;
                    len += 1;
                }
                if len == 0 || overflow {
                    PendingDamage::OutlineBody
                } else {
                    PendingDamage::OutlineRows { rows, len: len as u8 }
                }
            }
            _ => PendingDamage::OutlineBody,
        };
        self.pending_damage = merge_damage(self.pending_damage, requested);
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn request_mode_redraw(&mut self) {
        match &self.mode {
            UiMode::Outline(_) => self.request_outline_body_redraw(),
            UiMode::Hints(HintState { origin: HintOrigin::Outline(_), .. }) => {
                self.request_outline_hint_redraw()
            }
            _ => self.request_redraw(),
        }
    }

    fn change_page(&mut self, next: usize) {
        let next = next.min(self.page_count.saturating_sub(1));
        if next != self.page_index {
            // If a search result, link or outline destination points to the
            // other page of the already-rendered spread, swap the two caches
            // instead of rerendering both pages.
            let can_reuse_spread = self.book_view
                && self.cached_page.as_ref().map(|page| page.page) == Some(self.page_index)
                && self.cached_companion.as_ref().map_or(false, |page| {
                    page.page == next
                        && (page.scale - page.single_page_scale).abs()
                            <= page.single_page_scale.abs().max(1.0) * 0.0001
                });
            self.page_index = next;
            if can_reuse_spread {
                std::mem::swap(&mut self.cached_page, &mut self.cached_companion);
                self.book_pair_checked = None;
            } else {
                self.cached_page = None;
                self.cached_companion = None;
                self.book_pair_checked = None;
            }
            self.request_redraw();
        }
    }

    fn page_crop_bounds(
        &mut self,
        page_index: usize,
        page: &Page,
        page_bounds: Rect,
    ) -> Result<Option<Rect>, Box<dyn Error>> {
        if !self.crop_enabled {
            return Ok(None);
        }
        if let Some(bounds) = self.crop_bounds_cache[page_index] {
            return Ok(Some(bounds));
        }

        let bounds = match detect_content_bounds(page, page_bounds) {
            Ok(bounds) => bounds,
            Err(_error) => {
                app_log!(
                    "minipdf: crop analysis failed on page {}; keeping full page: {_error}",
                    page_index + 1
                );
                page_bounds
            }
        };
        self.crop_bounds_cache[page_index] = Some(bounds);
        Ok(Some(bounds))
    }

    fn effective_page_geometry(
        &mut self,
        page_index: usize,
    ) -> Result<(Rect, bool), Box<dyn Error>> {
        let page = self.document.load_page(page_index as i32)?;
        let page_bounds = page.bounds()?;
        let crop_bounds = self.page_crop_bounds(page_index, &page, page_bounds)?;
        let crop_applied = crop_bounds.map_or(false, |crop| {
            (crop.x0 - page_bounds.x0).abs() > 0.01
                || (crop.y0 - page_bounds.y0).abs() > 0.01
                || (crop.x1 - page_bounds.x1).abs() > 0.01
                || (crop.y1 - page_bounds.y1).abs() > 0.01
        });
        let render_bounds = if crop_applied {
            crop_bounds.unwrap_or(page_bounds)
        } else {
            page_bounds
        };
        // Font preparation is deferred until we know the companion will actually
        // be rendered. A spread that cannot fit should not scan its fonts.
        Ok((render_bounds, crop_applied))
    }

    fn render_page_bitmap(
        &mut self,
        page_index: usize,
        viewport_width: u32,
        viewport_height: u32,
        scale_override: Option<f32>,
    ) -> Result<PageBitmap, Box<dyn Error>> {
        #[cfg(debug_assertions)]
        let render_started = self.timing_enabled.then(Instant::now);
        let page = self.document.load_page(page_index as i32)?;
        let page_bounds = page.bounds()?;

        #[cfg(debug_assertions)]
        let font_scan_started = self.timing_enabled.then(Instant::now);
        if self.bold_text {
            self.bold_fonts.prepare_page(page_index, &page)?;
        }
        #[cfg(debug_assertions)]
        let font_scan_ms = font_scan_started
            .map(|started| started.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);

        #[cfg(debug_assertions)]
        let crop_started = self.timing_enabled.then(Instant::now);
        #[cfg(debug_assertions)]
        let crop_was_cached = self.crop_bounds_cache[page_index].is_some();
        let crop_bounds = self.page_crop_bounds(page_index, &page, page_bounds)?;
        #[cfg(debug_assertions)]
        let crop_analysis_ms = if self.crop_enabled && !crop_was_cached {
            crop_started
                .map(|started| started.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(0.0)
        } else {
            0.0
        };

        #[cfg(debug_assertions)]
        let raster_started = self.timing_enabled.then(Instant::now);
        let mut rendered = render_page(
            &page,
            page_bounds,
            page_index,
            viewport_width,
            viewport_height,
            crop_bounds,
            self.crop_enabled,
            self.bold_text,
            scale_override,
        )?;
        rendered.set_inverted(self.invert_colors);

        #[cfg(debug_assertions)]
        if let Some(started) = render_started {
            let raster_ms = raster_started
                .map(|raster| raster.elapsed().as_secs_f64() * 1000.0)
                .unwrap_or(0.0);
            app_log!(
                "minipdf: page {} (bold={}, crop={}, scale_override={}) font_scan={:.1}ms crop_analysis={:.1}ms raster+convert={:.1}ms total={:.1}ms",
                page_index + 1,
                self.bold_text,
                self.crop_enabled,
                scale_override.is_some(),
                font_scan_ms,
                crop_analysis_ms,
                raster_ms,
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        Ok(rendered)
    }

    fn draw(&mut self) -> Result<(), Box<dyn Error>> {
        let window = self
            .window
            .as_ref()
            .ok_or("window has not been created")?
            .clone();
        let size = window.inner_size();

        let outline_only = matches!(
            &self.mode,
            UiMode::Outline(_)
                | UiMode::Hints(HintState {
                    origin: HintOrigin::Outline(_),
                    ..
                })
        );

        // A minimized Wayland surface can temporarily have a zero-sized extent.
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }

        // Render the current page at its normal single-page fit scale. Book view
        // may add a companion, but it never reduces this page's scale to force a
        // spread into a window that is too narrow.
        let current_cache_valid = self.cached_page.as_ref().map_or(false, |cached| {
            cached.page == self.page_index
                && cached.viewport_width == size.width
                && cached.viewport_height == size.height
                && cached.bold_text == self.bold_text
                && cached.crop_enabled == self.crop_enabled
        });
        if !current_cache_valid {
            self.cached_page = Some(self.render_page_bitmap(
                self.page_index,
                size.width,
                size.height,
                None,
            )?);
            self.cached_companion = None;
            self.book_pair_checked = None;
        }

        if !outline_only && self.book_view {
            let companion_index = book_companion_page_index(self.page_index, self.page_count);
            if let Some(companion_index) = companion_index {
                let companion_cache_valid = self.cached_companion.as_ref().map_or(false, |cached| {
                    cached.page == companion_index
                        && cached.viewport_width == size.width
                        && cached.viewport_height == size.height
                        && cached.bold_text == self.bold_text
                        && cached.crop_enabled == self.crop_enabled
                });
                let pair_check_key = (
                    self.page_index,
                    size.width,
                    size.height,
                    self.bold_text,
                    self.crop_enabled,
                );
                let pair_already_checked = self.book_pair_checked == Some(pair_check_key);

                if !companion_cache_valid && !pair_already_checked {
                    self.cached_companion = None;
                    self.book_pair_checked = Some(pair_check_key);
                    let (current_width, current_height) = {
                        let current = self.cached_page.as_ref().ok_or("current page cache is missing")?;
                        (current.width, current.height)
                    };
                    match self.effective_page_geometry(companion_index) {
                        Ok((companion_bounds, crop_applied)) => {
                            // Each page gets the same maximum size it would have
                            // in single-page mode. Their scales may differ when
                            // the effective (possibly cropped) aspect ratios differ.
                            if let Some((companion_scale, companion_width, companion_height)) =
                                fitted_page_bitmap_dimensions(
                                    companion_bounds,
                                    crop_applied,
                                    size.width,
                                    size.height,
                                )
                            {
                                if spread_dimensions_fit(
                                    current_width,
                                    current_height,
                                    companion_width,
                                    companion_height,
                                    size.width,
                                    size.height,
                                ) {
                                    match self.render_page_bitmap(
                                        companion_index,
                                        size.width,
                                        size.height,
                                        Some(companion_scale),
                                    ) {
                                        Ok(companion) => {
                                            let current = self.cached_page.as_ref()
                                                .ok_or("current page cache is missing")?;
                                            // Keep the post-raster check as a guard against
                                            // any discrepancy between projected and actual
                                            // pixmap dimensions after MuPDF rounding.
                                            if spread_bitmaps_fit(current, &companion, size.width, size.height) {
                                                self.cached_companion = Some(companion);
                                            }
                                        }
                                        Err(_error) => app_log!(
                                            "minipdf: could not render the adjacent page for Book View; showing one page: {_error}"
                                        ),
                                    }
                                }
                            }
                        }
                        Err(_error) => app_log!(
                            "minipdf: could not inspect the adjacent page for Book View; showing one page: {_error}"
                        ),
                    }
                }
            } else {
                self.cached_companion = None;
                self.book_pair_checked = None;
            }
        } else if !self.book_view {
            self.cached_companion = None;
        }

        if !outline_only && self.cached_page.is_none() {
            return Err("page render is missing".into());
        }

        let surface = self.surface.as_mut().ok_or("surface has not been created")?;
        if self.surface_size != Some((size.width, size.height)) {
            surface.resize(
                NonZeroU32::new(size.width).ok_or("invalid surface width")?,
                NonZeroU32::new(size.height).ok_or("invalid surface height")?,
            )?;
            self.surface_size = Some((size.width, size.height));
            self.damage_history.clear();
            self.pending_damage = PendingDamage::Full;
        }

        let mut buffer = surface.buffer_mut()?;
        let buffer_width = buffer.width().get() as usize;
        let buffer_height = buffer.height().get() as usize;
        let buffer_age = buffer.age();

        let mut requested = std::mem::replace(&mut self.pending_damage, PendingDamage::None);
        if !outline_only || requested == PendingDamage::None {
            requested = PendingDamage::Full;
        }

        // Reconstruct stale buffers. age=1 means the buffer contains the last
        // presented frame; age=2 means it is missing the previous frame's
        // damage as well as this frame's change. If its history is unknown,
        // conservatively repaint the whole surface.
        let mut effective = requested;
        if buffer_age == 0 {
            effective = PendingDamage::Full;
        } else if buffer_age > 1 {
            let frames_missing = buffer_age as usize - 1;
            if frames_missing > self.damage_history.len() {
                effective = PendingDamage::Full;
            } else {
                for previous in self.damage_history.iter().take(frames_missing) {
                    effective = merge_damage(effective, *previous);
                }
            }
        }

        let cached = self.cached_page.as_ref();
        let companion = self.cached_companion.as_ref();
        let search = self.search.as_ref();
        let outline = &self.outline;
        let mode = &self.mode;
        let text_renderer = &mut self.text_renderer;
        self.damage_rects.clear();
        let damage_rects = &mut self.damage_rects;

        if !outline_only || effective == PendingDamage::Full {
            let background = if outline_only { OUTLINE_BACKGROUND } else { BACKGROUND };
            buffer[..].fill(background);
            // Outline mode is a standalone opaque view. The cached PDF page is
            // deliberately not copied underneath it. Page-hint mode still uses
            // the normal PDF bitmap because `outline_only` is false there.
            if !outline_only {
                if let Some(cached) = cached {
                    let (offset_x, offset_y) = page_offset_for(
                        cached, cached, companion, buffer_width, buffer_height,
                    );
                    blit_page_at(
                        &mut buffer[..], buffer_width, buffer_height, cached, offset_x, offset_y,
                    );
                    if let Some(search) = search {
                        draw_search_highlights(
                            &mut buffer[..], buffer_width, buffer_height,
                            cached, search, offset_x, offset_y,
                        );
                    }
                }
                if let (Some(cached), Some(companion)) = (cached, companion) {
                    let (offset_x, offset_y) = page_offset_for(
                        companion, cached, Some(companion), buffer_width, buffer_height,
                    );
                    blit_page_at(
                        &mut buffer[..], buffer_width, buffer_height,
                        companion, offset_x, offset_y,
                    );
                    if let Some(search) = search {
                        draw_search_highlights(
                            &mut buffer[..], buffer_width, buffer_height,
                            companion, search, offset_x, offset_y,
                        );
                    }
                }
            }

            match mode {
                UiMode::Normal => {}
                UiMode::SearchPrompt(prompt) => draw_search_prompt_overlay(
                    &mut buffer[..], buffer_width, buffer_height, &prompt.query, text_renderer,
                ),
                UiMode::Outline(state) => draw_outline_overlay(
                    &mut buffer[..],
                    buffer_width,
                    buffer_height,
                    outline,
                    state,
                    None,
                    text_renderer,
                ),
                UiMode::Hints(hints) => match &hints.origin {
                    HintOrigin::Page => {
                        if let Some(cached) = cached {
                            let (offset_x, offset_y) = page_offset_for(
                                cached, cached, companion, buffer_width, buffer_height,
                            );
                            draw_page_hint_overlay(
                                &mut buffer[..],
                                buffer_width,
                                buffer_height,
                                cached,
                                companion,
                                offset_x,
                                offset_y,
                                &hints.targets,
                                &hints.typed,
                                text_renderer,
                            );
                        }
                    }
                    HintOrigin::Outline(state) => draw_outline_overlay(
                        &mut buffer[..],
                        buffer_width,
                        buffer_height,
                        outline,
                        state,
                        Some(hints),
                        text_renderer,
                    ),
                },
            }
            if !outline_only && matches!(mode, UiMode::Normal) {
                if let Some(search) = search {
                    if let Some(message) = search.message.as_deref() {
                        draw_search_message_overlay(
                            &mut buffer[..], buffer_width, buffer_height, message, text_renderer,
                        );
                    }
                }
            }
            damage_rects.push(full_damage_rect(buffer_width, buffer_height)?);
        } else {
            let outline_state_and_hints = match mode {
                UiMode::Outline(state) => Some((state, None)),
                UiMode::Hints(hints) => match &hints.origin {
                    HintOrigin::Outline(state) => Some((state, Some(hints))),
                    HintOrigin::Page => None,
                },
                UiMode::Normal | UiMode::SearchPrompt(_) => None,
            };

            let Some((state, hints)) = outline_state_and_hints else {
                // A partial outline request can never safely be applied to a
                // non-outline frame. Fall back to a complete frame if modes
                // changed between the input event and this redraw.
                buffer[..].fill(if outline_only { OUTLINE_BACKGROUND } else { BACKGROUND });
                if !outline_only {
                    if let Some(cached) = cached {
                        let (offset_x, offset_y) = page_offset_for(
                            cached, cached, companion, buffer_width, buffer_height,
                        );
                        blit_page_at(
                            &mut buffer[..], buffer_width, buffer_height,
                            cached, offset_x, offset_y,
                        );
                        if let Some(companion) = companion {
                            let (other_x, other_y) = page_offset_for(
                                companion, cached, Some(companion), buffer_width, buffer_height,
                            );
                            blit_page_at(
                                &mut buffer[..], buffer_width, buffer_height,
                                companion, other_x, other_y,
                            );
                        }
                    }
                }
                if let UiMode::Hints(hints) = mode {
                    if matches!(&hints.origin, HintOrigin::Page) {
                        if let Some(cached) = cached {
                            let (offset_x, offset_y) = page_offset_for(
                                cached, cached, companion, buffer_width, buffer_height,
                            );
                            draw_page_hint_overlay(
                                &mut buffer[..], buffer_width, buffer_height,
                                cached, companion, offset_x, offset_y,
                                &hints.targets, &hints.typed, text_renderer,
                            );
                        }
                    }
                }
                damage_rects.push(full_damage_rect(buffer_width, buffer_height)?);
                window.pre_present_notify();
                buffer.present_with_damage(&damage_rects[..])?;
                self.damage_history.insert(0, requested);
                self.damage_history.truncate(8);
                return Ok(());
            };

            match effective {
                PendingDamage::OutlineBody => {
                    let body = outline_body_rect(buffer_width, buffer_height)?;
                    restore_base_rect(
                        &mut buffer[..], buffer_width, buffer_height,
                        body, OUTLINE_BACKGROUND,
                    );
                    draw_outline_body(
                        &mut buffer[..], buffer_width, buffer_height,
                        outline, state, hints, text_renderer,
                    );
                    damage_rects.push(body);
                }
                PendingDamage::OutlineRows { rows, len } => {
                    for &row_index in rows[..len as usize].iter() {
                        let Some(row_rect) = outline_row_rect(
                            buffer_width, buffer_height, state, row_index,
                        )? else {
                            continue;
                        };
                        restore_base_rect(
                            &mut buffer[..], buffer_width, buffer_height,
                            row_rect, OUTLINE_BACKGROUND,
                        );
                        draw_outline_row(
                            &mut buffer[..], buffer_width, buffer_height,
                            outline, state, hints, row_index, text_renderer,
                        );
                        damage_rects.push(row_rect);
                    }
                    if damage_rects.is_empty() {
                        // Invalid row indices can only arise if the tree was
                        // changed while a redraw was pending. Repaint safely.
                        let body = outline_body_rect(buffer_width, buffer_height)?;
                        restore_base_rect(
                            &mut buffer[..], buffer_width, buffer_height,
                            body, OUTLINE_BACKGROUND,
                        );
                        draw_outline_body(
                            &mut buffer[..], buffer_width, buffer_height,
                            outline, state, hints, text_renderer,
                        );
                        damage_rects.push(body);
                    }
                }
                PendingDamage::Full | PendingDamage::None => unreachable!("handled above"),
            }
        }

        window.pre_present_notify();
        buffer.present_with_damage(&damage_rects[..])?;

        // Store the logical changes, not the larger replay region required by
        // this particular buffer age. The next buffer's age is relative to the
        // frame just presented, regardless of how much stale memory we repaired.
        self.damage_history.insert(0, requested);
        self.damage_history.truncate(8);
        Ok(())
    }

    fn load_page_hints(&mut self, open_new_instance: bool) {
        let mut page_indices = vec![self.page_index];
        if let Some(companion) = self.cached_companion.as_ref() {
            page_indices.push(companion.page);
        }
        page_indices.sort_unstable();
        page_indices.dedup();

        let mut all_links: Vec<(usize, PageLink)> = Vec::new();
        for page_index in page_indices {
            if self.page_links[page_index].is_none() {
                let loaded = (|| -> Result<Vec<PageLink>, Box<dyn Error>> {
                    let page = self.document.load_page(page_index as i32)?;
                    let mut links = Vec::new();
                    for link in page.links()? {
                        if let Some(destination) = link.dest {
                            links.push(PageLink {
                                bounds: link.bounds,
                                destination,
                            });
                        }
                    }
                    Ok(links)
                })();

                match loaded {
                    Ok(links) => self.page_links[page_index] = Some(links),
                    Err(_error) => {
                        app_log!("minipdf: could not read page links: {_error}");
                        return;
                    }
                }
            }

            if let Some(links) = self.page_links[page_index].as_ref() {
                all_links.extend(links.iter().copied().map(|link| (page_index, link)));
            }
        }

        let count = all_links.len();
        let targets = all_links
            .into_iter()
            .enumerate()
            .map(|(index, (page_index, link))| HintTarget {
                label: hint_label(index, count),
                destination: link.destination,
                anchor: HintAnchor::PageRect {
                    page_index,
                    bounds: link.bounds,
                },
            })
            .collect::<Vec<_>>();

        // Shift+F also offers a no-label action: pressing Space opens another
        // instance at this same page. Enter hint mode even on pages without
        // links so that action remains available everywhere in the document.
        if targets.is_empty() && !open_new_instance {
            app_log!("minipdf: no internal links on this page");
            return;
        }

        self.g_sequence_started = None;
        self.mode = UiMode::Hints(HintState {
            open_new_instance,
            origin: HintOrigin::Page,
            typed: String::new(),
            targets,
        });
        self.request_redraw();
    }

    fn load_outline_hints(&mut self, state: OutlineState, open_new_instance: bool) {
        let visible_end = (state.scroll_offset + outline_rows_on_screen(self.window_height()))
            .min(state.visible.len());
        let targets = state.visible[state.scroll_offset..visible_end]
            .iter()
            .enumerate()
            .filter_map(|(offset, row)| {
                self.outline.nodes[row.node_id]
                    .destination
                    .map(|destination| (state.scroll_offset + offset, destination))
            })
            .collect::<Vec<_>>();

        let count = targets.len();
        let targets = targets
            .into_iter()
            .enumerate()
            .map(|(index, (row_index, destination))| HintTarget {
                label: hint_label(index, count),
                destination,
                anchor: HintAnchor::OutlineRow(row_index),
            })
            .collect::<Vec<_>>();

        if targets.is_empty() {
            app_log!("minipdf: no navigable entries in the visible outline");
            self.mode = UiMode::Outline(state);
            self.request_outline_body_redraw();
            return;
        }

        self.g_sequence_started = None;
        self.mode = UiMode::Hints(HintState {
            open_new_instance,
            origin: HintOrigin::Outline(state),
            typed: String::new(),
            targets,
        });
        self.request_outline_hint_redraw();
    }

    fn handle_hint_key(&mut self, key: KeyCode) {
        if key == KeyCode::Escape {
            self.cancel_hints();
            return;
        }

        // In regular page-link mode, Shift+F followed by Space opens a second
        // viewer at this same page without requiring a link label. Only accept
        // the shortcut before the user has started entering a label.
        let open_current_page = key == KeyCode::Space
            && matches!(
                &self.mode,
                UiMode::Hints(HintState {
                    open_new_instance: true,
                    origin: HintOrigin::Page,
                    typed,
                    ..
                }) if typed.is_empty()
            );
        if open_current_page {
            let hint_state = match std::mem::replace(&mut self.mode, UiMode::Normal) {
                UiMode::Hints(hints) => hints,
                other => {
                    self.mode = other;
                    return;
                }
            };
            if let Err(_error) = self.spawn_at_page(self.page_index) {
                app_log!("minipdf: could not open a new instance here: {_error}");
            }
            self.mode = mode_from_hint_origin(hint_state.origin);
            self.request_mode_redraw();
            return;
        }

        let mut matched_target = None;
        let mut changed = false;
        if let UiMode::Hints(hints) = &mut self.mode {
            if key == KeyCode::Backspace {
                if !hints.typed.is_empty() {
                    hints.typed.pop();
                    changed = true;
                }
            } else if let Some(letter) = keycode_letter(key) {
                let candidate = format!("{}{}", hints.typed, letter);
                if hints.targets.iter().any(|target| target.label.starts_with(&candidate)) {
                    hints.typed = candidate;
                    changed = true;
                    matched_target = hints
                        .targets
                        .iter()
                        .find(|target| target.label == hints.typed)
                        .cloned();
                }
            }
        }

        if let Some(target) = matched_target {
            let hint_state = match std::mem::replace(&mut self.mode, UiMode::Normal) {
                UiMode::Hints(hints) => hints,
                other => {
                    self.mode = other;
                    return;
                }
            };

            if hint_state.open_new_instance {
                match self.spawn_at_destination(target.destination) {
                    Ok(()) => self.mode = mode_from_hint_origin(hint_state.origin),
                    Err(_error) => {
                        app_log!("minipdf: could not open a new instance: {_error}");
                        self.mode = mode_from_hint_origin(hint_state.origin);
                    }
                }
                self.request_mode_redraw();
            } else {
                self.mode = UiMode::Normal;
                self.change_page(target.destination.loc.page_number as usize);
                self.request_redraw();
            }
        } else if changed {
            self.request_mode_redraw();
        }
    }

    fn cancel_hints(&mut self) {
        let old_mode = std::mem::replace(&mut self.mode, UiMode::Normal);
        if let UiMode::Hints(hints) = old_mode {
            self.mode = mode_from_hint_origin(hints.origin);
        } else {
            self.mode = old_mode;
        }
        self.request_mode_redraw();
    }

    fn spawn_at_destination(&self, destination: LinkDestination) -> Result<(), Box<dyn Error>> {
        // The current viewer fits the entire page and has no independent zoom
        // or scroll position yet, so use the resolved destination's page.
        // DestinationKind remains available for future view-position support.
        self.spawn_at_page(destination.loc.page_number as usize)
    }

    fn spawn_at_page(&self, page_index: usize) -> Result<(), Box<dyn Error>> {
        let executable = std::env::current_exe()?;
        let mut command = Command::new(executable);
        command
            .arg(&self.pdf_path)
            .arg("--page")
            // CLI page numbers are one-based.
            .arg((page_index.min(self.page_count.saturating_sub(1)) + 1).to_string());

        if self.invert_colors {
            command.arg("--invert");
        }
        if self.bold_text {
            command.arg("--bold");
        }
        if self.crop_enabled {
            command.arg("--crop");
        }
        if self.book_view {
            command.arg("--book-view");
        }

        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }

    fn handle_outline_key(&mut self, key: KeyCode, event_loop: &ActiveEventLoop) {
        let mut state = match std::mem::replace(&mut self.mode, UiMode::Normal) {
            UiMode::Outline(state) => state,
            other => {
                self.mode = other;
                return;
            }
        };

        let old_selected = state.selected;
        let old_scroll = state.scroll_offset;
        let mut tree_changed = false;

        if key == KeyCode::KeyG {
            if self.shift_pressed {
                self.g_sequence_started = None;
                if !state.visible.is_empty() {
                    state.selected = state.visible.len() - 1;
                }
            } else {
                let is_second_g = self
                    .g_sequence_started
                    .take()
                    .map(|started| started.elapsed() <= Duration::from_secs(1))
                    .unwrap_or(false);
                if is_second_g {
                    state.selected = 0;
                } else {
                    self.g_sequence_started = Some(Instant::now());
                    self.mode = UiMode::Outline(state);
                    return;
                }
            }
        } else {
            let is_modifier = matches!(
                key,
                KeyCode::ShiftLeft
                    | KeyCode::ShiftRight
                    | KeyCode::ControlLeft
                    | KeyCode::ControlRight
                    | KeyCode::AltLeft
                    | KeyCode::AltRight
                    | KeyCode::SuperLeft
                    | KeyCode::SuperRight
            );
            if !is_modifier {
                self.g_sequence_started = None;
            }

            match key {
                KeyCode::Escape | KeyCode::KeyO => {
                    self.mode = UiMode::Normal;
                    self.request_redraw();
                    return;
                }
                KeyCode::KeyQ => {
                    event_loop.exit();
                    return;
                }
                KeyCode::KeyJ => {
                    if !state.visible.is_empty() {
                        state.selected = (state.selected + 1).min(state.visible.len() - 1);
                    }
                }
                KeyCode::KeyK => state.selected = state.selected.saturating_sub(1),
                KeyCode::KeyL => {
                    if let Some(row) = state.visible.get(state.selected).copied() {
                        let children = &self.outline.nodes[row.node_id].children;
                        if !children.is_empty() {
                            if state.expanded.contains(&row.node_id) {
                                if state
                                    .visible
                                    .get(state.selected + 1)
                                    .map(|child| child.parent_visible == Some(state.selected))
                                    .unwrap_or(false)
                                {
                                    state.selected += 1;
                                }
                            } else {
                                state.expanded.insert(row.node_id);
                                rebuild_outline_rows(&self.outline, &mut state);
                                tree_changed = true;
                            }
                        }
                    }
                }
                KeyCode::KeyH => {
                    if let Some(row) = state.visible.get(state.selected).copied() {
                        let node = &self.outline.nodes[row.node_id];
                        if !node.children.is_empty() && state.expanded.contains(&row.node_id) {
                            // On an expanded section, h collapses it immediately.
                            state.expanded.remove(&row.node_id);
                            rebuild_outline_rows(&self.outline, &mut state);
                            tree_changed = true;
                        } else if let Some(parent_index) = row.parent_visible {
                            // On a child, move to its parent and collapse that
                            // section in the same keystroke (Zathura-style).
                            state.selected = parent_index;
                            if let Some(parent_row) = state.visible.get(parent_index).copied() {
                                if state.expanded.remove(&parent_row.node_id) {
                                    rebuild_outline_rows(&self.outline, &mut state);
                                    tree_changed = true;
                                }
                            }
                        }
                    }
                }
                KeyCode::KeyF => {
                    let open_new_instance = self.shift_pressed;
                    self.load_outline_hints(state, open_new_instance);
                    return;
                }
                KeyCode::Enter => {
                    let destination = state
                        .visible
                        .get(state.selected)
                        .and_then(|row| self.outline.nodes[row.node_id].destination);
                    if let Some(destination) = destination {
                        self.mode = UiMode::Normal;
                        self.change_page(destination.loc.page_number as usize);
                        self.request_redraw();
                        return;
                    }
                }
                _ => {}
            }
        }

        ensure_outline_selection_visible(&mut state, self.window_height());
        let new_selected = state.selected;
        let new_scroll = state.scroll_offset;
        self.mode = UiMode::Outline(state);

        if tree_changed || new_scroll != old_scroll {
            self.request_outline_body_redraw();
        } else if new_selected != old_selected {
            self.request_outline_rows_redraw(old_selected, Some(new_selected));
        }
    }

    fn begin_search_prompt(&mut self) {
        self.g_sequence_started = None;
        self.mode = UiMode::SearchPrompt(SearchPromptState {
            query: String::new(),
        });
        self.request_redraw();
    }

    fn handle_search_prompt_key(
        &mut self,
        key: KeyCode,
        text: Option<&str>,
        event_loop: &ActiveEventLoop,
    ) {
        match key {
            KeyCode::Escape => {
                self.mode = UiMode::Normal;
                self.request_redraw();
            }
            KeyCode::Enter => {
                let query = match &self.mode {
                    UiMode::SearchPrompt(prompt) => prompt.query.clone(),
                    _ => return,
                };
                self.mode = UiMode::Normal;
                if query.is_empty() {
                    self.request_redraw();
                } else {
                    self.start_search(query, event_loop);
                }
            }
            KeyCode::Backspace => {
                let changed = if let UiMode::SearchPrompt(prompt) = &mut self.mode {
                    prompt.query.pop().is_some()
                } else {
                    false
                };
                if changed {
                    self.request_redraw();
                }
            }
            _ => {
                let Some(text) = text else { return };
                if text.chars().any(|character| !character.is_control()) {
                    if let UiMode::SearchPrompt(prompt) = &mut self.mode {
                        for character in text.chars().filter(|character| !character.is_control()) {
                            prompt.query.push(character);
                        }
                    }
                    self.request_redraw();
                }
            }
        }
    }

    fn start_search(&mut self, query: String, event_loop: &ActiveEventLoop) {
        self.search = Some(SearchState::new(query, self.page_index, self.page_count));
        self.mode = UiMode::Normal;
        self.request_redraw();
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + SEARCH_SCAN_INTERVAL,
        ));
    }

    fn move_search(&mut self, delta: i64) {
        let Some(search) = self.search.as_mut() else { return };
        let moved = search.move_by(delta);
        let selected_page = search
            .current_match
            .and_then(|index| search.matches.get(index))
            .map(|hit| hit.page_index);

        if let Some(page) = selected_page {
            if page != self.page_index {
                self.change_page(page);
            } else if moved {
                self.request_redraw();
            }
        }
    }

    fn scan_search_chunk(&mut self, event_loop: &ActiveEventLoop) {
        let search_pending = self.search.as_ref().map(|search| !search.complete).unwrap_or(false);
        if !search_pending || !matches!(&self.mode, UiMode::Normal) {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }

        // Page::search is MuPDF's native text search. Keep it on the existing
        // MuPDF thread/context, but limit each event-loop slice so key and redraw
        // events remain responsive even for large documents.
        let started = Instant::now();
        let mut pages_processed = 0usize;
        let mut redraw_needed = false;
        let mut selection_changed = false;

        while started.elapsed() < SEARCH_SCAN_BUDGET && pages_processed < 8 {
            let (page_index, remaining_hits) = {
                let search = self.search.as_ref().unwrap();
                if search.scanned_pages >= self.page_count {
                    break;
                }
                let page_index = (search.start_page + search.scanned_pages) % self.page_count;
                let remaining = SEARCH_MAX_TOTAL_HITS.saturating_sub(search.matches.len());
                (page_index, remaining)
            };

            if remaining_hits == 0 {
                let search = self.search.as_mut().unwrap();
                search.complete = true;
                search.truncated = true;
                break;
            }

            let hit_limit = remaining_hits.min(SEARCH_MAX_HITS_PER_PAGE as usize) as u32;
            let page_search = {
                let query = &self.search.as_ref().unwrap().query;
                match self.document.load_page(page_index as i32) {
                    Ok(page) => page.search(query, hit_limit),
                    Err(error) => Err(error),
                }
            };

            match page_search {
                Ok(quads) => {
                    let search = self.search.as_mut().unwrap();
                    let first_hit = search.matches.len();
                    for bounds in quads.iter().cloned().map(Rect::from) {
                        search.matches.push(SearchMatch { page_index, bounds });
                    }
                    let after_hits = search.matches.len();
                    let hit_count = after_hits - first_hit;
                    if after_hits > first_hit {
                        search.page_ranges[page_index] = Some((first_hit, after_hits));
                        if page_index == self.page_index {
                            redraw_needed = true;
                        }
                    }

                    search.scanned_pages += 1;
                    if hit_count >= hit_limit as usize
                        || search.matches.len() >= SEARCH_MAX_TOTAL_HITS
                    {
                        search.complete = true;
                        search.truncated = true;
                    } else if search.scanned_pages >= self.page_count {
                        search.complete = true;
                    }
                    let cursor_changed = search.settle_pending_steps();
                    if cursor_changed {
                        selection_changed = true;
                        redraw_needed = true;
                    }
                    if search.complete {
                        if search.matches.is_empty() {
                            search.message = Some(format!("Pattern not found: {}", search.query));
                        } else if search.truncated {
                            search.message = Some(format!(
                                "Search limited to {} matches",
                                search.matches.len()
                            ));
                        }
                        if search.message.is_some() {
                            redraw_needed = true;
                        }
                    }
                }
                Err(error) => {
                    let search = self.search.as_mut().unwrap();
                    search.complete = true;
                    search.message = Some(format!("Search failed: {error}"));
                    selection_changed |= search.settle_pending_steps();
                    redraw_needed = true;
                }
            }

            pages_processed += 1;
            if self.search.as_ref().map(|search| search.complete).unwrap_or(true) {
                break;
            }
        }

        let selected_page = self.search.as_ref().and_then(|search| {
            search.current_match
                .and_then(|index| search.matches.get(index))
                .map(|hit| hit.page_index)
        });
        // Only move the viewer when the selected result itself changes. Once
        // the first match is selected, background scanning must not yank the
        // user back if they manually browse to another page.
        if selection_changed {
            if let Some(page) = selected_page {
                if page != self.page_index {
                    self.change_page(page);
                } else if redraw_needed {
                    self.request_redraw();
                }
            } else if redraw_needed {
                self.request_redraw();
            }
        } else if redraw_needed {
            self.request_redraw();
        }

        let still_pending = self.search.as_ref().map(|search| !search.complete).unwrap_or(false);
        if still_pending && matches!(&self.mode, UiMode::Normal) {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + SEARCH_SCAN_INTERVAL,
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn handle_normal_key(&mut self, key: KeyCode, event_loop: &ActiveEventLoop) {
        if key == KeyCode::KeyG {
            if self.shift_pressed {
                self.g_sequence_started = None;
                self.change_page(self.page_count.saturating_sub(1));
            } else {
                let is_second_g = self
                    .g_sequence_started
                    .take()
                    .map(|started| started.elapsed() <= Duration::from_secs(1))
                    .unwrap_or(false);
                if is_second_g {
                    self.change_page(0);
                } else {
                    self.g_sequence_started = Some(Instant::now());
                }
            }
            return;
        }

        let is_modifier = matches!(
            key,
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        );
        if !is_modifier {
            self.g_sequence_started = None;
        }

        match key {
            KeyCode::Slash => self.begin_search_prompt(),
            KeyCode::KeyN => self.move_search(if self.shift_pressed { -1 } else { 1 }),
            KeyCode::KeyJ => {
                let next = if self.book_view && self.cached_companion.is_some() {
                    next_spread_page(self.page_index, self.page_count)
                } else {
                    (self.page_index + 1).min(self.page_count - 1)
                };
                self.change_page(next);
            }
            KeyCode::KeyK => {
                let previous = if self.book_view && self.cached_companion.is_some() {
                    previous_spread_page(self.page_index)
                } else {
                    self.page_index.saturating_sub(1)
                };
                self.change_page(previous);
            }
            KeyCode::KeyI => {
                self.invert_colors = !self.invert_colors;
                if let Some(cached) = self.cached_page.as_mut() {
                    cached.set_inverted(self.invert_colors);
                }
                if let Some(cached) = self.cached_companion.as_mut() {
                    cached.set_inverted(self.invert_colors);
                }
                self.request_redraw();
            }
            KeyCode::KeyB => {
                self.bold_text = !self.bold_text;
                self.bold_fonts.set_enabled(self.bold_text);
                self.cached_page = None;
                self.cached_companion = None;
                self.book_pair_checked = None;
                self.request_redraw();
            }
            KeyCode::KeyC => {
                self.crop_enabled = !self.crop_enabled;
                self.cached_page = None;
                self.cached_companion = None;
                self.book_pair_checked = None;
                self.request_redraw();
            }
            KeyCode::KeyW => {
                self.book_view = !self.book_view;
                self.cached_companion = None;
                self.book_pair_checked = None;
                self.request_redraw();
            }
            KeyCode::KeyO => {
                if self.outline.roots.is_empty() {
                    app_log!("minipdf: this PDF has no document outline");
                } else {
                    let state = OutlineState::at_page(
                        &self.outline,
                        self.page_index,
                        self.window_height(),
                    );
                    self.mode = UiMode::Outline(state);
                    self.request_redraw();
                }
            }
            KeyCode::KeyF => {
                let open_new_instance = self.shift_pressed;
                self.load_page_hints(open_new_instance);
            }
            KeyCode::KeyQ => event_loop.exit(),
            // Once a search has been submitted, Escape clears its highlights,
            // result navigation and status message without closing the document.
            KeyCode::Escape => {
                if self.search.take().is_some() {
                    event_loop.set_control_flow(ControlFlow::Wait);
                    self.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn window_height(&self) -> usize {
        self.window
            .as_ref()
            .map(|window| window.inner_size().height as usize)
            .unwrap_or(800)
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("minipdf")
            .with_decorations(false)
            .with_resizable(true)
            .with_inner_size(LogicalSize::new(1000.0, 800.0));

        let window = match event_loop.create_window(attributes) {
            Ok(window) => Rc::new(window),
            Err(_error) => {
                app_log!("could not create window: {_error}");
                event_loop.exit();
                return;
            }
        };

        let surface = match Surface::new(&self.context, window.clone()) {
            Ok(surface) => surface,
            Err(_error) => {
                app_log!("could not create Wayland surface: {_error}");
                event_loop.exit();
                return;
            }
        };

        self.surface = Some(surface);
        self.window = Some(window.clone());
        window.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.window.as_ref().map(|w| w.id()) != Some(window_id) {
            return;
        }

        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.surface_size = None;
                self.cached_page = None;
                self.cached_companion = None;
                self.book_pair_checked = None;
                let height = self.window_height();
                match &mut self.mode {
                    UiMode::Outline(state) => ensure_outline_selection_visible(state, height),
                    UiMode::Hints(hints) => {
                        if let HintOrigin::Outline(state) = &mut hints.origin {
                            ensure_outline_selection_visible(state, height);
                        }
                    }
                    UiMode::Normal | UiMode::SearchPrompt(_) => {}
                }
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                if let Err(_error) = self.draw() {
                    app_log!("render/present error: {_error}");
                    event_loop.exit();
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.shift_pressed = modifiers.state().contains(ModifiersState::SHIFT);
            }
            WindowEvent::Focused(false) => {
                // Do not carry a half-entered command or hint sequence across focus changes.
                self.g_sequence_started = None;
                self.shift_pressed = false;
                if matches!(&self.mode, UiMode::Hints(_)) {
                    self.cancel_hints();
                } else if matches!(&self.mode, UiMode::SearchPrompt(_)) {
                    self.mode = UiMode::Normal;
                    self.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed =>
            {
                if let PhysicalKey::Code(key) = event.physical_key {
                    let repeat_is_useful = (matches!(&self.mode, UiMode::SearchPrompt(_))
                        && !matches!(key, KeyCode::Slash | KeyCode::Enter | KeyCode::Escape))
                        || (matches!(&self.mode, UiMode::Normal) && key == KeyCode::KeyN);
                    if event.repeat && !repeat_is_useful {
                        return;
                    }
                    let text = event.text.as_deref();
                    let mode_kind = match &self.mode {
                        UiMode::Normal => 0,
                        UiMode::Outline(_) => 1,
                        UiMode::Hints(_) => 2,
                        UiMode::SearchPrompt(_) => 3,
                    };
                    match mode_kind {
                        0 => self.handle_normal_key(key, event_loop),
                        1 => self.handle_outline_key(key, event_loop),
                        2 => self.handle_hint_key(key),
                        _ => self.handle_search_prompt_key(key, text, event_loop),
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.scan_search_chunk(event_loop);
    }
}

/// Estimate the printed-content rectangle from a tiny grayscale page render.
/// This is designed for ordinary white-page textbook PDFs, not arbitrary
/// document segmentation: content is simply anything visibly darker than the
/// page background. The analysis bitmap is at most 320 px on its longest side
/// and is dropped as soon as the four page-space bounds have been calculated.
fn detect_content_bounds(page: &Page, page_bounds: Rect) -> Result<Rect, Box<dyn Error>> {
    let page_width = page_bounds.width();
    let page_height = page_bounds.height();
    if page_width <= 0.0 || page_height <= 0.0 {
        return Ok(page_bounds);
    }

    let analysis_scale = (CROP_ANALYSIS_MAX_SIDE / page_width.max(page_height)).min(1.0);
    let analysis_matrix = Matrix::new_scale(analysis_scale, analysis_scale);
    let gray = Colorspace::device_gray();
    // If bold mode is active, the page's fonts have already been marked by
    // FontRegistry::prepare_page, so this native preview uses the same weight.
    let pixmap = page.to_pixmap(&analysis_matrix, &gray, false, true)?;
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let stride = usize::try_from(pixmap.stride())?;
    let samples = pixmap.samples();

    if width < 3 || height < 3 || stride < width || samples.len() < stride * height {
        return Ok(page_bounds);
    }

    // Textbook pages are normally white. Use the brightest of the four corner
    // samples as the local paper/background level, then detect pixels with a
    // meaningful contrast from it. This also tolerates slightly off-white paper.
    let corner_luminance = [
        samples[0],
        samples[width - 1],
        samples[(height - 1) * stride],
        samples[(height - 1) * stride + width - 1],
    ];
    let background = *corner_luminance.iter().max().unwrap_or(&255);
    let ink_threshold = background.saturating_sub(CROP_BACKGROUND_DELTA);

    // Count ink by row and column. Requiring at least two samples suppresses
    // isolated antialiasing noise without dropping ordinary text or equations.
    let mut row_ink = vec![0_u16; height];
    let mut column_ink = vec![0_u16; width];
    for y in 0..height {
        let row_start = y * stride;
        for x in 0..width {
            if samples[row_start + x] < ink_threshold {
                row_ink[y] = row_ink[y].saturating_add(1);
                column_ink[x] = column_ink[x].saturating_add(1);
            }
        }
    }

    let min_row = match row_ink.iter().position(|&count| count >= 2) {
        Some(value) => value,
        None => return Ok(page_bounds),
    };
    let max_row = match row_ink.iter().rposition(|&count| count >= 2) {
        Some(value) => value,
        None => return Ok(page_bounds),
    };
    let min_column = match column_ink.iter().position(|&count| count >= 2) {
        Some(value) => value,
        None => return Ok(page_bounds),
    };
    let max_column = match column_ink.iter().rposition(|&count| count >= 2) {
        Some(value) => value,
        None => return Ok(page_bounds),
    };

    // Convert the preview pixel bounds back into PDF page coordinates. Mapping
    // against the actual pixmap dimensions also accounts for MuPDF's rounding.
    let points_per_pixel_x = page_width / width as f32;
    let points_per_pixel_y = page_height / height as f32;
    let padding_x = CROP_PADDING_POINTS.min(page_width * 0.025);
    let padding_y = CROP_PADDING_POINTS.min(page_height * 0.025);

    let crop = Rect::new(
        (page_bounds.x0 + min_column as f32 * points_per_pixel_x - padding_x)
            .max(page_bounds.x0),
        (page_bounds.y0 + min_row as f32 * points_per_pixel_y - padding_y)
            .max(page_bounds.y0),
        (page_bounds.x0 + (max_column + 1) as f32 * points_per_pixel_x + padding_x)
            .min(page_bounds.x1),
        (page_bounds.y0 + (max_row + 1) as f32 * points_per_pixel_y + padding_y)
            .min(page_bounds.y1),
    );

    if crop.is_empty() || crop.width() < 1.0 || crop.height() < 1.0 {
        Ok(page_bounds)
    } else {
        Ok(crop)
    }
}

fn render_page(
    page: &Page,
    page_bounds: Rect,
    page_index: usize,
    viewport_width: u32,
    viewport_height: u32,
    crop_bounds: Option<Rect>,
    crop_enabled: bool,
    bold_text: bool,
    scale_override: Option<f32>,
) -> Result<PageBitmap, Box<dyn Error>> {
    let crop_applied = crop_bounds.map_or(false, |crop| {
        (crop.x0 - page_bounds.x0).abs() > 0.01
            || (crop.y0 - page_bounds.y0).abs() > 0.01
            || (crop.x1 - page_bounds.x1).abs() > 0.01
            || (crop.y1 - page_bounds.y1).abs() > 0.01
    });
    let render_bounds = if crop_applied {
        crop_bounds.unwrap_or(page_bounds)
    } else {
        page_bounds
    };
    let page_width = render_bounds.width();
    let page_height = render_bounds.height();

    if !page_width.is_finite()
        || !page_height.is_finite()
        || page_width <= 0.0
        || page_height <= 0.0
    {
        return Err("PDF page has invalid dimensions".into());
    }

    let available_width = viewport_width
        .saturating_sub(PAGE_MARGIN_X_PX * 2)
        .max(1) as f32;
    let available_height = viewport_height
        .saturating_sub(PAGE_MARGIN_Y_PX * 2)
        .max(1) as f32;
    let fitted_scale = (available_width / page_width).min(available_height / page_height);
    let scale = scale_override.unwrap_or(fitted_scale);
    if !scale.is_finite() || scale <= 0.0 {
        return Err("invalid page render scale".into());
    }

    let mut ctm = Matrix::new_scale(scale, scale);
    if crop_applied {
        let crop = render_bounds;
        // Shift the selected page-space rectangle to the pixmap origin. The
        // pixmap is allocated at the cropped dimensions, so discarded margins
        // are never rasterized at full output resolution.
        ctm.pre_translate(-crop.x0, -crop.y0);
    }

    let colorspace = Colorspace::device_rgb();
    let device_bounds = render_bounds.transform(&ctm).round();
    // When cropped, ctm.pre_translate shifts the crop rectangle to the pixmap
    // origin. Otherwise MuPDF uses the transformed page bounds as the pixmap
    // origin. Keep the final page-to-pixmap offset for post-render link hints.
    let page_to_bitmap_x = (if crop_applied {
        -render_bounds.x0 * scale
    } else {
        0.0
    }) - device_bounds.x0 as f32;
    let page_to_bitmap_y = (if crop_applied {
        -render_bounds.y0 * scale
    } else {
        0.0
    }) - device_bounds.y0 as f32;

    // Synthetic bold no longer needs a custom rendering device. Once the
    // page's fonts are marked, use MuPDF's ordinary native page-to-pixmap path.
    let pixmap = if crop_applied {
        let mut pixmap = Pixmap::new_with_rect(&colorspace, device_bounds, false)?;
        pixmap.samples_mut().fill(255);
        let device = Device::from_pixmap(&pixmap)?;
        page.run(&device, &ctm)?;
        drop(device);
        pixmap
    } else {
        page.to_pixmap(
            &ctm,
            &colorspace,
            false, // opaque RGB output, no alpha channel to composite
            true,  // include annotations/widgets in the page rendering
        )?
    };

    let width = pixmap.width();
    let height = pixmap.height();
    let components = pixmap.n() as usize;
    let stride = usize::try_from(pixmap.stride())?;
    let samples = pixmap.samples();

    if components < 3 {
        return Err(format!("expected RGB pixmap, got {components} components").into());
    }

    let expected_len = stride
        .checked_mul(height as usize)
        .ok_or("pixmap dimensions overflow")?;
    let minimum_stride = (width as usize)
        .checked_mul(components)
        .ok_or("pixmap row dimensions overflow")?;
    if stride < minimum_stride || samples.len() < expected_len {
        return Err("MuPDF returned an incomplete pixmap".into());
    }

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or("pixmap dimensions overflow")?;
    let mut pixels = Vec::with_capacity(pixel_count);
    for y in 0..height as usize {
        let source_row = y * stride;
        for x in 0..width as usize {
            let source = source_row + x * components;
            let red = samples[source] as u32;
            let green = samples[source + 1] as u32;
            let blue = samples[source + 2] as u32;
            pixels.push((red << 16) | (green << 8) | blue);
        }
    }

    Ok(PageBitmap {
        page: page_index,
        viewport_width,
        viewport_height,
        width,
        height,
        pixels,
        inverted: false,
        bold_text,
        crop_enabled,
        scale,
        single_page_scale: fitted_scale,
        page_to_bitmap_x,
        page_to_bitmap_y,
    })
}

fn parse_args() -> Result<(PathBuf, StartupOptions), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: minipdf <file.pdf> [--page N] [--invert] [--bold] [--crop] [--book-view]")?;

    let mut options = StartupOptions {
        page_index: 0,
        invert_colors: false,
        bold_text: false,
        crop_enabled: false,
        book_view: false,
    };

    while let Some(argument) = args.next() {
        match argument.to_string_lossy().as_ref() {
            "--page" => {
                let value = args.next().ok_or("--page requires a one-based page number")?;
                let page = value
                    .to_string_lossy()
                    .parse::<usize>()
                    .map_err(|_| "--page requires a positive integer")?;
                if page == 0 {
                    return Err("--page is one-based and must be at least 1".into());
                }
                options.page_index = page - 1;
            }
            "--invert" => options.invert_colors = true,
            "--bold" => options.bold_text = true,
            "--crop" => options.crop_enabled = true,
            "--book-view" => options.book_view = true,
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    Ok((path, options))
}

fn convert_outline(nodes: Vec<MuPdfOutline>) -> OutlineData {
    fn append_nodes(
        source: Vec<MuPdfOutline>,
        parent: Option<usize>,
        depth: usize,
        arena: &mut Vec<OutlineNode>,
    ) -> Vec<usize> {
        let mut ids = Vec::with_capacity(source.len());
        for entry in source {
            let id = arena.len();
            let title = entry.title;
            let destination = entry.dest;
            let page_number = destination.and_then(|destination| {
                usize::try_from(destination.loc.page_number)
                    .ok()
                    .and_then(|page| page.checked_add(1))
            });
            let page_label = page_number.map(|page| format!("Page {page}"));
            let children = entry.down;

            arena.push(OutlineNode {
                title,
                destination,
                page_number,
                page_label,
                parent,
                children: Vec::new(),
                depth,
            });

            let child_ids = append_nodes(children, Some(id), depth + 1, arena);
            arena[id].children = child_ids;
            ids.push(id);
        }
        ids
    }

    let mut nodes_arena = Vec::new();
    let roots = append_nodes(nodes, None, 0, &mut nodes_arena);
    OutlineData {
        nodes: nodes_arena,
        roots,
    }
}

impl OutlineState {
    fn at_page(outline: &OutlineData, page_index: usize, window_height: usize) -> Self {
        let mut state = Self {
            selected: 0,
            scroll_offset: 0,
            expanded: HashSet::new(),
            visible: Vec::with_capacity(outline.nodes.len().min(128)),
        };

        if let Some(selected_node) = best_outline_node_for_page(outline, page_index) {
            // Open every ancestor so the selected section is visible at its
            // actual nesting depth. The selected node itself stays collapsed.
            let mut parent = outline.nodes[selected_node].parent;
            while let Some(parent_id) = parent {
                state.expanded.insert(parent_id);
                parent = outline.nodes[parent_id].parent;
            }
            rebuild_outline_rows(outline, &mut state);
            state.selected = state
                .visible
                .iter()
                .position(|row| row.node_id == selected_node)
                .unwrap_or(0);
        } else {
            rebuild_outline_rows(outline, &mut state);
        }

        ensure_outline_selection_visible(&mut state, window_height);
        state
    }
}

fn best_outline_node_for_page(outline: &OutlineData, current_page: usize) -> Option<usize> {
    let mut best_before: Option<(usize, usize, usize)> = None;
    let mut best_after: Option<(usize, usize, usize)> = None;

    for (node_id, node) in outline.nodes.iter().enumerate() {
        let Some(page_number) = node.page_number else {
            continue;
        };
        let page_index = page_number.saturating_sub(1);
        let candidate = (page_index, node.depth, node_id);

        if page_index <= current_page {
            let replace = best_before
                .map(|best| {
                    page_index > best.0
                        || (page_index == best.0
                            && (node.depth > best.1
                                || (node.depth == best.1 && node_id > best.2)))
                })
                .unwrap_or(true);
            if replace {
                best_before = Some(candidate);
            }
        } else {
            let replace = best_after
                .map(|best| {
                    page_index < best.0
                        || (page_index == best.0
                            && (node.depth > best.1
                                || (node.depth == best.1 && node_id > best.2)))
                })
                .unwrap_or(true);
            if replace {
                best_after = Some(candidate);
            }
        }
    }

    best_before.or(best_after).map(|(_, _, node_id)| node_id)
}

fn rebuild_outline_rows(outline: &OutlineData, state: &mut OutlineState) {
    let selected_node = state.visible.get(state.selected).map(|row| row.node_id);
    state.visible.clear();

    // An iterative preorder traversal avoids recursion and reuses the visible
    // vector's allocation. Each row is only three machine-sized values.
    let mut stack = Vec::with_capacity(outline.nodes.len().min(128));
    for &root in outline.roots.iter().rev() {
        stack.push((root, 0usize, None));
    }

    while let Some((node_id, depth, parent_visible)) = stack.pop() {
        let row_index = state.visible.len();
        state.visible.push(VisibleOutlineEntry {
            node_id,
            parent_visible,
            depth,
        });

        if state.expanded.contains(&node_id) {
            for &child in outline.nodes[node_id].children.iter().rev() {
                stack.push((child, depth + 1, Some(row_index)));
            }
        }
    }

    // If a collapse hid the selected node, keep the selection on its nearest
    // visible ancestor rather than unexpectedly jumping to the start.
    let mut candidate = selected_node;
    let mut selected_index = None;
    while let Some(node_id) = candidate {
        if let Some(index) = state
            .visible
            .iter()
            .position(|row| row.node_id == node_id)
        {
            selected_index = Some(index);
            break;
        }
        candidate = outline.nodes[node_id].parent;
    }
    state.selected = selected_index
        .unwrap_or_else(|| state.selected.min(state.visible.len().saturating_sub(1)));
    state.scroll_offset = state.scroll_offset.min(state.visible.len().saturating_sub(1));
}

fn outline_rows_on_screen(window_height: usize) -> usize {
    if window_height == 0 {
        return 0;
    }
    let top = OUTLINE_MARGIN_TOP.min(window_height.saturating_sub(1));
    let bottom = window_height.saturating_sub(1).max(top + 1);
    bottom
        .saturating_sub(top)
        .saturating_sub(OUTLINE_HEADER_HEIGHT)
        .checked_div(OUTLINE_ROW_HEIGHT)
        .unwrap_or(0)
}

fn ensure_outline_selection_visible(state: &mut OutlineState, window_height: usize) {
    if state.visible.is_empty() {
        state.selected = 0;
        state.scroll_offset = 0;
        return;
    }

    let visible_rows = outline_rows_on_screen(window_height).max(1);

    state.selected = state.selected.min(state.visible.len() - 1);
    if state.selected < state.scroll_offset {
        state.scroll_offset = state.selected;
    } else if state.selected >= state.scroll_offset + visible_rows {
        state.scroll_offset = state.selected + 1 - visible_rows;
    }

    let max_offset = state.visible.len().saturating_sub(visible_rows);
    state.scroll_offset = state.scroll_offset.min(max_offset);
}

fn hint_label(index: usize, total: usize) -> String {
    let mut length = 1usize;
    let mut capacity = HINT_ALPHABET.len();
    while capacity < total {
        length += 1;
        capacity = capacity.saturating_mul(HINT_ALPHABET.len());
    }

    let mut value = index;
    let mut label = vec![HINT_ALPHABET[0]; length];
    for position in (0..length).rev() {
        label[position] = HINT_ALPHABET[value % HINT_ALPHABET.len()];
        value /= HINT_ALPHABET.len();
    }
    String::from_utf8(label).unwrap_or_default()
}

fn keycode_letter(key: KeyCode) -> Option<char> {
    Some(match key {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Semicolon => ';',
        _ => return None,
    })
}

fn mode_from_hint_origin(origin: HintOrigin) -> UiMode {
    match origin {
        HintOrigin::Page => UiMode::Normal,
        HintOrigin::Outline(state) => UiMode::Outline(state),
    }
}

fn fill_rect(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    color: u32,
) {
    if width <= 0 || height <= 0 || buffer_width == 0 || buffer_height == 0 {
        return;
    }

    let left = x.max(0) as usize;
    let top = y.max(0) as usize;
    let right = (x.saturating_add(width)).max(0).min(buffer_width as i32) as usize;
    let bottom = (y.saturating_add(height)).max(0).min(buffer_height as i32) as usize;
    if left >= right || top >= bottom {
        return;
    }

    for row in top..bottom {
        let start = row * buffer_width + left;
        let end = row * buffer_width + right;
        pixels[start..end].fill(color);
    }
}

fn blend_rgb(background: u32, foreground: u32, coverage: u8) -> u32 {
    let alpha = coverage as u32;
    if alpha == 255 {
        return foreground;
    }
    if alpha == 0 {
        return background;
    }
    let inverse = 255 - alpha;
    let red = ((((foreground >> 16) & 0xFF) * alpha
        + ((background >> 16) & 0xFF) * inverse
        + 127)
        / 255)
        << 16;
    let green = ((((foreground >> 8) & 0xFF) * alpha
        + ((background >> 8) & 0xFF) * inverse
        + 127)
        / 255)
        << 8;
    let blue = ((foreground & 0xFF) * alpha + (background & 0xFF) * inverse + 127) / 255;
    red | green | blue
}

fn fill_rect_blended(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    color: u32,
    alpha: u8,
) {
    if width <= 0 || height <= 0 || buffer_width == 0 || buffer_height == 0 || alpha == 0 {
        return;
    }
    let left = x.max(0) as usize;
    let top = y.max(0) as usize;
    let right = (x.saturating_add(width)).max(0).min(buffer_width as i32) as usize;
    let bottom = (y.saturating_add(height)).max(0).min(buffer_height as i32) as usize;
    if left >= right || top >= bottom {
        return;
    }
    for row in top..bottom {
        let start = row * buffer_width + left;
        let end = row * buffer_width + right;
        for pixel in &mut pixels[start..end] {
            *pixel = blend_rgb(*pixel, color, alpha);
        }
    }
}

fn draw_search_highlights(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    cached: &PageBitmap,
    search: &SearchState,
    offset_x: usize,
    offset_y: usize,
) {
    let Some((start, end)) = search
        .page_ranges
        .get(cached.page)
        .copied()
        .flatten()
    else {
        return;
    };
    for match_index in start..end {
        let Some(hit) = search.matches.get(match_index) else { continue };
        let rect = hit.bounds;
        let x0 = (rect.x0.mul_add(cached.scale, cached.page_to_bitmap_x)).floor() as i32
            + offset_x as i32;
        let y0 = (rect.y0.mul_add(cached.scale, cached.page_to_bitmap_y)).floor() as i32
            + offset_y as i32;
        let x1 = (rect.x1.mul_add(cached.scale, cached.page_to_bitmap_x)).ceil() as i32
            + offset_x as i32;
        let y1 = (rect.y1.mul_add(cached.scale, cached.page_to_bitmap_y)).ceil() as i32
            + offset_y as i32;
        let width = (x1 - x0).max(1);
        let height = (y1 - y0).max(1);
        let is_current = search.current_match == Some(match_index);
        let (color, alpha) = if is_current {
            (0x00FF_813A, 165)
        } else {
            (0x00F2_D14A, 105)
        };
        fill_rect_blended(
            pixels, buffer_width, buffer_height, x0, y0, width, height, color, alpha,
        );
    }
}

fn draw_search_prompt_overlay(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    query: &str,
    renderer: &mut TextRenderer,
) {
    if buffer_width < 40 || buffer_height < 30 {
        return;
    }
    let height = 30usize;
    let width = buffer_width.saturating_sub(24).min(760);
    let x = 12usize;
    let y = buffer_height.saturating_sub(height + 12);
    fill_rect(
        pixels, buffer_width, buffer_height,
        x as i32, y as i32, width as i32, height as i32, 0x0000_0000,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        x as i32, y as i32, width as i32, 1, 0x0080_8080,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        x as i32, (y + height - 1) as i32, width as i32, 1, 0x0080_8080,
    );

    let text_x = x as i32 + 9;
    let text_y = y as i32 + 7;
    draw_text(
        pixels, buffer_width, buffer_height,
        text_x, text_y, "/", 0x00FF_FFFF, (x + width - 8) as i32, renderer,
    );
    let query_x = text_x + renderer.advance.ceil() as i32;
    let available_width = (x + width).saturating_sub(17) as i32 - query_x;
    let max_chars = ((available_width.max(0) as f32) / renderer.advance.max(1.0)) as usize;
    let visible_query = if query.chars().count() > max_chars {
        let tail = query.chars().skip(query.chars().count().saturating_sub(max_chars));
        tail.collect::<String>()
    } else {
        query.to_owned()
    };
    draw_text(
        pixels, buffer_width, buffer_height,
        query_x, text_y, &visible_query, 0x00FF_FFFF, (x + width - 8) as i32, renderer,
    );
    let cursor_x = query_x + renderer.text_width(&visible_query);
    fill_rect(
        pixels, buffer_width, buffer_height,
        cursor_x, y as i32 + 7, 1, renderer.line_height.ceil() as i32, 0x00FF_FFFF,
    );
}

fn draw_search_message_overlay(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    message: &str,
    renderer: &mut TextRenderer,
) {
    if buffer_width < 40 || buffer_height < 30 {
        return;
    }
    let height = 30usize;
    let width = buffer_width.saturating_sub(24).min(760);
    let x = 12usize;
    let y = buffer_height.saturating_sub(height + 12);
    fill_rect(
        pixels, buffer_width, buffer_height,
        x as i32, y as i32, width as i32, height as i32, 0x0000_0000,
    );
    draw_text(
        pixels, buffer_width, buffer_height,
        x as i32 + 9, y as i32 + 7, message, 0x00FF_FFFF,
        (x + width - 8) as i32, renderer,
    );
}

fn draw_text(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    x: i32,
    y: i32,
    text: &str,
    color: u32,
    clip_right: i32,
    renderer: &mut TextRenderer,
) {
    if buffer_width == 0 || buffer_height == 0 {
        return;
    }

    let mut cursor_x = x;
    if renderer.font.is_some() {
        let baseline = y + renderer.ascent.round() as i32;
        for character in text.chars() {
            if cursor_x >= clip_right {
                break;
            }
            renderer.ensure_glyph(character);
            let Some(glyph) = renderer.glyphs.get(&character) else {
                continue;
            };
            let glyph_x = cursor_x + glyph.xmin;
            let glyph_y = baseline - (glyph.ymin + glyph.height as i32);

            for row in 0..glyph.height {
                let pixel_y = glyph_y + row as i32;
                if pixel_y < 0 || pixel_y >= buffer_height as i32 {
                    continue;
                }
                for column in 0..glyph.width {
                    let pixel_x = glyph_x + column as i32;
                    if pixel_x < 0 || pixel_x >= clip_right || pixel_x >= buffer_width as i32 {
                        continue;
                    }
                    let coverage = glyph.bitmap[row * glyph.width + column];
                    if coverage == 0 {
                        continue;
                    }
                    let index = pixel_y as usize * buffer_width + pixel_x as usize;
                    pixels[index] = blend_rgb(pixels[index], color, coverage);
                }
            }
            cursor_x += glyph.advance.round() as i32;
        }
    } else {
        // Built-in fallback for systems without an installed TrueType font.
        for character in text.chars() {
            if cursor_x >= clip_right {
                break;
            }
            let glyph = BASIC_FONTS.get(character).or_else(|| BASIC_FONTS.get('?'));
            if let Some(rows) = glyph {
                for (row_index, row_bits) in rows.iter().enumerate() {
                    let pixel_y = y + row_index as i32;
                    if pixel_y < 0 || pixel_y >= buffer_height as i32 {
                        continue;
                    }
                    for column in 0..8 {
                        if *row_bits & (1u8 << column) == 0 {
                            continue;
                        }
                        let pixel_x = cursor_x + column as i32 * 2;
                        for dy in 0..2 {
                            for dx in 0..2 {
                                let px = pixel_x + dx;
                                let py = pixel_y + dy;
                                if px < 0
                                    || px >= clip_right
                                    || px >= buffer_width as i32
                                    || py >= buffer_height as i32
                                {
                                    continue;
                                }
                                pixels[py as usize * buffer_width + px as usize] = color;
                            }
                        }
                    }
                }
            }
            cursor_x += 18;
        }
    }
}

fn text_width(renderer: &TextRenderer, text: &str) -> i32 {
    renderer.text_width(text)
}

fn draw_hint_tag(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    x: i32,
    y: i32,
    label: &str,
    typed_prefix: &str,
    renderer: &mut TextRenderer,
) {
    // Bright yellow against a black inner border and white outer keyline stays
    // legible over both light and dark PDF content. A little extra horizontal
    // padding also makes one- and two-character labels easier to scan quickly.
    let width = text_width(renderer, label) + 14;
    let height = renderer.line_height.ceil() as i32 + 6;
    fill_rect(
        pixels,
        buffer_width,
        buffer_height,
        x,
        y,
        width,
        height,
        0x00FF_FFFF,
    );
    fill_rect(
        pixels,
        buffer_width,
        buffer_height,
        x + 1,
        y + 1,
        width - 2,
        height - 2,
        0x0000_0000,
    );
    fill_rect(
        pixels,
        buffer_width,
        buffer_height,
        x + 2,
        y + 2,
        width - 4,
        height - 4,
        0x00FF_EA00,
    );

    let prefix_len = if label.starts_with(typed_prefix) {
        typed_prefix.len().min(label.len())
    } else {
        0
    };
    let (prefix, suffix) = label.split_at(prefix_len);
    let text_y = y
        + 3
        + ((height as f32 - 6.0 - renderer.line_height).max(0.0) * 0.5).round() as i32;
    let text_x = x + 7;

    // Draw each glyph twice with a one-pixel offset for a slightly heavier,
    // more readable hint face without changing the viewer's general UI font.
    draw_text(
        pixels,
        buffer_width,
        buffer_height,
        text_x,
        text_y,
        prefix,
        0x0000_0000,
        x + width - 3,
        renderer,
    );
    draw_text(
        pixels,
        buffer_width,
        buffer_height,
        text_x + 1,
        text_y,
        prefix,
        0x0000_0000,
        x + width - 3,
        renderer,
    );
    let prefix_width = text_width(renderer, prefix);
    draw_text(
        pixels,
        buffer_width,
        buffer_height,
        text_x + prefix_width,
        text_y,
        suffix,
        0x0000_0000,
        x + width - 3,
        renderer,
    );
    draw_text(
        pixels,
        buffer_width,
        buffer_height,
        text_x + prefix_width + 1,
        text_y,
        suffix,
        0x0000_0000,
        x + width - 3,
        renderer,
    );
}

fn full_damage_rect(width: usize, height: usize) -> Result<BufferRect, Box<dyn Error>> {
    Ok(BufferRect {
        x: 0,
        y: 0,
        width: NonZeroU32::new(u32::try_from(width)?).ok_or("zero buffer width")?,
        height: NonZeroU32::new(u32::try_from(height)?).ok_or("zero buffer height")?,
    })
}

fn outline_body_rect(width: usize, height: usize) -> Result<BufferRect, Box<dyn Error>> {
    let left = OUTLINE_MARGIN_X.min(width.saturating_sub(1));
    let right = width.saturating_sub(OUTLINE_MARGIN_RIGHT).max(left + 1);
    let top = OUTLINE_MARGIN_TOP.min(height.saturating_sub(1));
    let y = top.saturating_add(OUTLINE_HEADER_HEIGHT).min(height.saturating_sub(1));
    let body_height = height.saturating_sub(y).saturating_sub(1).max(1);
    Ok(BufferRect {
        x: u32::try_from(left)?,
        y: u32::try_from(y)?,
        width: NonZeroU32::new(u32::try_from(right.saturating_sub(left))?)
            .ok_or("zero outline width")?,
        height: NonZeroU32::new(u32::try_from(body_height)?).ok_or("zero damage height")?,
    })
}

fn outline_row_rect(
    width: usize,
    height: usize,
    state: &OutlineState,
    row_index: usize,
) -> Result<Option<BufferRect>, Box<dyn Error>> {
    if row_index < state.scroll_offset || row_index >= state.visible.len() {
        return Ok(None);
    }
    let visible_offset = row_index - state.scroll_offset;
    if visible_offset >= outline_rows_on_screen(height) {
        return Ok(None);
    }
    let top = OUTLINE_MARGIN_TOP.min(height.saturating_sub(1));
    let y = top
        .saturating_add(OUTLINE_HEADER_HEIGHT)
        .saturating_add(visible_offset.saturating_mul(OUTLINE_ROW_HEIGHT));
    let row_height = OUTLINE_ROW_HEIGHT.min(height.saturating_sub(y).saturating_sub(1));
    if row_height == 0 || y >= height {
        return Ok(None);
    }
    let left = OUTLINE_MARGIN_X.min(width.saturating_sub(1));
    let right = width.saturating_sub(OUTLINE_MARGIN_RIGHT).max(left + 1);
    Ok(Some(BufferRect {
        x: u32::try_from(left)?,
        y: u32::try_from(y)?,
        width: NonZeroU32::new(u32::try_from(right.saturating_sub(left))?)
            .ok_or("zero outline width")?,
        height: NonZeroU32::new(u32::try_from(row_height)?).ok_or("zero damage height")?,
    }))
}

fn book_companion_page_index(page_index: usize, page_count: usize) -> Option<usize> {
    if page_index >= page_count || page_count < 2 {
        return None;
    }
    if page_index % 2 == 0 {
        let next = page_index + 1;
        (next < page_count).then_some(next)
    } else {
        Some(page_index - 1)
    }
}

fn fitted_page_bitmap_dimensions(
    render_bounds: Rect,
    crop_applied: bool,
    viewport_width: u32,
    viewport_height: u32,
) -> Option<(f32, u32, u32)> {
    let page_width = render_bounds.width();
    let page_height = render_bounds.height();
    if !page_width.is_finite()
        || !page_height.is_finite()
        || page_width <= 0.0
        || page_height <= 0.0
    {
        return None;
    }

    // Keep this calculation identical to render_page(): each page is fitted
    // independently into the ordinary single-page viewport, including the
    // same margins and the same crop-origin translation.
    let available_width = viewport_width
        .saturating_sub(PAGE_MARGIN_X_PX * 2)
        .max(1) as f32;
    let available_height = viewport_height
        .saturating_sub(PAGE_MARGIN_Y_PX * 2)
        .max(1) as f32;
    let scale = (available_width / page_width).min(available_height / page_height);
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }

    let mut ctm = Matrix::new_scale(scale, scale);
    if crop_applied {
        ctm.pre_translate(-render_bounds.x0, -render_bounds.y0);
    }
    let device_bounds = render_bounds.transform(&ctm).round();
    let width = u32::try_from(device_bounds.x1.checked_sub(device_bounds.x0)?).ok()?;
    let height = u32::try_from(device_bounds.y1.checked_sub(device_bounds.y0)?).ok()?;
    (width > 0 && height > 0).then_some((scale, width, height))
}

fn spread_dimensions_fit(
    current_width: u32,
    current_height: u32,
    companion_width: u32,
    companion_height: u32,
    viewport_width: u32,
    viewport_height: u32,
) -> bool {
    let available_width = viewport_width.saturating_sub(PAGE_MARGIN_X_PX * 2) as u64;
    let available_height = viewport_height.saturating_sub(PAGE_MARGIN_Y_PX * 2) as u64;
    current_width as u64 + companion_width as u64 + BOOK_PAGE_GAP_PX as u64
        <= available_width
        && current_height as u64 <= available_height
        && companion_height as u64 <= available_height
}

fn spread_bitmaps_fit(
    current: &PageBitmap,
    companion: &PageBitmap,
    viewport_width: u32,
    viewport_height: u32,
) -> bool {
    spread_dimensions_fit(
        current.width,
        current.height,
        companion.width,
        companion.height,
        viewport_width,
        viewport_height,
    )
}

fn next_spread_page(page_index: usize, page_count: usize) -> usize {
    let next_spread_start = (page_index / 2) * 2 + 2;
    if next_spread_start < page_count {
        next_spread_start
    } else {
        page_index
    }
}

fn previous_spread_page(page_index: usize) -> usize {
    let current_spread_start = (page_index / 2) * 2;
    if current_spread_start >= 2 {
        current_spread_start - 2
    } else {
        page_index
    }
}

fn page_offset_for(
    page: &PageBitmap,
    current: &PageBitmap,
    companion: Option<&PageBitmap>,
    buffer_width: usize,
    buffer_height: usize,
) -> (usize, usize) {
    let Some(companion) = companion else {
        return (
            buffer_width.saturating_sub(page.width as usize) / 2,
            buffer_height.saturating_sub(page.height as usize) / 2,
        );
    };

    let (left, right) = if current.page <= companion.page {
        (current, companion)
    } else {
        (companion, current)
    };
    let total_width = left.width as usize
        + BOOK_PAGE_GAP_PX as usize
        + right.width as usize;
    let left_x = buffer_width.saturating_sub(total_width) / 2;
    let x = if page.page == left.page {
        left_x
    } else {
        left_x + left.width as usize + BOOK_PAGE_GAP_PX as usize
    };
    let y = buffer_height.saturating_sub(page.height as usize) / 2;
    (x, y)
}

fn blit_page_at(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    cached: &PageBitmap,
    offset_x: usize,
    offset_y: usize,
) {
    let page_width = cached.width as usize;
    let page_height = cached.height as usize;
    if offset_x >= buffer_width || offset_y >= buffer_height {
        return;
    }
    let copy_width = page_width.min(buffer_width - offset_x);
    let copy_height = page_height.min(buffer_height - offset_y);

    for y in 0..copy_height {
        let source_start = y * page_width;
        let destination_start = (offset_y + y) * buffer_width + offset_x;
        pixels[destination_start..destination_start + copy_width]
            .copy_from_slice(&cached.pixels[source_start..source_start + copy_width]);
    }
}

fn restore_base_rect(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    rect: BufferRect,
    background: u32,
) {
    let x0 = (rect.x as usize).min(buffer_width);
    let y0 = (rect.y as usize).min(buffer_height);
    let x1 = x0.saturating_add(rect.width.get() as usize).min(buffer_width);
    let y1 = y0.saturating_add(rect.height.get() as usize).min(buffer_height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    for y in y0..y1 {
        let start = y * buffer_width + x0;
        pixels[start..start + (x1 - x0)].fill(background);
    }
}

fn draw_outline_overlay(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    outline: &OutlineData,
    state: &OutlineState,
    hints: Option<&HintState>,
    renderer: &mut TextRenderer,
) {
    if buffer_width == 0 || buffer_height == 0 {
        return;
    }

    let left = OUTLINE_MARGIN_X.min(buffer_width.saturating_sub(1));
    let top = OUTLINE_MARGIN_TOP.min(buffer_height.saturating_sub(1));
    let right = buffer_width.saturating_sub(OUTLINE_MARGIN_RIGHT).max(left + 1);
    let bottom = buffer_height.saturating_sub(1).max(top + 1);
    let panel_width = right.saturating_sub(left);
    let panel_height = bottom.saturating_sub(top);

    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32, top as i32, panel_width as i32, 1, 0x0030_3030,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32, bottom as i32, panel_width as i32, 1, 0x0030_3030,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32, top as i32, 1, panel_height as i32, 0x0030_3030,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        right.saturating_sub(1) as i32, top as i32,
        1, panel_height as i32, 0x0030_3030,
    );

    let panel_right = right as i32;
    let text_y = top as i32 + 3;
    draw_text(
        pixels, buffer_width, buffer_height,
        left as i32 + 20, text_y, "Contents", 0x00FF_FFFF,
        panel_right - 70, renderer,
    );
    let page_header = "Page";
    let header_width = text_width(renderer, page_header);
    draw_text(
        pixels, buffer_width, buffer_height,
        panel_right - header_width - 12, text_y, page_header, 0x00FF_FFFF,
        panel_right - 4, renderer,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32 + 1,
        top as i32 + OUTLINE_HEADER_HEIGHT as i32,
        panel_width.saturating_sub(2) as i32,
        1,
        0x0024_2424,
    );

    draw_outline_body(
        pixels, buffer_width, buffer_height, outline, state, hints, renderer,
    );
}

fn draw_outline_body(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    outline: &OutlineData,
    state: &OutlineState,
    hints: Option<&HintState>,
    renderer: &mut TextRenderer,
) {
    let left = OUTLINE_MARGIN_X.min(buffer_width.saturating_sub(1));
    let right = buffer_width.saturating_sub(OUTLINE_MARGIN_RIGHT).max(left + 1);
    let top = OUTLINE_MARGIN_TOP.min(buffer_height.saturating_sub(1));
    let body_top = top + OUTLINE_HEADER_HEIGHT;
    let body_bottom = buffer_height.saturating_sub(1);
    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32 + 1, body_top as i32,
        right.saturating_sub(left + 2) as i32, 1, 0x0024_2424,
    );
    if body_bottom > body_top {
        fill_rect(
            pixels, buffer_width, buffer_height,
            left as i32, body_top as i32, 1, (body_bottom - body_top) as i32,
            0x0030_3030,
        );
        fill_rect(
            pixels, buffer_width, buffer_height,
            right.saturating_sub(1) as i32, body_top as i32,
            1, (body_bottom - body_top) as i32, 0x0030_3030,
        );
    }

    let row_count = outline_rows_on_screen(buffer_height)
        .min(state.visible.len().saturating_sub(state.scroll_offset));
    for visible_offset in 0..row_count {
        draw_outline_row(
            pixels,
            buffer_width,
            buffer_height,
            outline,
            state,
            hints,
            state.scroll_offset + visible_offset,
            renderer,
        );
    }
}

fn draw_outline_row(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    outline: &OutlineData,
    state: &OutlineState,
    hints: Option<&HintState>,
    absolute_index: usize,
    renderer: &mut TextRenderer,
) {
    if buffer_width == 0 || buffer_height == 0 || absolute_index < state.scroll_offset {
        return;
    }
    let visible_offset = absolute_index - state.scroll_offset;
    if visible_offset >= outline_rows_on_screen(buffer_height) {
        return;
    }
    let Some(row) = state.visible.get(absolute_index).copied() else {
        return;
    };

    let left = OUTLINE_MARGIN_X.min(buffer_width.saturating_sub(1));
    let right = buffer_width.saturating_sub(OUTLINE_MARGIN_RIGHT).max(left + 1);
    let panel_right = right as i32;
    let panel_width = right.saturating_sub(left);
    let top = OUTLINE_MARGIN_TOP.min(buffer_height.saturating_sub(1));
    let row_y = top + OUTLINE_HEADER_HEIGHT + visible_offset * OUTLINE_ROW_HEIGHT;
    let row_height = OUTLINE_ROW_HEIGHT.min(buffer_height.saturating_sub(row_y).saturating_sub(1));
    if row_y >= buffer_height || row_height == 0 {
        return;
    }

    if visible_offset == 0 {
        fill_rect(
            pixels, buffer_width, buffer_height,
            left as i32 + 1, row_y as i32,
            right.saturating_sub(left + 2) as i32, 1, 0x0024_2424,
        );
    }
    fill_rect(
        pixels, buffer_width, buffer_height,
        left as i32, row_y as i32, 1, row_height as i32,
        0x0030_3030,
    );
    fill_rect(
        pixels, buffer_width, buffer_height,
        right.saturating_sub(1) as i32, row_y as i32, 1,
        row_height as i32, 0x0030_3030,
    );

    let node = &outline.nodes[row.node_id];
    let selected = absolute_index == state.selected;
    let foreground = 0x00FF_FFFF;

    if selected {
        fill_rect(
            pixels,
            buffer_width,
            buffer_height,
            left as i32 + 1,
            row_y as i32,
            panel_width.saturating_sub(2) as i32,
            row_height as i32,
            0x0030_3030,
        );
    }

    let indentation = row.depth.saturating_mul(OUTLINE_INDENT_PX);
    let marker = if node.children.is_empty() {
        " "
    } else if state.expanded.contains(&row.node_id) {
        "v"
    } else {
        ">"
    };
    let marker_x = left as i32 + 7 + indentation as i32;
    let centered_text_y = row_y as i32
        + ((OUTLINE_ROW_HEIGHT as f32 - renderer.line_height).max(0.0) * 0.5).round() as i32;
    draw_text(
        pixels, buffer_width, buffer_height,
        marker_x, centered_text_y, marker, foreground,
        panel_right - 4, renderer,
    );

    let page_label = node.page_label.as_deref().unwrap_or("");
    let page_width = text_width(renderer, page_label);
    let page_x = panel_right - page_width - 12;

    // This title position is invariant: the hint gutter exists even when no
    // hints are active, so labels never push titles sideways or require
    // re-layout/re-measurement of the outline text.
    let hint_gutter_x = marker_x + 14;
    let title_x = hint_gutter_x + OUTLINE_HINT_GUTTER_PX as i32;

    let typed_prefix = hints.map(|hint| hint.typed.as_str()).unwrap_or("");
    if let Some(target) = hints.and_then(|hint| {
        hint.targets.iter().find(|target| {
            matches!(target.anchor, HintAnchor::OutlineRow(index) if index == absolute_index)
        })
    }) {
        let tag_width = text_width(renderer, &target.label) + 14;
        let gutter_width = OUTLINE_HINT_GUTTER_PX as i32;
        let label_x = hint_gutter_x + (gutter_width - tag_width).max(0) / 2;
        draw_hint_tag(
            pixels, buffer_width, buffer_height,
            label_x, row_y as i32, &target.label, typed_prefix,
            renderer,
        );
    }

    draw_text(
        pixels, buffer_width, buffer_height,
        title_x, centered_text_y, &node.title, foreground,
        page_x - 12, renderer,
    );
    if !page_label.is_empty() {
        draw_text(
            pixels, buffer_width, buffer_height,
            page_x, centered_text_y, page_label,
            0x00FF_FFFF,
            panel_right - 4, renderer,
        );
    }
}

fn draw_page_hint_overlay(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    current: &PageBitmap,
    companion: Option<&PageBitmap>,
    current_offset_x: usize,
    current_offset_y: usize,
    targets: &[HintTarget],
    typed_prefix: &str,
    renderer: &mut TextRenderer,
) {
    for target in targets {
        if let HintAnchor::PageRect { page_index, bounds } = target.anchor {
            let cached = if current.page == page_index {
                current
            } else if let Some(companion) = companion.filter(|page| page.page == page_index) {
                companion
            } else {
                continue;
            };
            let (offset_x, offset_y) = if cached.page == current.page {
                (current_offset_x, current_offset_y)
            } else {
                page_offset_for(cached, current, companion, buffer_width, buffer_height)
            };
            // Anchor the tag at the center of the clickable rectangle, then
            // map from page space into the cached pixmap (including auto-crop).
            let bitmap_x = (bounds.x0 + bounds.width() * 0.5)
                .mul_add(cached.scale, cached.page_to_bitmap_x);
            let bitmap_y = (bounds.y0 + bounds.height() * 0.5)
                .mul_add(cached.scale, cached.page_to_bitmap_y);
            if bitmap_x < 0.0
                || bitmap_y < 0.0
                || bitmap_x >= cached.width as f32
                || bitmap_y >= cached.height as f32
            {
                continue;
            }
            let label_width = text_width(renderer, &target.label) + 14;
            let label_height = renderer.line_height.ceil() as i32 + 6;
            let mut x = offset_x as i32 + bitmap_x.round() as i32 - label_width / 2;
            let mut y = offset_y as i32 + bitmap_y.round() as i32 - label_height / 2;
            x = x.max(2);
            y = y.max(2);
            if x + label_width > buffer_width as i32 {
                x = buffer_width as i32 - label_width - 2;
            }
            if y + label_height > buffer_height as i32 {
                y = buffer_height as i32 - label_height - 2;
            }
            draw_hint_tag(
                pixels,
                buffer_width,
                buffer_height,
                x,
                y,
                &target.label,
                typed_prefix,
                renderer,
            );
        }
    }
}

fn main() {
    detach_release_terminal();
    silence_release_stdio();

    // Rust's default panic hook writes to stderr. Keep it in development builds,
    // but do not emit terminal output from optimized GUI builds.
    #[cfg(not(debug_assertions))]
    std::panic::set_hook(Box::new(|_| {}));

    if let Err(_error) = run() {
        app_log!("minipdf: {_error}");
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let (path, mut startup) = parse_args()?;
    let document = Document::open(path.as_path())?;
    if !document.is_pdf() {
        return Err("input file is not a PDF".into());
    }
    if document.needs_password()? {
        return Err("PDF is password-protected; password entry is not implemented yet".into());
    }
    let page_count = document.page_count()?;
    if page_count <= 0 {
        return Err("PDF contains no pages".into());
    }
    startup.page_index = startup.page_index.min(page_count as usize - 1);

    let outline = convert_outline(document.outlines()?);

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let context = Context::new(event_loop.owned_display_handle())?;

    let mut app = App::new(
        document,
        path,
        page_count as usize,
        context,
        outline,
        startup,
    );
    event_loop.run_app(&mut app)?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn test_node(
        title: &str,
        page_number: Option<usize>,
        parent: Option<usize>,
        children: Vec<usize>,
        depth: usize,
    ) -> OutlineNode {
        OutlineNode {
            title: title.to_owned(),
            destination: None,
            page_number,
            page_label: page_number.map(|page| format!("Page {page}")),
            parent,
            children,
            depth,
        }
    }

    #[test]
    fn hint_labels_follow_the_requested_keyboard_order() {
        let expected = "asdfghjklqwertyuiopzxcvbnm;";
        let actual = (0..HINT_ALPHABET.len())
            .map(|index| hint_label(index, HINT_ALPHABET.len()))
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(actual, expected);
    }

    #[test]
    fn damage_merging_keeps_multiple_selection_rows_local() {
        let a = outline_rows_damage(4, Some(5));
        let b = outline_rows_damage(5, Some(6));
        match merge_damage(a, b) {
            PendingDamage::OutlineRows { rows, len } => {
                assert_eq!(&rows[..len as usize], &[4, 5, 6]);
            }
            other => panic!("expected row damage, got {other:?}"),
        }
    }

    #[test]
    fn structural_or_full_damage_dominates_row_damage() {
        let rows = outline_rows_damage(1, Some(2));
        assert_eq!(merge_damage(rows, PendingDamage::OutlineBody), PendingDamage::OutlineBody);
        assert_eq!(merge_damage(rows, PendingDamage::Full), PendingDamage::Full);
    }

    #[test]
    fn book_view_pairs_adjacent_zero_based_pages() {
        assert_eq!(book_companion_page_index(0, 5), Some(1));
        assert_eq!(book_companion_page_index(1, 5), Some(0));
        assert_eq!(book_companion_page_index(2, 5), Some(3));
        assert_eq!(book_companion_page_index(3, 5), Some(2));
        assert_eq!(book_companion_page_index(4, 5), None);
        assert_eq!(book_companion_page_index(0, 1), None);
    }

    #[test]
    fn book_view_navigation_moves_by_spread() {
        assert_eq!(next_spread_page(0, 10), 2);
        assert_eq!(next_spread_page(1, 10), 2);
        assert_eq!(next_spread_page(8, 10), 8);
        assert_eq!(next_spread_page(9, 10), 9);
        assert_eq!(previous_spread_page(1), 1);
        assert_eq!(previous_spread_page(2), 0);
        assert_eq!(previous_spread_page(3), 0);
        assert_eq!(previous_spread_page(8), 6);
    }

    #[test]
    fn book_view_fits_independently_maximized_pages_with_different_aspect_ratios() {
        let viewport_width = 1200;
        let viewport_height = 857;
        let current_bounds = Rect::new(0.0, 0.0, 600.0, 800.0);
        let companion_bounds = Rect::new(0.0, 0.0, 500.0, 1200.0);

        let (_, current_width, current_height) = fitted_page_bitmap_dimensions(
            current_bounds, false, viewport_width, viewport_height,
        ).expect("current page should have valid fitted dimensions");
        let (companion_scale, companion_width, companion_height) = fitted_page_bitmap_dimensions(
            companion_bounds, true, viewport_width, viewport_height,
        ).expect("cropped companion should have valid fitted dimensions");

        // The tall companion is independently scaled down to the viewport
        // height. At the current page's larger scale it would be too tall.
        assert!(companion_scale < (viewport_height as f32 / current_bounds.height()));
        assert!(spread_dimensions_fit(
            current_width,
            current_height,
            companion_width,
            companion_height,
            viewport_width,
            viewport_height,
        ));

        let common_scale = (viewport_width.saturating_sub(PAGE_MARGIN_X_PX * 2) as f32
            / companion_bounds.width())
            .min(viewport_height as f32 / current_bounds.height());
        assert!(companion_bounds.height() * common_scale > viewport_height as f32);
    }

    #[test]
    fn book_view_still_falls_back_when_independently_maximized_pages_do_not_fit() {
        assert!(!spread_dimensions_fit(700, 857, 700, 857, 1400, 857));
        assert!(spread_dimensions_fit(480, 640, 480, 640, 1044, 700));
    }

    #[test]
    fn inverted_page_cache_can_be_toggled_without_rerendering() {
        let mut page = PageBitmap {
            page: 0,
            viewport_width: 1,
            viewport_height: 1,
            width: 1,
            height: 1,
            pixels: vec![0x0012_3456],
            inverted: false,
            bold_text: false,
            crop_enabled: false,
            scale: 1.0,
            single_page_scale: 1.0,
            page_to_bitmap_x: 0.0,
            page_to_bitmap_y: 0.0,
        };
        page.set_inverted(true);
        assert_eq!(page.pixels, vec![0x00ED_CBA9]);
        page.set_inverted(false);
        assert_eq!(page.pixels, vec![0x0012_3456]);
    }

    #[test]
    fn search_navigation_wraps_in_both_directions_after_scanning() {
        let mut search = SearchState::new("needle".to_owned(), 2, 4);
        search.matches = vec![
            SearchMatch { page_index: 2, bounds: Rect::new(0.0, 0.0, 1.0, 1.0) },
            SearchMatch { page_index: 3, bounds: Rect::new(0.0, 0.0, 1.0, 1.0) },
            SearchMatch { page_index: 0, bounds: Rect::new(0.0, 0.0, 1.0, 1.0) },
        ];
        search.current_match = Some(0);
        search.complete = true;

        assert!(search.move_by(-1));
        assert_eq!(search.current_match, Some(2));
        assert!(search.move_by(1));
        assert_eq!(search.current_match, Some(0));
    }

    #[test]
    fn search_navigation_queues_until_more_results_are_scanned() {
        let mut search = SearchState::new("needle".to_owned(), 0, 3);
        search.matches.push(SearchMatch {
            page_index: 0,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.current_match = Some(0);

        assert!(!search.move_by(2));
        assert_eq!(search.pending_steps, 2);

        search.matches.push(SearchMatch {
            page_index: 1,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.settle_pending_steps();
        assert_eq!(search.current_match, Some(1));
        assert_eq!(search.pending_steps, 1);

        search.matches.push(SearchMatch {
            page_index: 2,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.settle_pending_steps();
        assert_eq!(search.current_match, Some(2));
        assert_eq!(search.pending_steps, 0);
    }

    #[test]
    fn opposite_search_navigation_cancels_a_queued_step() {
        let mut search = SearchState::new("needle".to_owned(), 0, 3);
        search.matches.push(SearchMatch {
            page_index: 0,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.current_match = Some(0);

        assert!(!search.move_by(1));
        assert_eq!(search.pending_steps, 1);
        assert!(!search.move_by(-1));
        assert_eq!(search.pending_steps, 0);

        search.matches.push(SearchMatch {
            page_index: 1,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.settle_pending_steps();
        assert_eq!(search.current_match, Some(0));
    }

    #[test]
    fn reverse_search_navigation_waits_for_wrap_target_until_scan_completes() {
        let mut search = SearchState::new("needle".to_owned(), 1, 3);
        search.matches.push(SearchMatch {
            page_index: 1,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.current_match = Some(0);

        assert!(!search.move_by(-1));
        assert_eq!(search.pending_steps, -1);

        search.matches.push(SearchMatch {
            page_index: 2,
            bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
        });
        search.complete = true;
        search.settle_pending_steps();
        assert_eq!(search.current_match, Some(1));
        assert_eq!(search.pending_steps, 0);
    }

    #[test]
    fn opening_outline_selects_the_deepest_section_for_the_current_page() {
        let outline = OutlineData {
            nodes: vec![
                test_node("Chapter 1", Some(1), None, vec![1], 0),
                test_node("Section 1.1", Some(5), Some(0), vec![2], 1),
                test_node("Subsection 1.1.1", Some(8), Some(1), vec![], 2),
                test_node("Chapter 2", Some(12), None, vec![], 0),
            ],
            roots: vec![0, 3],
        };

        let state = OutlineState::at_page(&outline, 9, 600);
        assert_eq!(outline.nodes[state.visible[state.selected].node_id].title, "Subsection 1.1.1");
        assert!(state.expanded.contains(&0));
        assert!(state.expanded.contains(&1));
    }
}
