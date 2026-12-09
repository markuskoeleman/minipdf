use std::{
    collections::VecDeque,
    error::Error,
    num::NonZeroU32,
    path::PathBuf,
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use mupdf::link::LinkDestination;
use mupdf::{Document, Page, Rect};
use softbuffer::{Context, Rect as BufferRect, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, OwnedDisplayHandle},
    keyboard::{KeyCode, ModifiersState, PhysicalKey},
    window::{Window, WindowId},
};

use super::{
    hints::{
        draw_page_hint_overlay, hint_label, keycode_letter, HintAnchor, HintOrigin, HintState,
        HintTarget, PageLink, MAX_HINT_TARGETS,
    },
    outline::{
        convert_outline, draw_outline_body, draw_outline_overlay, draw_outline_row, ensure_outline_selection_visible,
        outline_body_rect, outline_row_rect, outline_rows_on_screen, rebuild_outline_rows,
        OutlineData, OutlineState, OUTLINE_BACKGROUND,
    },
    page::{
        blit_page_at, book_companion_page_index, detect_content_bounds,
        fitted_page_bitmap_dimensions, next_spread_page, page_offset_for, previous_spread_page,
        render_page, spread_bitmaps_fit, spread_dimensions_fit, PageBitmap,
    },
    paint::{restore_base_rect, TextRenderer},
    search::{
        draw_search_highlights, draw_search_message_overlay, draw_search_prompt_overlay,
        SearchMatch, SearchPromptState, SearchState, SEARCH_MAX_HITS_PER_PAGE, SEARCH_MAX_TOTAL_HITS,
        SEARCH_SCAN_BUDGET, SEARCH_SCAN_INTERVAL,
    },
    synthetic_bold, StartupOptions,
};

const BACKGROUND: u32 = 0x0000_0000;
const JUMP_HISTORY_LIMIT: usize = 32;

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

pub(super) struct App {
    document: Document,
    pdf_path: PathBuf,
    page_count: usize,
    page_index: usize,
    jump_history: VecDeque<usize>,
    // At len(), the viewer is at the newest position, beyond the saved sources.
    jump_history_index: usize,
    jump_end_page: usize,
    outline: Option<OutlineData>,
    startup_warmup_queued: bool,
    page_links: Vec<Option<Vec<PageLink>>>,
    search: Option<SearchState>,
    text_renderer: Option<TextRenderer>,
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
    control_pressed: bool,
}

impl App {
    pub(super) fn new(
        document: Document,
        pdf_path: PathBuf,
        page_count: usize,
        context: Context<OwnedDisplayHandle>,
        startup: StartupOptions,
    ) -> Self {
        let mut bold_fonts = synthetic_bold::FontRegistry::default();
        bold_fonts.set_enabled(startup.bold_text);

        Self {
            document,
            pdf_path,
            page_count,
            page_index: startup.page_index.min(page_count.saturating_sub(1)),
            jump_history: VecDeque::new(),
            jump_history_index: 0,
            jump_end_page: 0,
            outline: None,
            startup_warmup_queued: false,
            page_links: vec![None; page_count],
            search: None,
            text_renderer: None,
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
            control_pressed: false,
        }
    }

    fn initialize_outline(&mut self, event_loop: &ActiveEventLoop) -> bool {
        if self.outline.is_none() {
            match self.document.outlines() {
                Ok(nodes) => self.outline = Some(convert_outline(nodes)),
                Err(_error) => {
                    app_log!("minipdf: {_error}");
                    event_loop.exit();
                    return false;
                }
            }
        }
        true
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
        let outline = || self.outline.as_ref().expect("outline mode requires a loaded outline");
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
                    &mut buffer[..], buffer_width, buffer_height, &prompt.query,
                    text_renderer.get_or_insert_with(TextRenderer::new),
                ),
                UiMode::Outline(state) => draw_outline_overlay(
                    &mut buffer[..],
                    buffer_width,
                    buffer_height,
                    outline(),
                    state,
                    None,
                    text_renderer.get_or_insert_with(TextRenderer::new),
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
                                text_renderer.get_or_insert_with(TextRenderer::new),
                            );
                        }
                    }
                    HintOrigin::Outline(state) => draw_outline_overlay(
                        &mut buffer[..],
                        buffer_width,
                        buffer_height,
                        outline(),
                        state,
                        Some(hints),
                        text_renderer.get_or_insert_with(TextRenderer::new),
                    ),
                },
            }
            if !outline_only && matches!(mode, UiMode::Normal) {
                if let Some(search) = search {
                    if let Some(message) = search.message.as_deref() {
                        draw_search_message_overlay(
                            &mut buffer[..], buffer_width, buffer_height, message,
                            text_renderer.get_or_insert_with(TextRenderer::new),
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
                                &hints.targets, &hints.typed,
                                text_renderer.get_or_insert_with(TextRenderer::new),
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
                        outline(), state, hints, text_renderer.get_or_insert_with(TextRenderer::new),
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
                            outline(), state, hints, row_index,
                            text_renderer.get_or_insert_with(TextRenderer::new),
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
                            outline(), state, hints, text_renderer.get_or_insert_with(TextRenderer::new),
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
            let remaining = MAX_HINT_TARGETS - all_links.len();
            if remaining == 0 {
                break;
            }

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
                all_links.extend(
                    links.iter().take(remaining).copied().map(|link| (page_index, link)),
                );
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
        let outline = self.outline.as_ref().expect("outline mode requires a loaded outline");
        let visible_end = (state.scroll_offset + outline_rows_on_screen(self.window_height()))
            .min(state.visible.len());
        let targets = state.visible[state.scroll_offset..visible_end]
            .iter()
            .enumerate()
            .filter_map(|(offset, row)| {
                outline.nodes[row.node_id]
                    .destination
                    .map(|destination| (state.scroll_offset + offset, destination))
            })
            .take(MAX_HINT_TARGETS)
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
                        .find(|target| target.label == hints.typed.as_str())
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
                let source = self.page_index;
                self.change_page(target.destination.loc.page_number as usize);
                if self.page_index == source {
                    self.request_redraw();
                } else {
                    self.jump_history.truncate(self.jump_history_index);
                    if self.jump_history.capacity() == 0 {
                        self.jump_history.reserve_exact(JUMP_HISTORY_LIMIT);
                    }
                    if self.jump_history.len() == JUMP_HISTORY_LIMIT {
                        self.jump_history.pop_front();
                    }
                    self.jump_history.push_back(source);
                    self.jump_history_index = self.jump_history.len();
                }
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
        let outline = self.outline.as_ref().expect("outline mode requires a loaded outline");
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
                        let children = &outline.nodes[row.node_id].children;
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
                                rebuild_outline_rows(outline, &mut state);
                                tree_changed = true;
                            }
                        }
                    }
                }
                KeyCode::KeyH => {
                    if let Some(row) = state.visible.get(state.selected).copied() {
                        let node = &outline.nodes[row.node_id];
                        if !node.children.is_empty() && state.expanded.contains(&row.node_id) {
                            // On an expanded section, h collapses it immediately.
                            state.expanded.remove(&row.node_id);
                            rebuild_outline_rows(outline, &mut state);
                            tree_changed = true;
                        } else if let Some(parent_index) = row.parent_visible {
                            // On a child, move to its parent and collapse that
                            // section in the same keystroke (Zathura-style).
                            state.selected = parent_index;
                            if let Some(parent_row) = state.visible.get(parent_index).copied() {
                                if state.expanded.remove(&parent_row.node_id) {
                                    rebuild_outline_rows(outline, &mut state);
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
                        .and_then(|row| outline.nodes[row.node_id].destination);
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
            KeyCode::KeyI if self.control_pressed => {
                if self.jump_history_index < self.jump_history.len() {
                    self.jump_history_index += 1;
                    let page = self
                        .jump_history
                        .get(self.jump_history_index)
                        .copied()
                        .unwrap_or(self.jump_end_page);
                    self.change_page(page);
                }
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
            KeyCode::KeyO if self.control_pressed => {
                if self.jump_history_index > 0 {
                    if self.jump_history_index == self.jump_history.len() {
                        self.jump_end_page = self.page_index;
                    }
                    self.jump_history_index -= 1;
                    self.change_page(self.jump_history[self.jump_history_index]);
                }
            }
            KeyCode::KeyO => {
                if !self.initialize_outline(event_loop) {
                    return;
                }
                let outline = self.outline.as_ref().expect("outline was initialized");
                if outline.roots.is_empty() {
                    app_log!("minipdf: this PDF has no document outline");
                } else {
                    let state = OutlineState::at_page(
                        outline,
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
                self.control_pressed = modifiers.state().contains(ModifiersState::CONTROL);
            }
            WindowEvent::Focused(false) => {
                // Do not carry a half-entered command or hint sequence across focus changes.
                self.g_sequence_started = None;
                self.shift_pressed = false;
                self.control_pressed = false;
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
        if self.startup_warmup_queued {
            self.startup_warmup_queued = false;
            if !self.initialize_outline(event_loop) {
                return;
            }
            self.text_renderer.get_or_insert_with(TextRenderer::new);
        } else if (self.outline.is_none() || self.text_renderer.is_none())
            && !self.damage_history.is_empty()
        {
            // Give the event loop one nonblocking dispatch after presenting the
            // first frame, then warm up at its next idle opportunity.
            self.startup_warmup_queued = true;
            event_loop.set_control_flow(ControlFlow::Poll);
            return;
        }
        self.scan_search_chunk(event_loop);
    }
}

fn mode_from_hint_origin(origin: HintOrigin) -> UiMode {
    match origin {
        HintOrigin::Page => UiMode::Normal,
        HintOrigin::Outline(state) => UiMode::Outline(state),
    }
}

fn full_damage_rect(width: usize, height: usize) -> Result<BufferRect, Box<dyn Error>> {
    Ok(BufferRect {
        x: 0,
        y: 0,
        width: NonZeroU32::new(u32::try_from(width)?).ok_or("zero buffer width")?,
        height: NonZeroU32::new(u32::try_from(height)?).ok_or("zero buffer height")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
