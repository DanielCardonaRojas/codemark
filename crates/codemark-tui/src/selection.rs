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

/// A pane's area and the selectable content inside it. `content: None` is a
/// popup: it only shadows what is drawn beneath it, and its own bounds come
/// from its borders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRegion {
    pub pane: Rect,
    pub content: Option<Rect>,
}

thread_local! {
    /// Content regions registered by the frame being drawn (see
    /// [`register_content_region`]). Rendering and event handling share the
    /// UI thread, so the last frame's regions are what the selector sees.
    static CONTENT_REGIONS: std::cell::RefCell<Vec<ContentRegion>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// Cells the frame being drawn covered with virtual text (see
    /// [`draw_virtual_text`]), with the symbols drawn there before it.
    static VIRTUAL_TEXT: std::cell::RefCell<std::collections::HashMap<(u16, u16), String>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Forget the previous frame's content regions and virtual text. Call
/// before drawing a frame.
pub fn begin_frame() {
    CONTENT_REGIONS.with(|r| r.borrow_mut().clear());
    VIRTUAL_TEXT.with(|v| v.borrow_mut().clear());
}

/// Draw `text` at `(x, y)` as virtual text: annotation shown over the
/// content (a search count) that a drag doesn't copy — it copies the
/// symbols the text covered instead. Call from `render`.
pub fn draw_virtual_text(
    buf: &mut Buffer,
    (x, y): (u16, u16),
    text: &str,
    style: ratatui::style::Style,
) {
    VIRTUAL_TEXT.with(|v| {
        let mut covered = v.borrow_mut();
        for cx in x..x.saturating_add(text.width() as u16) {
            if let Some(cell) = buf.cell((cx, y)) {
                // Drawn twice in a frame: keep what was under the first.
                covered.entry((cx, y)).or_insert_with(|| cell.symbol().to_string());
            }
        }
    });
    buf.set_string(x, y, text, style);
}

/// The symbol a drag copies at `(x, y)`: what is drawn there, or what was
/// before virtual text covered it.
fn copied_symbol(buf: &Buffer, x: u16, y: u16) -> String {
    VIRTUAL_TEXT
        .with(|v| v.borrow().get(&(x, y)).cloned())
        .unwrap_or_else(|| symbol_at(buf, x, y).to_string())
}

/// Mark `content` as the selectable part of `pane` (the area inside the
/// pane's borders), excluding chrome the pane draws there, e.g. a line number
/// gutter. Call from `render`.
pub fn register_content_region(pane: Rect, content: Rect) {
    if !content.is_empty() {
        register_region(pane, Some(content));
    }
}

/// Register `pane` over what was registered beneath it: `content` is its
/// selectable part, or `None` to bound drags by the pane's own borders.
pub fn register_region(pane: Rect, content: Option<Rect>) {
    if !pane.is_empty() {
        CONTENT_REGIONS.with(|r| r.borrow_mut().push(ContentRegion { pane, content }));
    }
}

/// Clear `area` for a popup and record that it covers whatever registered
/// content lies beneath, so a drag on the popup is bounded by the popup's
/// own borders. Use in place of rendering `Clear` directly.
pub fn clear_popup(area: Rect, buf: &mut Buffer) {
    ratatui::widgets::Widget::render(ratatui::widgets::Clear, area, buf);
    register_region(area, None);
    // Virtual text beneath is gone from view: a drag over the popup copies
    // the popup, not what the virtual text once covered.
    VIRTUAL_TEXT.with(|v| {
        v.borrow_mut().retain(|&(x, y), _| !area.contains(Position::new(x, y)));
    });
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
    // Regions register in draw order, so the last match is the topmost.
    match regions.iter().rev().find(|r| r.pane.contains(anchor)) {
        Some(ContentRegion { content: Some(content), .. }) => {
            let row_inside = anchor.y >= content.top() && anchor.y < content.bottom();
            (row_inside && anchor.x < content.right())
                .then(|| (*content, Position::new(anchor.x.max(content.x), anchor.y)))
        }
        Some(ContentRegion { content: None, .. }) | None => {
            find_bounds(frame, anchor).map(|bounds| (bounds, anchor))
        }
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
    /// A press released without a drag: deliver this held press, then the
    /// release, as an ordinary click.
    Click(MouseEvent),
}

/// Tracks the press → drag → release gesture across mouse events.
#[derive(Debug, Default)]
pub struct MouseSelector {
    /// The left-button press, held back from the layout until it is known
    /// to be a click rather than the start of a drag.
    press: Option<MouseEvent>,
    /// Whether the current press has turned into a drag.
    dragging: bool,
    /// The current (or last finished) selection, painted until cleared.
    selection: Option<Selection>,
    /// The selection bounds' text when the drag started. A background update
    /// (a preview arriving) can replace it mid-drag; the gesture is then
    /// cancelled rather than copying text the user never selected.
    snapshot: Vec<String>,
}

impl MouseSelector {
    pub fn new() -> Self {
        Self::default()
    }

    /// The selection to paint, if any.
    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    /// Drop the painted selection and cancel any gesture in progress: a key,
    /// a resize or a scroll moves the text under its screen coordinates, so
    /// finishing it would copy rows the user never selected. Returns whether
    /// a selection was dropped.
    pub fn clear(&mut self) -> bool {
        self.press = None;
        self.dragging = false;
        self.snapshot.clear();
        self.selection.take().is_some()
    }

    /// Run a batch of events through the selector, returning the ones the
    /// layout should see: drags are swallowed (their release calls `copy`),
    /// a held press is released as a click, and keys or resizes clear the
    /// painted selection.
    ///
    /// A press is held because delivering it at once could change the
    /// layout (focusing a collapsed pane expands it) under a drag that is
    /// about to read the screen.
    pub fn route(
        &mut self,
        events: Vec<crate::event::Event>,
        frame: &Buffer,
        mut copy: impl FnMut(&str),
    ) -> Vec<crate::event::Event> {
        use crate::event::Event;
        let mut routed = Vec::with_capacity(events.len());
        for event in events {
            match &event {
                Event::Mouse(mouse) => match self.handle(mouse, frame) {
                    MouseOutcome::PassThrough => routed.push(event),
                    MouseOutcome::Consumed => {}
                    MouseOutcome::Copy(text) => copy(&text),
                    MouseOutcome::Click(press) => {
                        routed.push(Event::Mouse(press));
                        routed.push(event);
                    }
                },
                Event::Key(_) | Event::Resize(..) => {
                    self.clear();
                    routed.push(event);
                }
                _ => routed.push(event),
            }
        }
        routed
    }

    /// Feed a mouse event. `frame` is the last rendered frame (without the
    /// selection highlight), used to find bounds and read the text.
    pub fn handle(&mut self, mouse: &MouseEvent, frame: &Buffer) -> MouseOutcome {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // A new press replaces any painted selection. It is held until
                // release shows whether it was a click or a drag.
                self.selection = None;
                self.dragging = false;
                self.press = Some(*mouse);
                MouseOutcome::Consumed
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(press) = self.press else { return MouseOutcome::PassThrough };
                let anchor = Position::new(press.column, press.row);
                if !self.dragging {
                    if pos == anchor {
                        // Jitter within the pressed cell is still a click.
                        return MouseOutcome::Consumed;
                    }
                    // From here on it is a drag, even where nothing can be
                    // selected (a border): the release is not a click.
                    self.dragging = true;
                    let Some((bounds, anchor)) =
                        selection_bounds(frame, anchor, &content_regions())
                    else {
                        return MouseOutcome::Consumed;
                    };
                    tracing::debug!(
                        target: "codemark::clipboard",
                        ?anchor,
                        ?bounds,
                        "mouse selection started"
                    );
                    self.selection = Some(Selection { anchor, head: anchor, bounds });
                    self.snapshot = rows_of(frame, bounds);
                } else if self.content_changed(frame) {
                    return MouseOutcome::Consumed;
                }
                if let Some(sel) = self.selection.as_mut() {
                    sel.head = clamp_to(sel.bounds, pos);
                }
                MouseOutcome::Consumed
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let press = self.press.take();
                if !std::mem::take(&mut self.dragging) {
                    return press.map_or(MouseOutcome::PassThrough, MouseOutcome::Click);
                }
                if self.content_changed(frame) {
                    return MouseOutcome::Consumed;
                }
                let Some(sel) = self.selection.as_mut() else { return MouseOutcome::Consumed };
                // The pointer may have moved since the last motion report.
                sel.head = clamp_to(sel.bounds, pos);
                let text = extract_text(frame, sel);
                tracing::debug!(
                    target: "codemark::clipboard",
                    chars = text.chars().count(),
                    "mouse selection finished"
                );
                if text.is_empty() { MouseOutcome::Consumed } else { MouseOutcome::Copy(text) }
            }
            // Scrolling moves the text under a painted selection.
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                self.clear();
                MouseOutcome::PassThrough
            }
            _ => MouseOutcome::PassThrough,
        }
    }
}

impl MouseSelector {
    /// Whether the text under the selection changed since the drag started;
    /// if so, cancel the gesture.
    fn content_changed(&mut self, frame: &Buffer) -> bool {
        let Some(sel) = self.selection else { return false };
        if rows_of(frame, sel.bounds) == self.snapshot {
            return false;
        }
        tracing::debug!(target: "codemark::clipboard", "content changed under a drag; cancelled");
        self.clear();
        true
    }
}

/// The symbols of each row of `rect`, for change detection.
fn rows_of(frame: &Buffer, rect: Rect) -> Vec<String> {
    (rect.top()..rect.bottom())
        .map(|y| (rect.left()..rect.right()).map(|x| symbol_at(frame, x, y)).collect())
        .collect()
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

    // A vertical bar is a pane edge only when it runs into a horizontal edge
    // (a corner or junction) both above and below: table separators, quote
    // bars and box-drawing glyphs in code don't.
    let edge = |cx: u16| is_vertical(symbol_at(buf, cx, y)) && is_frame_edge(buf, cx, y);
    let left_border = (area.left()..x).rev().find(|&cx| edge(cx));
    let right_border = (x + 1..area.right()).find(|&cx| edge(cx));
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

/// Whether the vertical bar at `(col, y)` belongs to a frame: followed up and
/// down, it ends in a horizontal edge (corner, junction or line) both ways.
fn is_frame_edge(buf: &Buffer, col: u16, y: u16) -> bool {
    let area = buf.area;
    let ends_in_edge =
        |cy: Option<u16>| cy.is_some_and(|cy| is_horizontal(symbol_at(buf, col, cy)));
    let up = (area.top()..y).rev().find(|&cy| !is_vertical(symbol_at(buf, col, cy)));
    let down = (y + 1..area.bottom()).find(|&cy| !is_vertical(symbol_at(buf, col, cy)));
    ends_in_edge(up) && ends_in_edge(down)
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
        // Starting inside a wide glyph (on a cell it covers): include it.
        let left = (1..=2u16)
            .filter(|&back| left >= sel.bounds.left() + back)
            .find(|&back| copied_symbol(buf, left - back, y).width() > usize::from(back))
            .map_or(left, |back| left - back);
        let scrollbar_column = sel.bounds.right().saturating_sub(1);
        let mut row = String::new();
        let mut x = left;
        while x <= right {
            let symbol = copied_symbol(buf, x, y);
            // The scrollbar thumb sits in the last column; elsewhere the same
            // glyph is content.
            let is_thumb = x == scrollbar_column && symbol == crate::component::SCROLLBAR_THUMB;
            row.push_str(if is_thumb { " " } else { &symbol });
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
    fn a_selection_starting_inside_a_wide_glyph_keeps_it() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 1));
        buf.set_string(0, 0, "a界b", ratatui::style::Style::default());
        // 界 covers cells 1 and 2; start on its right half.
        let s =
            Selection { anchor: Position::new(2, 0), head: Position::new(3, 0), bounds: buf.area };
        assert_eq!(extract_text(&buf, &s), "界b");
    }

    #[test]
    fn only_the_scrollbar_column_drops_the_thumb_glyph() {
        let buf = Buffer::with_lines(["a▐b ▐"]);
        let s =
            Selection { anchor: Position::new(0, 0), head: Position::new(4, 0), bounds: buf.area };
        assert_eq!(extract_text(&buf, &s), "a▐b");
    }

    #[test]
    fn scrolling_or_a_key_mid_drag_cancels_the_gesture() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2), &buf);
        selector.handle(&mouse(MouseEventKind::ScrollDown, 6, 2), &buf);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 6, 2);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::PassThrough, "nothing copied");
        assert!(selector.selection().is_none());

        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2), &buf);
        selector.clear(); // a key or resize
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::PassThrough, "nothing copied");
    }

    #[test]
    fn content_replaced_mid_drag_cancels_the_gesture() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2), &buf);
        // A preview lands: the left pane's text is replaced.
        let mut updated = frame();
        updated.set_string(3, 1, "omega", ratatui::style::Style::default());
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 6, 2);
        assert_eq!(selector.handle(&up, &updated), MouseOutcome::Consumed, "nothing copied");
        assert!(selector.selection().is_none());

        // A change elsewhere (the other pane) doesn't matter.
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2), &buf);
        let mut elsewhere = frame();
        elsewhere.set_string(14, 1, "other", ratatui::style::Style::default());
        assert_eq!(selector.handle(&up, &elsewhere), MouseOutcome::Copy("alpha\nbeta".into()));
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
    fn a_click_is_held_until_release() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        let down = mouse(MouseEventKind::Down(MouseButton::Left), 3, 1);
        let jitter = mouse(MouseEventKind::Drag(MouseButton::Left), 3, 1);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 3, 1);
        assert_eq!(selector.handle(&down, &buf), MouseOutcome::Consumed);
        assert_eq!(selector.handle(&jitter, &buf), MouseOutcome::Consumed);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Click(down));
        assert!(selector.selection().is_none());
    }

    #[test]
    fn route_releases_clicks_and_swallows_drags() {
        use crate::event::Event;
        let buf = frame();
        let mut selector = MouseSelector::new();
        let down = mouse(MouseEventKind::Down(MouseButton::Left), 3, 1);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 3, 1);
        let click = selector.route(vec![Event::Mouse(down), Event::Mouse(up)], &buf, |_| {});
        assert_eq!(click, vec![Event::Mouse(down), Event::Mouse(up)]);

        let mut copied = Vec::new();
        let drag = vec![
            Event::Mouse(down),
            Event::Mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 5, 2)),
            Event::Mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 2)),
        ];
        let routed = selector.route(drag, &buf, |t| copied.push(t.to_string()));
        assert!(routed.is_empty(), "a drag never reaches the layout");
        assert_eq!(copied, vec!["alpha\nbeta".to_string()]);
    }

    #[test]
    fn release_position_extends_the_selection() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1), &buf);
        // No motion report for the last move before the release.
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 10, 3);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Copy("alpha\nbeta\n  gamma".into()));
    }

    #[test]
    fn scrolling_clears_a_finished_selection() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 3, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 2), &buf);
        selector.handle(&mouse(MouseEventKind::Up(MouseButton::Left), 6, 2), &buf);
        assert!(selector.selection().is_some());
        let wheel = mouse(MouseEventKind::ScrollDown, 3, 1);
        assert_eq!(selector.handle(&wheel, &buf), MouseOutcome::PassThrough);
        assert!(selector.selection().is_none());
    }

    #[test]
    fn content_bars_are_not_pane_edges() {
        // A table separator, a quote bar and a tree glyph inside one pane.
        let buf = Buffer::with_lines([
            "╭────────────────╮",
            "│ key │ value    │",
            "│ id  │ 42       │",
            "│ ┃ quoted       │",
            "│ ├── node       │",
            "╰────────────────╯",
        ]);
        let pane = Some(Rect::new(1, 1, 16, 4));
        assert_eq!(find_bounds(&buf, Position::new(8, 1)), pane, "table column");
        assert_eq!(find_bounds(&buf, Position::new(5, 3)), pane, "quote bar");
        assert_eq!(find_bounds(&buf, Position::new(8, 4)), pane, "tree glyph");
    }

    #[test]
    fn a_popup_shadows_registered_content_beneath_it() {
        let (buf, region) = code_pane();
        let popup = ContentRegion { pane: Rect::new(4, 1, 8, 3), content: None };
        // On the popup the topmost registration wins: back to the border scan.
        assert_eq!(
            selection_bounds(&buf, Position::new(7, 2), &[region, popup]),
            find_bounds(&buf, Position::new(7, 2)).map(|b| (b, Position::new(7, 2)))
        );
        // Beside the popup, the code pane's content still applies.
        assert_eq!(
            selection_bounds(&buf, Position::new(13, 4), &[region, popup]),
            Some((region.content.unwrap(), Position::new(13, 4)))
        );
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
            ContentRegion { pane: Rect::new(1, 1, 14, 4), content: Some(Rect::new(5, 1, 10, 4)) };
        (buf, region)
    }

    #[test]
    fn a_content_region_replaces_the_border_scan() {
        let (buf, region) = code_pane();
        let content = region.content.unwrap();
        // The `┃` range sign doesn't end in a corner, so it isn't an edge.
        assert_eq!(find_bounds(&buf, Position::new(7, 2)), Some(Rect::new(1, 1, 14, 4)));
        assert_eq!(
            selection_bounds(&buf, Position::new(7, 2), &[region]),
            Some((content, Position::new(7, 2)))
        );
        // On the gutter: snaps to the content's first column.
        assert_eq!(
            selection_bounds(&buf, Position::new(3, 3), &[region]),
            Some((content, Position::new(5, 3)))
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
        register_content_region(region.pane, region.content.unwrap());
        let mut selector = MouseSelector::new();
        // From the range sign on row 2 to past the right edge of row 4.
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 1, 2), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 20, 4), &buf);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 20, 4);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Copy("  x();\n  y();\n}".into()));
        begin_frame();
    }

    #[test]
    fn virtual_text_is_not_copied_but_what_it_covers_is() {
        let mut buf = frame();
        begin_frame();
        // Over the end of `alpha` and the blank after it.
        draw_virtual_text(&mut buf, (4, 1), "[1/2]", ratatui::style::Style::default());
        assert_eq!(symbol_at(&buf, 4, 1), "[");
        assert_eq!(extract_text(&buf, &sel((1, 1), (10, 1), &buf)), "alpha");
        begin_frame();
        assert_eq!(extract_text(&buf, &sel((1, 1), (10, 1), &buf)), "a[1/2]");
    }

    #[test]
    fn a_popup_over_virtual_text_copies_the_popup() {
        let mut buf = frame();
        begin_frame();
        draw_virtual_text(&mut buf, (4, 1), "[1/2]", ratatui::style::Style::default());
        let popup = Rect::new(2, 1, 8, 1);
        clear_popup(popup, &mut buf);
        buf.set_string(3, 1, "popup", ratatui::style::Style::default());
        assert_eq!(extract_text(&buf, &sel((2, 1), (9, 1), &buf)), "popup");
        begin_frame();
    }

    #[test]
    fn drag_from_a_border_selects_nothing() {
        let buf = frame();
        let mut selector = MouseSelector::new();
        selector.handle(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 1), &buf);
        selector.handle(&mouse(MouseEventKind::Drag(MouseButton::Left), 5, 2), &buf);
        let up = mouse(MouseEventKind::Up(MouseButton::Left), 5, 2);
        assert_eq!(selector.handle(&up, &buf), MouseOutcome::Consumed, "a drag is not a click");
        assert!(selector.selection().is_none());
    }
}
