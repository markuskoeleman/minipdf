use std::time::Duration;

use mupdf::Rect;

use super::{
    page::PageBitmap,
    paint::{draw_text, fill_rect, fill_rect_blended, TextRenderer},
};

// Search is opt-in. While it is active, scan a few milliseconds at a time so
// input and redraw events continue to be processed between page searches.
pub(super) const SEARCH_SCAN_BUDGET: Duration = Duration::from_millis(2);
pub(super) const SEARCH_SCAN_INTERVAL: Duration = Duration::from_millis(5);
pub(super) const SEARCH_MAX_HITS_PER_PAGE: u32 = 4096;
pub(super) const SEARCH_MAX_TOTAL_HITS: usize = 250_000;

pub(super) struct SearchPromptState {
    pub(super) query: String,
}

#[derive(Clone, Copy)]
pub(super) struct SearchMatch {
    pub(super) page_index: usize,
    pub(super) bounds: Rect,
}

pub(super) struct SearchState {
    pub(super) query: String,
    pub(super) matches: Vec<SearchMatch>,
    // Each page's matches occupy one contiguous range in `matches`. This keeps
    // painting a page proportional to the hits on that page, not the whole PDF.
    pub(super) page_ranges: Vec<Option<(usize, usize)>>,
    pub(super) start_page: usize,
    pub(super) scanned_pages: usize,
    pub(super) current_match: Option<usize>,
    pending_steps: i64,
    pub(super) complete: bool,
    pub(super) truncated: bool,
    pub(super) message: Option<String>,
}

impl SearchState {
    pub(super) fn new(query: String, start_page: usize, page_count: usize) -> Self {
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

    pub(super) fn move_by(&mut self, delta: i64) -> bool {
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
    pub(super) fn settle_pending_steps(&mut self) -> bool {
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

pub(super) fn draw_search_highlights(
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

pub(super) fn draw_search_prompt_overlay(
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

pub(super) fn draw_search_message_overlay(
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
