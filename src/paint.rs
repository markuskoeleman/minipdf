use std::{collections::HashMap, fs, path::Path};

use font8x8::{BASIC_FONTS, UnicodeFonts};
use fontdue::{Font as RasterFont, FontSettings};
use softbuffer::Rect as BufferRect;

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
pub(super) struct TextRenderer {
    font: Option<RasterFont>,
    glyphs: HashMap<char, CachedGlyph>,
    font_size: f32,
    ascent: f32,
    pub(super) line_height: f32,
    pub(super) advance: f32,
}

impl TextRenderer {
    pub(super) fn new() -> Self {
        const FONT_CANDIDATES: &[&str] = &[
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/TTF/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
            "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
            "/usr/share/fonts/TTF/NotoSansMono-Regular.ttf",
            "/usr/share/fonts/opentype/nerd-fonts/JetBrainsMonoNerdFont-Regular.ttf",
        ];

        let configured_font = std::env::var_os("MINIPDF_FONT");
        let candidates = configured_font
            .as_deref()
            .map(Path::new)
            .into_iter()
            .chain(FONT_CANDIDATES.iter().map(Path::new));
        // The UI looks up individual Unicode characters in the font's cmap.
        // GSUB-only glyphs are unreachable through that lookup.
        let settings = FontSettings {
            load_substitutions: false,
            ..FontSettings::default()
        };

        let mut loaded_font = None;
        for path in candidates {
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            match RasterFont::from_bytes(bytes, settings) {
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
            let line_height = line.map(|metrics| metrics.new_line_size).unwrap_or(15.0);
            let advance = font.metrics('M', font_size).advance_width.max(1.0);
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

    pub(super) fn text_width(&self, text: &str) -> i32 {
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

pub(super) fn fill_rect(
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

pub(super) fn fill_rect_blended(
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

pub(super) fn draw_text(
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

pub(super) fn text_width(renderer: &TextRenderer, text: &str) -> i32 {
    renderer.text_width(text)
}

pub(super) fn restore_base_rect(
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
