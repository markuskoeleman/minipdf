use std::num::NonZeroU32;

use mupdf::{link::LinkDestination, Rect};
use softbuffer::Rect as BufferRect;
use winit::keyboard::KeyCode;

use super::{
    outline::OutlineState,
    page::{page_offset_for, restore_page_rect, PageBitmap},
    paint::{draw_text, fill_rect, restore_base_rect, text_width, TextRenderer},
};

// Keep this exact physical-key order for both page-link and outline hints.
const HINT_ALPHABET: &[u8] = b"jfdksla;ghrueiwovmcnxtyqpzb";
const KEY_COUNT: usize = HINT_ALPHABET.len();
pub(super) const MAX_HINT_TARGETS: usize = KEY_COUNT * KEY_COUNT;
const SAME_HAND_COST: usize = 4;
const SAME_FINGER_COST: usize = 8;
const FINGER_MOVEMENT_COST: usize = 4;
const MAX_PAIR_SCORE: usize =
    2 * (KEY_COUNT - 1) + SAME_HAND_COST + SAME_FINGER_COST + FINGER_MOVEMENT_COST;

static HINT_PAIRS: [[u8; 2]; MAX_HINT_TARGETS] = ranked_hint_pairs();

// Standard QWERTY finger positions. Left-hand fingers are numbered 0–3.
const fn finger(key: u8) -> usize {
    match key {
        b'q' | b'a' | b'z' => 0,
        b'w' | b's' | b'x' => 1,
        b'e' | b'd' | b'c' => 2,
        b'r' | b'f' | b'v' | b't' | b'g' | b'b' => 3,
        b'y' | b'h' | b'n' | b'u' | b'j' | b'm' => 4,
        b'i' | b'k' => 5,
        b'o' | b'l' => 6,
        b'p' | b';' => 7,
        _ => panic!("hint key has no assigned finger"),
    }
}

const fn pair_score(first: usize, second: usize) -> usize {
    let first_finger = finger(HINT_ALPHABET[first]);
    let second_finger = finger(HINT_ALPHABET[second]);
    let mut score = first + second;
    if (first_finger < 4) == (second_finger < 4) {
        score += SAME_HAND_COST;
    }
    if first_finger == second_finger {
        score += SAME_FINGER_COST;
        if first != second {
            score += FINGER_MOVEMENT_COST;
        }
    }
    score
}

const fn ranked_hint_pairs() -> [[u8; 2]; MAX_HINT_TARGETS] {
    let mut offsets = [0; MAX_PAIR_SCORE + 1];
    let mut index = 0;
    while index < MAX_HINT_TARGETS {
        offsets[pair_score(index / KEY_COUNT, index % KEY_COUNT)] += 1;
        index += 1;
    }

    // Turn the counts into write offsets, then fill in alphabet order to
    // preserve that order for pairs with the same score.
    let mut next_offset = 0;
    let mut score = 0;
    while score < offsets.len() {
        let count = offsets[score];
        offsets[score] = next_offset;
        next_offset += count;
        score += 1;
    }

    let mut pairs = [[0; 2]; MAX_HINT_TARGETS];
    index = 0;
    while index < MAX_HINT_TARGETS {
        let first = index / KEY_COUNT;
        let second = index % KEY_COUNT;
        let score = pair_score(first, second);
        pairs[offsets[score]] = [HINT_ALPHABET[first], HINT_ALPHABET[second]];
        offsets[score] += 1;
        index += 1;
    }
    pairs
}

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
    pub(super) label: &'static str,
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

pub(super) fn hint_label(index: usize, total: usize) -> &'static str {
    let bytes = if total <= KEY_COUNT {
        &HINT_ALPHABET[index..=index]
    } else {
        &HINT_PAIRS[index]
    };
    std::str::from_utf8(bytes).unwrap()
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
    footprints: &mut Vec<BufferRect>,
) {
    let mut tile = Vec::new();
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
            let label_width = text_width(renderer, target.label) + 14;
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
            let left = x.max(0) as usize;
            let top = y.max(0) as usize;
            let right = (x + label_width).clamp(0, buffer_width as i32) as usize;
            let bottom = (y + label_height).clamp(0, buffer_height as i32) as usize;
            if left >= right || top >= bottom {
                continue;
            }

            // Draw into an opaque tile so even a custom font's glyph overhangs
            // stay inside the rectangle we will submit and later restore.
            let width = label_width as usize;
            let height = label_height as usize;
            tile.resize(width * height, 0);
            draw_hint_tag(
                &mut tile,
                width,
                height,
                0,
                0,
                target.label,
                typed_prefix,
                renderer,
            );
            let source_x = (left as i32 - x) as usize;
            for row in top..bottom {
                let source_y = (row as i32 - y) as usize;
                let source_start = source_y * width + source_x;
                let destination_start = row * buffer_width + left;
                pixels[destination_start..destination_start + right - left]
                    .copy_from_slice(&tile[source_start..source_start + right - left]);
            }

            let rect = BufferRect {
                x: left as u32,
                y: top as u32,
                width: NonZeroU32::new((right - left) as u32).unwrap(),
                height: NonZeroU32::new((bottom - top) as u32).unwrap(),
            };
            if !footprints.iter().any(|old| {
                (old.x, old.y, old.width, old.height) == (rect.x, rect.y, rect.width, rect.height)
            }) {
                footprints.push(rect);
            }
        }
    }
}

pub(super) fn restore_page_hint_background(
    pixels: &mut [u32],
    buffer_width: usize,
    buffer_height: usize,
    current: &PageBitmap,
    companion: Option<&PageBitmap>,
    footprints: &[BufferRect],
    inverted: bool,
    background: u32,
) {
    let current_offset = page_offset_for(current, current, companion, buffer_width, buffer_height);
    let other = companion.map(|page| {
        let offset = page_offset_for(page, current, companion, buffer_width, buffer_height);
        (page, offset)
    });
    for &rect in footprints {
        restore_base_rect(pixels, buffer_width, buffer_height, rect, background);
        restore_page_rect(pixels, buffer_width, current, current_offset, rect, inverted);
        if let Some((page, offset)) = other {
            restore_page_rect(pixels, buffer_width, page, offset, rect, inverted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hint_labels_follow_the_requested_keyboard_order() {
        let expected = "jfdksla;ghrueiwovmcnxtyqpzb";
        let actual = (0..HINT_ALPHABET.len())
            .map(|index| hint_label(index, HINT_ALPHABET.len()))
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(actual, expected);
    }

    #[test]
    fn ranked_pairs_favor_home_row_rolls_and_hand_alternation() {
        let labels: Vec<_> = (0..KEY_COUNT + 1)
            .map(|index| hint_label(index, KEY_COUNT + 1))
            .collect();
        assert_eq!(&labels[..4], ["jf", "fj", "jd", "dj"]);
        assert!(labels.iter().any(|&label| label == "fd"));
        assert!(labels.iter().any(|&label| label == "jk"));
        assert!(!labels.iter().any(|&label| label == "ff" || label == "fg"));
    }

    #[test]
    fn all_supported_hint_pairs_are_unique() {
        let labels: std::collections::HashSet<_> = (0..MAX_HINT_TARGETS)
            .map(|index| hint_label(index, MAX_HINT_TARGETS))
            .collect();
        assert_eq!(labels.len(), MAX_HINT_TARGETS);
        assert!(labels.iter().all(|label| label.len() == 2));
    }
}
