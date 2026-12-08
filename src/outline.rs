use std::{collections::HashSet, error::Error, num::NonZeroU32};

use mupdf::{link::LinkDestination, Outline as MuPdfOutline};
use softbuffer::Rect as BufferRect;

use super::{
    hints::{draw_hint_tag, HintAnchor, HintState},
    paint::{draw_text, fill_rect, text_width, TextRenderer},
};

const OUTLINE_MARGIN_X: usize = 40;
const OUTLINE_MARGIN_TOP: usize = 14;
const OUTLINE_MARGIN_RIGHT: usize = 12;
const OUTLINE_HEADER_HEIGHT: usize = 22;
const OUTLINE_ROW_HEIGHT: usize = 21;
const OUTLINE_INDENT_PX: usize = 18;
// The outline is an opaque view, not a translucent overlay over the PDF.
pub(super) const OUTLINE_BACKGROUND: u32 = 0x0000_0000;
// Reserve this column on every row so enabling hints never shifts titles.
const OUTLINE_HINT_GUTTER_PX: usize = 56;

// Outline entries live in a compact arena. Children and parents are node IDs,
// so moving through a large tree never clones titles or allocates path vectors.
pub(super) struct OutlineNode {
    title: String,
    pub(super) destination: Option<LinkDestination>,
    page_number: Option<usize>,
    page_label: Option<String>,
    pub(super) parent: Option<usize>,
    pub(super) children: Vec<usize>,
    depth: usize,
}

pub(super) struct OutlineData {
    pub(super) nodes: Vec<OutlineNode>,
    pub(super) roots: Vec<usize>,
}

#[derive(Clone, Copy)]
pub(super) struct VisibleOutlineEntry {
    pub(super) node_id: usize,
    pub(super) parent_visible: Option<usize>,
    depth: usize,
}

#[derive(Clone)]
pub(super) struct OutlineState {
    pub(super) selected: usize,
    pub(super) scroll_offset: usize,
    pub(super) expanded: HashSet<usize>,
    pub(super) visible: Vec<VisibleOutlineEntry>,
}

pub(super) fn convert_outline(nodes: Vec<MuPdfOutline>) -> OutlineData {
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
    pub(super) fn at_page(outline: &OutlineData, page_index: usize, window_height: usize) -> Self {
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

pub(super) fn rebuild_outline_rows(outline: &OutlineData, state: &mut OutlineState) {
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

pub(super) fn outline_rows_on_screen(window_height: usize) -> usize {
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

pub(super) fn ensure_outline_selection_visible(state: &mut OutlineState, window_height: usize) {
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

pub(super) fn outline_body_rect(width: usize, height: usize) -> Result<BufferRect, Box<dyn Error>> {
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

pub(super) fn outline_row_rect(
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

pub(super) fn draw_outline_overlay(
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

pub(super) fn draw_outline_body(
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

pub(super) fn draw_outline_row(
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
