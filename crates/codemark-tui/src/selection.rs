//! Mouse drag selection with copy-on-release.
//!
//! The TUI captures the mouse (for clicks and wheel scrolling), which disables
//! the terminal's own text selection. This module brings it back on top of the
//! rendered frame: press and drag selects text, release copies it.
//!
//! It works purely on the last rendered [`Buffer`], so every pane, dialog and
//! overlay is selectable without reporting its layout. A selection stays inside
//! the bordered box it started in: the bounds are found by scanning from the
//! press point out to the nearest box-drawing borders. Like a terminal, the
//! selection is linear — the first row from the anchor, whole rows in between,
//! the last row up to the cursor.
//!
//! A pane whose box holds chrome beside its content (the code preview's line
//! number gutter) registers its area and its content area while rendering
//! with [`register_content_region`]. A drag that starts anywhere in that pane
//! uses the content area as its bounds — no border scan, so marks drawn in the
//! chrome (the gutter's `┃` range sign looks like a border) can't shrink it —
//! and a press on the chrome left of the content snaps to its first column.

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

/// A pane's area and the selectable content inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRegion {
    pub pane: Rect,
    pub content: Rect,
}

thread_local! {
    /// Content regions registered by the frame being drawn (see
    /// [`register_content_region`]). Rendering and event handling share the
    /// UI thread, so the last frame's regions are what the selector sees.
    static CONTENT_REGIONS: std::cell::RefCell<Vec<ContentRegion>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Forget the previous frame's content regions. Call before drawing a frame.
pub fn begin_frame() {
    CONTENT_REGIONS.with(|r| r.borrow_mut().clear());
}

/// Mark `content` as the selectable part of `pane` (the area inside the
/// pane's borders), excluding chrome the pane draws there, e.g. a line number
/// gutter. Call from `render`.
pub fn register_content_region(pane: Rect, content: Rect) {
    if !pane.is_empty() && !content.is_empty() {
        CONTENT_REGIONS.with(|r| r.borrow_mut().push(ContentRegion { pane, content }));
    }
}

fn content_regions() -> Vec<ContentRegion> {
    CONTENT_REGIONS.with(|r| r.borrow().clone())
}

/// Where a drag from `anchor` may select: the registered content of the pane
/// under it, else the bordered box around it. The anchor snaps right past
/// chrome left of the content. `None` when nothing is selectable there (a
/// border, or chrome right of the content).
fn selection_bounds(
    frame: &Buffer,
    anchor: Position,
    regions: &[ContentRegion],
) -> Option<(Rect, Position)> {
    match regions.iter().rev().find(|r| r.pane.contains(anchor)) {
        Some(ContentRegion { content, .. }) => {
            let row_inside = anchor.y >= content.top() && anchor.y < content.bottom();
            (row_inside && anchor.x < content.right())
                .then(|| (*content, Position::new(anchor.x.max(content.x), anchor.y)))
        }
        None => find_bounds(frame, anchor).map(|bounds| (bounds, anchor)),
    }
}

/// Characters that draw a vertical box edge (light, heavy, double, dashed,
/// and the side junctions a split divider uses).
const VERTICAL: &[&str] =
    &["│", "┃", "║", "╎", "╏", "┆", "┇", "┊", "┋", "├", "┤", "┣", "┫", "╟", "╢", "╠", "╣"];

/// Characters that draw a horizontal box edge, including corners and junctions.
const HORIZONTAL: &[&str] = &[
    "─", "━", "═", "╌", "╍", "┄", "┅", "┈", "┉", "╭", "╮", "╰", "╯", "┌", "┐", "└", "┘", "┏", "┓",
    "┗", "┛", "╔", "╗", "╚", "╝", "┬", "┴", "┳", "┻", "┼", "╋", "╴", "╶", "╸", "╺",
];

fn is_vertical(symbol: &str) -> bool {
    VERTICAL.contains(&symbol)
}

fn is_horizontal(symbol: &str) -> bool {
    HORIZONTAL.contains(&symbol)
}

fn is_border(symbol: &str) -> bool {
    is_vertical(symbol) || is_horizontal(symbol)
}

/// A selection in screen coordinates. `anchor` is where the drag started,
/// `head` where the pointer is now (clamped to `bounds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Position,
    pub head: Position,
    pub bounds: Rect,
}

impl Selection {
    /// `(start, end)` in reading order, both inclusive.
    fn ordered(&self) -> (Position, Position) {
        let (a, h) = (self.anchor, self.head);
        if (a.y, a.x) <= (h.y, h.x) { (a, h) } else { (h, a) }
    }

    /// The inclusive column range selected on `row`, or `None` when the row is
    /// outside the selection.
    fn columns(&self, row: u16) -> Option<(u16, u16)> {
        let (start, end) = self.ordered();
        if row < start.y || row > end.y {
            return None;
        }
        let left = if row == start.y { start.x } else { self.bounds.left() };
        let right = if row == end.y { end.x } else { self.bounds.right().saturating_sub(1) };
        Some((left, right))
    }
}

/// What the caller should do with a mouse event after the selector saw it.
#[derive(Debug, PartialEq, Eq)]
pub enum MouseOutcome {
    /// Not a selection gesture: route the event as usual.
    PassThrough,
    /// Part of a drag: swallow it (the frame needs a redraw).
    Consumed,
    /// A drag ended: copy this text. The event is consumed.
    Copy(String),
}

/// Tracks the press → drag → release gesture across mouse events.
#[derive(Debug, Default)]
pub struct MouseSelector {
    /// Where the left button went down, while it is held.
    press: Option<Position>,
    /// Whether the current press has turned into a drag.
    dragging: bool,
    /// The current (or last finished) selection, painted until cleared.
    selection: Option<Selection>,
}

impl MouseSelector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The selection to paint, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    /// Drop the painted selection (a key press or resize makes it stale).
    /// Returns whether there was one.
    pub fn clear(&mut self) -> bool {
        self.press = None;
        self.dragging = false;
        self.selection.take().is_some()
    }

    /// Feed a mouse event. `frame` is the last rendered frame (without the
    /// selection highlight), used to find bounds and read the text.
    pub fn handle(&mut self, mouse: &MouseEvent, frame: &Buffer) -> MouseOutcome {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A new press replaces any painted selection; the click itself
                // still reaches the layout (row selection, focus, tabs).
                self.selection = None;
                self.dragging = false;
                self.press = Some(pos);
                MouseOutcome::PassThrough
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(anchor) = self.press else { return MouseOutcome::PassThrough };
                if !self.dragging {
                    let Some((bounds, anchor)) =
                        selection_bounds(frame, anchor, &content_regions())
                    else {
                        // Pressed on a border, outside the frame or on chrome
                        // past the content: nothing to select.
                        return MouseOutcome::Consumed;
                    };
                    tracing::debug!(
                        target: "codemark::clipboard",
                        ?anchor,
                        ?bounds,
                        "mouse selection started"
                    );
                    self.dragging = true;
                    self.selection = Some(Selection { anchor, head: anchor, bounds });
                }
                if let Some(sel) = self.selection.as_mut() {
                    sel.head = clamp_to(sel.bounds, pos);
                }
                MouseOutcome::Consumed
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.press = None;
                if !std::mem::take(&mut self.dragging) {
                    return MouseOutcome::PassThrough;
                }
                let Some(sel) = self.selection else { return MouseOutcome::Consumed };
                let text = extract_text(frame, &sel);
                tracing::debug!(
                    target: "codemark::clipboard",
                    chars = text.chars().count(),
                    "mouse selection finished"
                );
                if text.is_empty() { MouseOutcome::Consumed } else { MouseOutcome::Copy(text) }
            }
            _ => MouseOutcome::PassThrough,
        }
    }
}

fn clamp_to(bounds: Rect, pos: Position) -> Position {
    Position::new(
        pos.x.clamp(bounds.left(), bounds.right().saturating_sub(1)),
        pos.y.clamp(bounds.top(), bounds.bottom().saturating_sub(1)),
    )
}

fn symbol_at(buf: &Buffer, x: u16, y: u16) -> &str {
    buf.cell((x, y)).map_or(" ", |c| c.symbol())
}

/// The content box around `pos`: bounded by the nearest box-drawing borders,
/// or the whole frame where there are none. `None` when `pos` is outside the
/// frame or on a border itself.
pub fn find_bounds(buf: &Buffer, pos: Position) -> Option<Rect> {
    let area = buf.area;
    if !area.contains(pos) || is_border(symbol_at(buf, pos.x, pos.y)) {
        return None;
    }
    let (x, y) = (pos.x, pos.y);

    let left_border = (area.left()..x).rev().find(|&cx| is_vertical(symbol_at(buf, cx, y)));
    let right_border = (x + 1..area.right()).find(|&cx| is_vertical(symbol_at(buf, cx, y)));
    let left = left_border.map_or(area.left(), |b| b + 1);
    let right = right_border.unwrap_or(area.right()); // exclusive

    // Follow a side border up/down to its corners: the first cell that is no
    // longer a vertical edge is the box's top/bottom edge. Without a side
    // border, look straight up/down from the press point for an edge line.
    let (top, bottom) = match left_border.or(right_border) {
        Some(col) => {
            let top = (area.top()..y)
                .rev()
                .find(|&cy| !is_vertical(symbol_at(buf, col, cy)))
                .map_or(area.top(), |b| b + 1);
            let bottom = (y + 1..area.bottom())
                .find(|&cy| !is_vertical(symbol_at(buf, col, cy)))
                .unwrap_or(area.bottom());
            (top, bottom)
        }
        None => {
            let top = (area.top()..y)
                .rev()
                .find(|&cy| is_horizontal(symbol_at(buf, x, cy)))
                .map_or(area.top(), |b| b + 1);
            let bottom = (y + 1..area.bottom())
                .find(|&cy| is_horizontal(symbol_at(buf, x, cy)))
                .unwrap_or(area.bottom());
            (top, bottom)
        }
    };
    let rect = Rect::new(left, top, right.saturating_sub(left), bottom.saturating_sub(top));
    (!rect.is_empty()).then_some(rect)
}

/// The selected text, cleaned up for pasting:
///
/// - trailing spaces trimmed on every row, blank rows dropped at both ends;
/// - a single row is trimmed on both sides (drag over a flag name → the name);
/// - several rows lose only their common indentation, keeping relative
///   indentation (code, nested lists).
pub fn extract_text(buf: &Buffer, sel: &Selection) -> String {
    let (start, end) = sel.ordered();
    // Each row with its starting column offset inside the bounds: the first
    // row usually starts mid-line, so its own indentation is off-screen.
    let mut rows: Vec<(usize, String)> = Vec::new();
    for y in start.y..=end.y {
        let Some((left, right)) = sel.columns(y) else { continue };
        let mut row = String::new();
        let mut x = left;
        while x <= right {
            let symbol = symbol_at(buf, x, y);
            // The scrollbar thumb is chrome, not content.
            row.push_str(if symbol == crate::component::SCROLLBAR_THUMB { " " } else { symbol });
            // A wide glyph covers the cells after it; ratatui leaves them blank.
            x += symbol.width().max(1) as u16;
        }
        let offset = usize::from(left.saturating_sub(sel.bounds.left()));
        rows.push((offset, row.trim_end().to_string()));
    }

    while rows.first().is_some_and(|(_, r)| r.is_empty()) {
        rows.remove(0);
    }
    while rows.last().is_some_and(|(_, r)| r.is_empty()) {
        rows.pop();
    }
    let leading = |r: &str| r.len() - r.trim_start_matches(' ').len();
    match rows.len() {
        0 => String::new(),
        1 => rows[0].1.trim().to_string(),
        _ => {
            // Common indentation, measured from the bounds' left edge.
            let indent = rows
                .iter()
                .filter(|(_, r)| !r.is_empty())
                .map(|(offset, r)| offset + leading(r))
                .min()
                .unwrap_or(0);
            rows.iter()
                .map(|(offset, r)| {
                    let strip = indent.saturating_sub(*offset).min(leading(r));
                    &r[strip..]
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

/// Paint `sel` onto `buf` by toggling reverse video, so it shows on
/// highlighted rows too.
pub fn apply_highlight(buf: &mut Buffer, sel: &Selection) {
    let (start, end) = sel.ordered();
    for y in start.y..=end.y {
        let Some((left, right)) = sel.columns(y) else { continue };
        for x in left..=right {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.modifier.toggle(Modifier::REVERSED);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    /// Two side-by-side rounded boxes with content, plus a status row.
    fn frame() -> Buffer {
        Buffer::with_lines([
            "╭──────────╮╭─────────╮",
            "│  alpha   ││ left    │",
            "│  beta    ││ right   │",
            "│    gamma ││         │",
            "╰──────────╯╰─────────╯",
            "status bar text        ",
        ])
    }

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
        MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }
    }

    fn sel(anchor: (u16, u16), head: (u16, u16), buf: &Buffer) -> Selection {
        let anchor = Position::new(anchor.0, anchor.1);
        let bounds = find_bounds(buf, anchor).expect("bounds");
        Selection { anchor, head: clamp_to(bounds, Position::new(head.0, head.1)), bounds }
    }

    #[test]
    fn bounds_stop_at_the_enclosing_box() {
        let buf = frame();
        assert_eq!(find_bounds(&buf, Position::new(3, 2)), Some(Rect::new(1, 1, 10, 3)));
        assert_eq!(find_bounds(&buf, Position::new(15, 1)), Some(Rect::new(13, 1, 9, 3)));
    }

    #[test]
    fn bounds_without_borders_span_the_open_region() {
        let buf = frame();
        assert_eq!(find_bounds(&buf, Position::new(3, 5)), Some(Rect::new(0, 5, 23, 1)));
    }

    #[test]
    fn no_bounds_on_a_border() {
        let buf = frame();
        assert_eq!(find_bounds(&buf, Position::new(0, 2)), None);
        assert_eq!(find_bounds(&buf, Position::new(4, 0)), None);
    }

    #[test]
    fn single_row_is_fully_trimmed() {
        let buf = frame();
        assert_eq!(extract_text(&buf, &sel((1, 1), (10, 1), &buf)), "alpha");
    }

    #[test]
    fn multi_row_keeps_relative_indentation() {
        let buf = frame();
        // From the start of "alpha" down to the end of "gamma".
        assert_eq!(extract_text(&buf, &sel((3, 1), (10, 3), &buf)), "alpha\nbeta\n  gamma");
    }

    #[test]
    fn selection_does_not_spill_into_the_neighbor_pane() {
        let buf = frame();
        // Dragging far right is clamped to the left box.
        assert_eq!(extract_text(&buf, &sel((3, 1), (22, 2), &buf)), "alpha\nbeta");
    }

    #[test]
    fn reverse_drag_reads_in_order() {
        let buf = frame();
        assert_eq!(extract_text(&buf, &sel((7, 2), (3, 1), &buf)), "alpha\nbeta");
    }

    #[test]
    fn blank_edge_rows_are_dropped() {
        let buf = frame();
        assert_eq!(extract_text(&buf, &sel((13, 2), (21, 3), &buf)), "right");
    }

    #[test]
    fn wide_glyphs_are_not_followed_by_padding() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        buf.set_string(0, 0, "a🔗b", ratatui::style::Style::default());
        let s =
            Selection { anchor: Position::new(0, 0), head: Position::new(7, 0), bounds: buf.area };
        assert_eq!(extract_text(&buf, &s), "a🔗b");
    }

    #[test]
    fn highlight_toggles_reverse_on_selected_cells_only() {
        let mut buf = frame();
        let s = sel((3, 1), (4, 2), &buf);
        apply_highlight(&mut buf, &s);
        let reversed = |x, y| buf[(x, y)].modifier.contains(Modifier::REVERSED);
        assert!(reversed(3, 1) && reversed(10, 1) && reversed(1, 2) && reversed(4, 2));
        assert!(!reversed(2, 1) && !reversed(5, 2) && !reversed(11, 1));
    }

    #[test]
    fn click_without_drag_passes_through() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        let down = mouse(MouseEventKind::Down(MouseButton::Left), 3, 1);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 3, 1);
        assert_eq!(selector.handle(&down, &buf), MouseOutcome::PassThrough);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::PassThrough);
        assert!(selector.selection().is_none());
    }

    #[test]
    fn drag_then_release_copies_and_keeps_the_highlight() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        let drag = mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2);
        assert_eq!(selector.handle(&drag, &buf), MouseOutcome::Consumed);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 6, 2);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Copy("alpha\nbeta".into()));
        assert!(selector.selection().is_some());
        assert!(selector.clear());
        assert!(selector.selection().is_none());
    }

    /// A code pane: a 3-column gutter whose middle rows carry the `┃` range
    /// sign (which reads like a border), then the code.
    fn code_pane() -> (Buffer, ContentRegion) {
        let buf = Buffer::with_lines([
            "╭──────────────╮",
            "│  1 fn a() {  │",
            "│┃ 2   x();    │",
            "│┃ 3   y();    │",
            "│  4 }         │",
            "╰──────────────╯",
        ]);
        let region =
            ContentRegion { pane: Rect::new(1, 1, 14, 4), content: Rect::new(5, 1, 10, 4) };
        (buf, region)
    }

    #[test]
    fn a_content_region_replaces_the_border_scan() {
        let (buf, region) = code_pane();
        // On a range-marked row the border scan alone would stop at the `┃`.
        assert_eq!(find_bounds(&buf, Position::new(7, 2)), Some(Rect::new(2, 2, 13, 2)));
        assert_eq!(
            selection_bounds(&buf, Position::new(7, 2), &[region]),
            Some((region.content, Position::new(7, 2)))
        );
        // On the gutter: snaps to the content's first column.
        assert_eq!(
            selection_bounds(&buf, Position::new(3, 3), &[region]),
            Some((region.content, Position::new(5, 3)))
        );
        // Outside the pane, the border scan applies as before.
        let elsewhere = ContentRegion { pane: Rect::new(40, 1, 5, 3), ..region };
        assert_eq!(
            selection_bounds(&buf, Position::new(7, 1), &[elsewhere]),
            Some((Rect::new(1, 1, 14, 4), Position::new(7, 1)))
        );
    }

    #[test]
    fn the_selector_copies_code_without_the_gutter() {
        let (buf, region) = code_pane();
        begin_frame();
        register_content_region(region.pane, region.content);
        let mut selector = MouseSelector::new();
        // From the range sign on row 2 to past the right edge of row 4.
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 1, 2), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 20, 4), &buf);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 20, 4);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Copy("  x();\n  y();\n}".into()));
        begin_frame();
    }

    #[test]
    fn drag_from_a_border_selects_nothing() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 5, 2), &buf);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 5, 2);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::PassThrough);
        assert!(selector.selection().is_none());
    }
}
