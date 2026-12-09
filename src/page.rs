use std::error::Error;

use mupdf::{Colorspace, Device, Matrix, Page, Pixmap, Rect};
use softbuffer::Rect as BufferRect;

// Keep a small horizontal gutter, but let the rendered page use the full
// available height. The background stays black in both normal and inverted
// modes; inversion is applied only to pixels belonging to the PDF page.
const PAGE_MARGIN_X_PX: u32 = 28;
const PAGE_MARGIN_Y_PX: u32 = 0;
// Gap between facing pages in adaptive book view.
const BOOK_PAGE_GAP_PX: u32 = 28;

const RGB_INVERT_MASK: u32 = 0x00FF_FFFF;

// Auto-trim analysis is deliberately tiny: one grayscale preview whose longest
// side is at most 320 px. Only the resulting four page-space coordinates are
// cached; the preview pixmap is dropped immediately.
const CROP_ANALYSIS_MAX_SIDE: f32 = 320.0;
const CROP_BACKGROUND_DELTA: u8 = 12;
const CROP_PADDING_POINTS: f32 = 8.0;

pub(super) struct PageBitmap {
    pub(super) page: usize,
    pub(super) width: u32,
    pub(super) height: u32,
    // Keep MuPDF's pixel buffer and pack it directly into the window buffer.
    pixmap: Pixmap,
    stride: usize,
    components: usize,
    pub(super) bold_text: bool,
    pub(super) crop_enabled: bool,
    // Mapping from MuPDF page coordinates to this cached pixmap. These values
    // let link hints be painted after the page bitmap has been copied, without
    // rerendering or modifying the cached PDF pixels.
    pub(super) scale: f32,
    fit: PageFit,
    pub(super) page_to_bitmap_x: f32,
    pub(super) page_to_bitmap_y: f32,
}

impl PageBitmap {
    pub(super) fn matches_view(
        &self,
        page: usize,
        width: u32,
        height: u32,
        bold: bool,
        crop: bool,
    ) -> bool {
        self.page == page
            && self.bold_text == bold
            && self.crop_enabled == crop
            // A resize may change only the margins around this pixmap.
            && self.fit.scale(width, height) == Some(self.scale)
    }
}

#[derive(Clone, Copy)]
pub(super) struct PageFit {
    bounds: Rect,
    cropped: bool,
}

impl PageFit {
    pub(super) fn new(page: Rect, crop: Option<Rect>) -> Self {
        if let Some(bounds) = crop.filter(|crop| {
            (crop.x0 - page.x0).abs() > 0.01
                || (crop.y0 - page.y0).abs() > 0.01
                || (crop.x1 - page.x1).abs() > 0.01
                || (crop.y1 - page.y1).abs() > 0.01
        }) {
            Self {
                bounds,
                cropped: true,
            }
        } else {
            Self {
                bounds: page,
                cropped: false,
            }
        }
    }

    fn scale(self, viewport_width: u32, viewport_height: u32) -> Option<f32> {
        let width = self.bounds.width();
        let height = self.bounds.height();
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return None;
        }
        let available_width = viewport_width.saturating_sub(PAGE_MARGIN_X_PX * 2).max(1) as f32;
        let available_height = viewport_height.saturating_sub(PAGE_MARGIN_Y_PX * 2).max(1) as f32;
        let scale = (available_width / width).min(available_height / height);
        (scale.is_finite() && scale > 0.0).then_some(scale)
    }

    fn transform(self, scale: f32) -> Matrix {
        let mut ctm = Matrix::new_scale(scale, scale);
        if self.cropped {
            ctm.pre_translate(-self.bounds.x0, -self.bounds.y0);
        }
        ctm
    }

    pub(super) fn dimensions(
        self,
        viewport_width: u32,
        viewport_height: u32,
    ) -> Option<(u32, u32)> {
        let scale = self.scale(viewport_width, viewport_height)?;
        let bounds = self.bounds.transform(&self.transform(scale)).round();
        let width = u32::try_from(bounds.x1.checked_sub(bounds.x0)?).ok()?;
        let height = u32::try_from(bounds.y1.checked_sub(bounds.y0)?).ok()?;
        (width > 0 && height > 0).then_some((width, height))
    }
}

/// Estimate the printed-content rectangle from a tiny grayscale page render.
/// This is designed for ordinary white-page textbook PDFs, not arbitrary
/// document segmentation: content is simply anything visibly darker than the
/// page background. The analysis bitmap is at most 320 px on its longest side
/// and is dropped as soon as the four page-space bounds have been calculated.
pub(super) fn detect_content_bounds(page: &Page, page_bounds: Rect) -> Result<Rect, Box<dyn Error>> {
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
    let mut min_row = None;
    let mut max_row = 0;
    let mut column_ink = vec![0_u32; width];
    for (y, row) in samples.chunks_exact(stride).take(height).enumerate() {
        let mut row_ink = 0_u32;
        for (&sample, column) in row[..width].iter().zip(&mut column_ink) {
            let ink = u32::from(sample < ink_threshold);
            row_ink += ink;
            *column += ink;
        }
        if row_ink >= 2 {
            min_row.get_or_insert(y);
            max_row = y;
        }
    }

    let Some(min_row) = min_row else {
        return Ok(page_bounds);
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

pub(super) fn render_page(
    page: &Page,
    fit: PageFit,
    page_index: usize,
    viewport_width: u32,
    viewport_height: u32,
    crop_enabled: bool,
    bold_text: bool,
) -> Result<PageBitmap, Box<dyn Error>> {
    let scale = fit
        .scale(viewport_width, viewport_height)
        .ok_or("invalid page render scale")?;
    let ctm = fit.transform(scale);
    let colorspace = Colorspace::device_rgb();
    let device_bounds = fit.bounds.transform(&ctm).round();
    // When cropped, ctm.pre_translate shifts the crop rectangle to the pixmap
    // origin. Otherwise MuPDF uses the transformed page bounds as the pixmap
    // origin. Keep the final page-to-pixmap offset for post-render link hints.
    let page_to_bitmap_x = ctm.e - device_bounds.x0 as f32;
    let page_to_bitmap_y = ctm.f - device_bounds.y0 as f32;

    // Synthetic bold no longer needs a custom rendering device. Once the
    // page's fonts are marked, use MuPDF's ordinary native page-to-pixmap path.
    let pixmap = if fit.cropped {
        // Allocate only the cropped area and let the draw device clip to it.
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
    let stride = usize::try_from(pixmap.stride())?;
    let components = usize::from(pixmap.n());
    if components < 3 {
        return Err(format!("expected RGB pixmap, got {components} components").into());
    }

    let row_bytes = (width as usize)
        .checked_mul(components)
        .ok_or("pixmap row dimensions overflow")?;
    let expected_len = stride
        .checked_mul(height as usize)
        .ok_or("pixmap dimensions overflow")?;
    if stride < row_bytes || pixmap.samples().len() < expected_len {
        return Err("MuPDF returned an incomplete pixmap".into());
    }

    Ok(PageBitmap {
        page: page_index,
        width,
        height,
        pixmap,
        stride,
        components,
        bold_text,
        crop_enabled,
        scale,
        fit,
        page_to_bitmap_x,
        page_to_bitmap_y,
    })
}

pub(super) fn book_companion_page_index(page_index: usize, page_count: usize) -> Option<usize> {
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

pub(super) fn spread_dimensions_fit(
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

pub(super) fn spread_bitmaps_fit(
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

pub(super) fn next_spread_page(page_index: usize, page_count: usize) -> usize {
    let next_spread_start = (page_index / 2) * 2 + 2;
    if next_spread_start < page_count {
        next_spread_start
    } else {
        page_index
    }
}

pub(super) fn previous_spread_page(page_index: usize) -> usize {
    let current_spread_start = (page_index / 2) * 2;
    if current_spread_start >= 2 {
        current_spread_start - 2
    } else {
        page_index
    }
}

pub(super) fn page_offset_for(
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

pub(super) fn blit_page_at(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    cached: &PageBitmap,
    offset_x: usize,
    offset_y: usize,
    inverted: bool,
) {
    if offset_x >= buffer_width || offset_y >= buffer_height {
        return;
    }
    let copy_width = (cached.width as usize).min(buffer_width - offset_x);
    let copy_height = (cached.height as usize).min(buffer_height - offset_y);
    if copy_width == 0 || copy_height == 0 {
        return;
    }

    let invert_mask = if inverted { RGB_INVERT_MASK } else { 0 };
    let samples = cached.pixmap.samples();
    let copy_bytes = copy_width * cached.components;
    let destination = &mut pixels[offset_y * buffer_width..(offset_y + copy_height) * buffer_width];
    let source_rows = samples.chunks_exact(cached.stride);
    for (row, source) in destination.chunks_exact_mut(buffer_width).zip(source_rows) {
        let target = &mut row[offset_x..offset_x + copy_width];
        let source = &source[..copy_bytes];
        pack_rgb_row(target, source, cached.components, invert_mask);
    }
}

pub(super) fn clear_page_margins(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    page: &PageBitmap,
    offset: (usize, usize),
    background: u32,
) {
    let left = offset.0.min(buffer_width);
    let top = offset.1.min(buffer_height);
    let right = (left + page.width as usize).min(buffer_width);
    let bottom = (top + page.height as usize).min(buffer_height);

    // The following blit overwrites every pixel inside the page. Clear only
    // the margins so a page turn writes those interior pixels once.
    let (above, remaining) = pixels.split_at_mut(top * buffer_width);
    let (middle, below) = remaining.split_at_mut((bottom - top) * buffer_width);
    above.fill(background);
    below.fill(background);
    for row in middle.chunks_exact_mut(buffer_width) {
        row[..left].fill(background);
        row[right..].fill(background);
    }
}

pub(super) fn clear_spread_margins(
    pixels: &mut [u32],
    buffer_width: usize,
    current: (&PageBitmap, (usize, usize)),
    companion: (&PageBitmap, (usize, usize)),
    background: u32,
) {
    let (left, right) = if current.0.page <= companion.0.page {
        (current, companion)
    } else {
        (companion, current)
    };
    let ((left_page, (left_x, left_y)), (right_page, (right_x, right_y))) = (left, right);
    let left_end = left_x + left_page.width as usize;
    let right_end = right_x + right_page.width as usize;
    debug_assert!(left_end <= right_x && right_end <= buffer_width);
    let left_rows = left_y..left_y + left_page.height as usize;
    let right_rows = right_y..right_y + right_page.height as usize;

    for (y, row) in pixels.chunks_exact_mut(buffer_width).enumerate() {
        let (left_start, left_end) = if left_rows.contains(&y) {
            (left_x, left_end)
        } else {
            (right_x, right_x)
        };
        let right_end = if right_rows.contains(&y) {
            right_end
        } else {
            right_x
        };
        row[..left_start].fill(background);
        row[left_end..right_x].fill(background);
        row[right_end..].fill(background);
    }
}

pub(super) fn restore_page_rect(
    pixels: &mut [u32],
    buffer_width: usize,
    page: &PageBitmap,
    offset: (usize, usize),
    rect: BufferRect,
    inverted: bool,
) {
    let (page_x, page_y) = offset;
    let x = page_x.max(rect.x as usize);
    let y = page_y.max(rect.y as usize);
    let right = (page_x + page.width as usize).min(rect.x as usize + rect.width.get() as usize);
    let bottom = (page_y + page.height as usize).min(rect.y as usize + rect.height.get() as usize);
    if x >= right || y >= bottom {
        return;
    }
    let invert_mask = if inverted { RGB_INVERT_MASK } else { 0 };
    let samples = page.pixmap.samples();
    let source_start = (x - page_x) * page.components;
    let source_end = (right - page_x) * page.components;
    for row in y..bottom {
        let source_row = (row - page_y) * page.stride;
        let source = &samples[source_row + source_start..source_row + source_end];
        let target = &mut pixels[row * buffer_width + x..row * buffer_width + right];
        pack_rgb_row(target, source, page.components, invert_mask);
    }
}

#[inline]
fn pack_rgb_row(target: &mut [u32], source: &[u8], components: usize, invert_mask: u32) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if components == 3 && target.len() >= 16 && std::is_x86_feature_detected!("ssse3") {
        // SAFETY: SSSE3 is available. The vector loop works on complete
        // chunks of both slices and the scalar loop handles the remainder.
        unsafe { pack_rgb_row_ssse3(target, source, invert_mask) };
        return;
    }
    if components == 3 {
        pack_rgb_row_scalar(target, source.chunks_exact(3), invert_mask);
    } else {
        pack_rgb_row_scalar(target, source.chunks_exact(components), invert_mask);
    }
}

#[inline]
fn pack_rgb_row_scalar(
    target: &mut [u32],
    source: std::slice::ChunksExact<'_, u8>,
    invert_mask: u32,
) {
    for (pixel, rgb) in target.iter_mut().zip(source) {
        let packed = (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]);
        *pixel = packed ^ invert_mask;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn pack_rgb_row_ssse3(target: &mut [u32], source: &[u8], invert_mask: u32) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let shuffle = _mm_setr_epi8(2, 1, 0, -1, 5, 4, 3, -1, 8, 7, 6, -1, 11, 10, 9, -1);
    let invert = _mm_set1_epi32(invert_mask as i32);
    let blocks = (target.len() / 16).min(source.len() / 48);
    for (pixels, rgb) in target.chunks_exact_mut(16).zip(source.chunks_exact(48)) {
        // Read exactly 48 input bytes. Align windows at bytes 0, 12, 24
        // and 36, then shuffle each group of four RGB triples into BGR0.
        let input = rgb.as_ptr();
        let output = pixels.as_mut_ptr().cast::<__m128i>();
        unsafe {
            let first = _mm_loadu_si128(input.cast());
            let middle = _mm_loadu_si128(input.add(16).cast());
            let last = _mm_loadu_si128(input.add(32).cast());
            let groups = [
                first,
                _mm_alignr_epi8::<12>(middle, first),
                _mm_alignr_epi8::<8>(last, middle),
                _mm_srli_si128::<4>(last),
            ];
            for (index, group) in groups.into_iter().enumerate() {
                let packed = _mm_shuffle_epi8(group, shuffle);
                _mm_storeu_si128(output.add(index), _mm_xor_si128(packed, invert));
            }
        }
    }
    pack_rgb_row_scalar(
        &mut target[blocks * 16..],
        source[blocks * 48..].chunks_exact(3),
        invert_mask,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_packing_writes_only_the_destination_pixels() {
        let samples = [0x12, 0x34, 0x56, 0xFF, 0xFF, 0xFF];
        let mut pixels = [0];
        pack_rgb_row(&mut pixels, &samples, 3, 0);
        assert_eq!(pixels, [0x0012_3456]);
    }

    #[test]
    fn rgb_packing_ignores_extra_components() {
        let samples = [0x12, 0x34, 0x56, 0xFF, 0x78, 0x9A, 0xBC, 0xFF];
        let mut pixels = [0; 2];
        pack_rgb_row(&mut pixels, &samples, 4, 0);
        assert_eq!(pixels, [0x0012_3456, 0x0078_9ABC]);
    }

    #[test]
    fn rgb_packing_matches_scalar_for_unaligned_rows_and_vector_tails() {
        let samples: Vec<u8> = (0..160).map(|i| (i * 43) as u8).collect();
        for width in 0..=50 {
            let row = &samples[1..1 + width * 3];
            for mask in [0, RGB_INVERT_MASK] {
                let mut expected = vec![u32::MAX; width + 2];
                pack_rgb_row_scalar(&mut expected[1..=width], row.chunks_exact(3), mask);
                let mut actual = vec![u32::MAX; width + 2];
                pack_rgb_row(&mut actual[1..=width], row, 3, mask);
                assert_eq!(actual, expected, "width {width}, mask {mask:#x}");
            }
        }
    }

    #[test]
    fn empty_pixmap_leaves_the_window_buffer_alone() {
        let page = test_page_bitmap(0, 0, 2, &[]);
        let mut pixels = [0x0012_3456];
        blit_page_at(&mut pixels, 1, 1, &page, 0, 0, false);
        assert_eq!(pixels, [0x0012_3456]);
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

        let current_fit = PageFit::new(current_bounds, None);
        let companion_fit = PageFit::new(current_bounds, Some(companion_bounds));
        let (current_width, current_height) = current_fit
            .dimensions(viewport_width, viewport_height)
            .expect("current page should have valid fitted dimensions");
        let (companion_width, companion_height) = companion_fit
            .dimensions(viewport_width, viewport_height)
            .expect("cropped companion should have valid fitted dimensions");
        let companion_scale = companion_fit
            .scale(viewport_width, viewport_height)
            .unwrap();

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

    fn test_page_bitmap(page: usize, width: u32, height: u32, samples: &[u8]) -> PageBitmap {
        let mut pixmap = Pixmap::new_with_w_h(
            &Colorspace::device_rgb(),
            width as i32,
            height as i32,
            false,
        )
        .unwrap();
        pixmap.samples_mut().copy_from_slice(samples);
        PageBitmap {
            page,
            width,
            height,
            stride: usize::try_from(pixmap.stride()).unwrap(),
            components: usize::from(pixmap.n()),
            pixmap,
            bold_text: false,
            crop_enabled: false,
            scale: 1.0,
            fit: PageFit::new(Rect::new(0.0, 0.0, width as f32, height as f32), None),
            page_to_bitmap_x: 0.0,
            page_to_bitmap_y: 0.0,
        }
    }

    #[test]
    fn page_pixmap_reuse_requires_the_same_render_scale_and_options() {
        let mut page = test_page_bitmap(2, 2, 2, &[0; 12]);
        page.fit = PageFit::new(
            Rect::new(0.0, 0.0, 2.0, 3.0),
            Some(Rect::new(0.0, 1.0, 2.0, 3.0)),
        );
        page.crop_enabled = true;
        assert!(page.matches_view(2, 60, 2, false, true));
        assert!(!page.matches_view(2, 60, 3, false, true));
        assert!(!page.matches_view(2, 57, 2, false, true));
        assert!(!page.matches_view(2, 60, 2, true, true));
        assert!(!page.matches_view(2, 60, 2, false, false));
        assert!(!page.matches_view(3, 60, 2, false, true));
    }

    #[test]
    fn page_blit_clips_each_row_to_the_window() {
        let samples = [
            0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC,
            0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44,
        ];
        let page = test_page_bitmap(0, 2, 2, &samples);
        let mut pixels = [0; 6];
        blit_page_at(&mut pixels, 2, 3, &page, 1, 1, false);
        assert_eq!(pixels, [0, 0, 0, 0x0012_3456, 0, 0x00DE_F011]);
        blit_page_at(&mut pixels[..4], 2, 2, &page, 1, 1, true);
        assert_eq!(pixels[3], 0x00ED_CBA9);
    }

    #[test]
    fn restoring_a_hint_only_packs_pixels_inside_its_page_intersection() {
        let samples = [
            0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11, 0x22, 0x33, 0x44,
        ];
        let page = test_page_bitmap(0, 2, 2, &samples);
        let mut pixels = [0; 16];
        let rect = BufferRect {
            x: 2,
            y: 2,
            width: std::num::NonZeroU32::new(2).unwrap(),
            height: std::num::NonZeroU32::new(1).unwrap(),
        };
        restore_page_rect(&mut pixels, 4, &page, (1, 1), rect, true);
        let mut expected = [0; 16];
        expected[10] = 0x00DD_CCBB;
        assert_eq!(pixels, expected);
    }

    #[test]
    fn clearing_page_margins_leaves_all_page_pixels_for_the_blit() {
        let page = test_page_bitmap(0, 2, 1, &[0; 6]);
        let mut pixels = [1; 16];
        clear_page_margins(&mut pixels, 4, 4, &page, (1, 2), 0);
        assert_eq!(pixels, [0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn book_view_blits_both_pages_with_the_requested_inversion() {
        let left = test_page_bitmap(0, 1, 1, &[0x12, 0x34, 0x56]);
        let right = test_page_bitmap(1, 1, 1, &[0x78, 0x9A, 0xBC]);
        let mut buffer = [0; 32];
        let width = buffer.len();
        let (left_x, left_y) = page_offset_for(&left, &right, Some(&left), width, 1);
        let (right_x, right_y) = page_offset_for(&right, &right, Some(&left), width, 1);
        for inverted in [false, true, false] {
            blit_page_at(&mut buffer, width, 1, &left, left_x, left_y, inverted);
            blit_page_at(&mut buffer, width, 1, &right, right_x, right_y, inverted);
            let mask = if inverted { RGB_INVERT_MASK } else { 0 };
            assert_eq!(buffer[1], 0x0012_3456 ^ mask);
            assert_eq!(buffer[30], 0x0078_9ABC ^ mask);
            assert_eq!(buffer[2..30], [0; 28]);
        }
    }

    #[test]
    fn clearing_spread_margins_preserves_both_pages_at_different_heights() {
        let left = test_page_bitmap(0, 2, 1, &[0; 6]);
        let right = test_page_bitmap(1, 1, 3, &[0; 9]);
        let mut buffer = [1; 28];
        clear_spread_margins(&mut buffer, 7, (&right, (5, 0)), (&left, (1, 1)), 0);
        assert_eq!(
            buffer,
            [0, 0, 0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0,]
        );
    }
}
