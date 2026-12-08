use mupdf::{link::LinkDestination, Rect};
use winit::keyboard::KeyCode;

use super::{
    outline::OutlineState,
    page::{page_offset_for, PageBitmap},
    paint::{draw_text, fill_rect, text_width, TextRenderer},
};

// Keep this exact physical-key order for both page-link and outline hints.
// The semicolon key is intentionally included as the final label character.
const HINT_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm;";

#[derive(Clone, Copy)]
pub(super) struct PageLink {
    pub(super) bounds: Rect,
    pub(super) destination: LinkDestination,
}

#[derive(Clone, Copy)]
pub(super) enum HintAnchor {
    PageRect { page_index: usize, bounds: Rect },
    OutlineRow(usize),
}

#[derive(Clone)]
pub(super) struct HintTarget {
    pub(super) label: String,
    pub(super) destination: LinkDestination,
    pub(super) anchor: HintAnchor,
}

#[derive(Clone)]
pub(super) enum HintOrigin {
    Page,
    Outline(OutlineState),
}

pub(super) struct HintState {
    pub(super) open_new_instance: bool,
    pub(super) origin: HintOrigin,
    pub(super) typed: String,
    pub(super) targets: Vec<HintTarget>,
}

pub(super) fn hint_label(index: usize, total: usize) -> String {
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

pub(super) fn keycode_letter(key: KeyCode) -> Option<char> {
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

pub(super) fn draw_hint_tag(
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

pub(super) fn draw_page_hint_overlay(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_labels_follow_the_requested_keyboard_order() {
        let expected = "asdfghjklqwertyuiopzxcvbnm;";
        let actual = (0..HINT_ALPHABET.len())
            .map(|index| hint_label(index, HINT_ALPHABET.len()))
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(actual, expected);
    }
}
