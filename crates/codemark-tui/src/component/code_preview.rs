//! Code preview component with syntax highlighting and line numbers.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Widget},
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use syntect::highlighting::Theme;

use super::Component;
use super::inline_comments::{
    BUBBLE_CHROME, BubbleLine, BubbleStyle, DisplayRow, InlineThread, LooseThread, RowLayout,
    bubble_lines, build_layout, folded_bubble_lines, render_bubble_line, stack_rail,
};
use super::search::{Jump, Search, SearchMatch};
use crate::event::Event;
use codemark_core::engine::breadcrumbs::ContainerScope;

/// Process-wide default theme applied to previews created after startup. Set
/// once from config via [`set_default_theme`]; otherwise resolves the registry
/// fallback on first use. Shared via `Arc` so each preview clone is cheap.
static DEFAULT_THEME: RwLock<Option<Arc<Theme>>> = RwLock::new(None);

/// Set the default theme for every [`CodePreview`] created afterwards.
pub fn set_default_theme(theme: Theme) {
    if let Ok(mut guard) = DEFAULT_THEME.write() {
        *guard = Some(Arc::new(theme));
    }
}

/// The current process-wide default preview theme (shared via `Arc`).
///
/// Exposed so existing previews can be re-themed after a runtime theme change:
/// previews capture their theme at construction, so changing the default alone
/// does not update them — callers hand this to [`CodePreview::set_theme`].
pub fn current_default_theme() -> Arc<Theme> {
    default_theme()
}

/// The current default theme, resolving and caching the registry fallback on
/// first use if [`set_default_theme`] was never called.
fn default_theme() -> Arc<Theme> {
    if let Ok(guard) = DEFAULT_THEME.read()
        && let Some(t) = guard.as_ref()
    {
        return t.clone();
    }
    let theme = Arc::new(crate::theme::default_theme());
    if let Ok(mut guard) = DEFAULT_THEME.write()
        && guard.is_none()
    {
        *guard = Some(theme.clone());
    }
    theme
}

/// Width of the line-number field (right-aligned, minimum 3 digits) for a file
/// with `total_lines` lines. Shared by gutter rendering ([`CodePreview::refresh_cache`])
/// and cursor geometry ([`CodePreview::gutter_width`]) so the rendered gutter and
/// the cursor's x offset always agree.
fn line_number_width(total_lines: usize) -> usize {
    total_lines.max(1).to_string().len().max(3)
}

/// The multi-line containers of `code`, parsed with the grammar its
/// `extension` resolves to. Empty when no grammar claims the extension or the
/// grammar fails to load: the preview then pins nothing.
fn container_scopes(code: &str, extension: &str) -> Vec<ContainerScope> {
    use codemark_core::parser::languages::{Language, Parser};
    if code.is_empty() {
        return Vec::new();
    }
    let Some(language) = Language::from_extension(extension) else { return Vec::new() };
    // `Parser::new` may fall back to a built-in when an override fails to
    // load, so read containers from the profile of the grammar that parsed.
    let parsed = Parser::new(language).and_then(|mut p| {
        p.parse(code.as_bytes()).map(|tree| (tree, p.codemark_language().clone()))
    });
    let (tree, language) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            tracing::debug!(target: "codemark::ui", extension, error = %e, "sticky headers: parse failed");
            return Vec::new();
        }
    };
    let scopes = codemark_core::engine::breadcrumbs::container_scopes(&tree, &language);
    tracing::trace!(target: "codemark::ui", extension, scopes = scopes.len(), "sticky header scopes");
    scopes
}

/// Upper bound on distinct highlighted files retained by a single preview's
/// [`highlight_cache`](CodePreview::highlight_cache). Comfortably exceeds a
/// typical collection's step count; on overflow the cache is cleared wholesale.
const HIGHLIGHT_CACHE_CAP: usize = 64;

/// Cells one horizontal wheel notch moves the code, like neovim's default
/// `mousescroll=hor:6`.
const H_SCROLL_STEP: i32 = 6;

/// Most container headers pinned at the top at once (see
/// [`CodePreview::sticky_lines`]). The pane's height caps it further, so code
/// always keeps at least two thirds of it.
const MAX_STICKY_HEADERS: usize = 5;

// @lat: [[tui-line-range-selection#CodePreview component]]
/// A component for displaying syntax-highlighted code with line numbers.
#[derive(Debug, Clone)]
pub struct CodePreview {
    /// The code to display
    code: String,
    /// File extension for syntax detection
    extension: String,
    /// Vertical scroll offset
    scroll_offset: Cell<u16>,
    /// Horizontal scroll offset of the code content, in terminal cells. The
    /// horizontal wheel moves it (see [`Self::scroll_horizontally`]); it also
    /// follows the column cursor so it stays on screen on lines wider than the
    /// pane. Clamped at render time, when the width is known.
    h_scroll: Cell<usize>,
    /// Cells in the widest code line, keyed by the layout generation it was
    /// measured for (bumped whenever the code changes).
    widest_line: Cell<Option<(u64, usize)>>,
    /// Currently highlighted line (0-indexed). Doubles as the cursor's row when
    /// the preview is focused.
    selected_line: Option<usize>,
    /// Cursor column within the current line (0-indexed char offset into the
    /// code content, excluding the gutter). Only meaningful while
    /// `selected_line` is `Some`.
    cursor_col: usize,
    /// Currently highlighted range (start, end inclusive, 0-indexed)
    selected_range: Option<(usize, usize)>,
    /// Whether the component is focused
    focused: bool,
    /// Whether the component is in selection mode, allowing column-level cursor movement
    selection_mode: bool,
    /// Where `v` started a visual selection, as `(line, col)`. The selection
    /// runs from here to the cursor, both ends included. Only set in
    /// selection mode.
    visual_anchor: Option<(usize, usize)>,
    /// Whether a search jump put the column cursor on its match and the user
    /// hasn't left column mode since. Focus loss turns column mode off (typing
    /// in the `/` bar takes focus), so regaining focus turns it back on: `v`
    /// and `c` then start from the match.
    search_column: bool,
    /// Whether the user has moved the cursor or scrolled since the code or
    /// its range was last set from outside (see [`Self::user_moved`]).
    user_moved: bool,
    /// Last rendered area
    last_area: std::cell::Cell<Rect>,
    /// Highlighted lines for the code currently displayed, shared via `Rc` so
    /// swapping to a cached result (see [`highlight_cache`](Self::highlight_cache))
    /// is O(1) rather than a deep clone.
    cached_lines: RefCell<Rc<Vec<Line<'static>>>>,
    /// Highlighted output keyed by a hash of (extension + code), so revisiting a
    /// step reuses its highlight instead of re-highlighting the whole
    /// file. Keyed by content (not path) so an on-disk edit naturally misses.
    /// Cleared on theme change; capped to bound memory.
    highlight_cache: RefCell<HashMap<u64, Rc<Vec<Line<'static>>>>>,
    /// Multi-line containers (classes, functions, ...) of the code currently
    /// displayed, in document order: their first lines are the sticky headers
    /// pinned at the top while scrolling through their bodies.
    scopes: RefCell<Rc<Vec<ContainerScope>>>,
    /// Container scopes keyed like [`highlight_cache`](Self::highlight_cache),
    /// so revisiting a step doesn't re-parse its file. Kept across theme
    /// changes: scopes don't depend on colors.
    scope_cache: RefCell<HashMap<u64, Rc<Vec<ContainerScope>>>>,
    /// Optional file name header displayed above the code
    file_header: Option<String>,
    /// Theme used for syntax highlighting. Shared via `Arc` so cloning a
    /// `CodePreview` does not duplicate the (large) theme data.
    theme: Arc<Theme>,
    /// Inline comment threads and their display-row layout. Boxed so the
    /// preview (a [`TabContent`](crate::browser) variant) stays small.
    inline: Box<InlineState>,
    /// The `/` search over the code. A `RefCell` so render can recompute the
    /// matches lazily after the code changed under an unchanged query.
    search: RefCell<Search>,
}

/// Inline comment state for a [`CodePreview`].
#[derive(Debug, Clone, Default)]
struct InlineState {
    /// Anchored comment threads rendered as bubbles under their code.
    threads: Vec<InlineThread>,
    /// Root ids of folded threads. Kept across reloads of the same threads.
    folded: HashSet<String>,
    /// Display-row mapping (code lines + bubble rows). Rebuilt lazily when
    /// `layout_key` no longer matches.
    layout: RefCell<RowLayout>,
    /// `(generation, bubble text width)` the layout was built for.
    layout_key: Cell<Option<(u64, usize)>>,
    /// Bumped whenever code, threads or folds change.
    layout_gen: Cell<u64>,
    /// Root id of the thread whose bubble the cursor is on. `None` while the
    /// cursor is on a code line (`selected_line`); the bubble always sits
    /// under `selected_line`. Beside the code (see [`Self::beside`]) there
    /// are no bubbles to stand on, so it names the picked thread instead.
    cursor_on: Option<String>,
    /// Threads with no place in the code, listed in the side panel only.
    loose: Vec<LooseThread>,
    /// Whether threads are listed in a side panel ([`CodePreview::render_rail`])
    /// instead of inline under their code. Set at render time by the layout.
    beside: Cell<bool>,
    /// Whether the side panel has focus, which shows the picked thread there
    /// and on its code as if the preview had focus.
    rail_focused: Cell<bool>,
    /// Screen rows `(first, last)` of each anchored bubble drawn in the side
    /// panel last frame, with its thread index, for mouse hit-testing.
    rail_hits: RefCell<Vec<(u16, u16, usize)>>,
    /// Width of the side panel's list this frame; `0` while it isn't shown.
    /// Bubbles wrap to it, which sets how far the list reaches. Set by the
    /// layout before the preview draws so both use the same scroll range.
    rail_width: Cell<u16>,
}

/// One bubble of the side panel's list.
struct RailItem {
    /// Index into the anchored threads; `None` for a loose thread.
    thread: Option<usize>,
    /// Row it wants to start on: its node's first code row (0 when loose).
    desired: usize,
    lines: Vec<BubbleLine>,
}

impl CodePreview {
    /// Create a new code preview.
    pub fn new(code: impl Into<String>, extension: impl Into<String>) -> Self {
        let code = code.into();
        let extension = extension.into();
        let preview = Self {
            code,
            extension,
            scroll_offset: Cell::new(0),
            h_scroll: Cell::new(0),
            widest_line: Cell::new(None),
            selected_line: None,
            cursor_col: 0,
            selected_range: None,
            focused: false,
            selection_mode: false,
            visual_anchor: None,
            search_column: false,
            user_moved: false,
            last_area: std::cell::Cell::new(Rect::default()),
            cached_lines: RefCell::new(Rc::new(Vec::new())),
            highlight_cache: RefCell::new(HashMap::new()),
            scopes: RefCell::new(Rc::new(Vec::new())),
            scope_cache: RefCell::new(HashMap::new()),
            file_header: None,
            theme: default_theme(),
            inline: Box::default(),
            search: RefCell::default(),
        };
        preview.refresh_cache();
        preview
    }

    /// Set the code to display.
    pub fn set_code(&mut self, code: String) {
        self.code = code;
        self.reset_view();
        self.refresh_cache();
    }

    /// Set the code and extension together, reusing a cached highlight when the
    /// same content was rendered before.
    ///
    /// This is the hot path for stepping through a collection: re-highlighting a
    /// whole file is the dominant per-step cost, so a repeat visit
    /// swaps in the cached result in O(1). Setting both fields up front also
    /// avoids the double highlight that `set_code` + `set_extension` would incur
    /// when the language changes between steps.
    pub fn set_code_keyed(&mut self, code: String, extension: String) {
        self.code = code;
        self.extension = extension;
        self.reset_view();

        self.refresh_scopes();
        let key = self.highlight_key();
        if let Some(lines) = self.highlight_cache.borrow().get(&key) {
            *self.cached_lines.borrow_mut() = Rc::clone(lines);
            self.invalidate_layout();
            return;
        }
        let lines = Rc::new(self.build_highlighted_lines());
        let mut cache = self.highlight_cache.borrow_mut();
        // Crude cap: distinct files in a collection are few, so clearing on
        // overflow effectively never fires, yet bounds a pathological session.
        if cache.len() >= HIGHLIGHT_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, Rc::clone(&lines));
        *self.cached_lines.borrow_mut() = lines;
        drop(cache);
        self.invalidate_layout();
    }

    /// Set the file extension.
    pub fn set_extension(&mut self, extension: String) {
        if self.extension != extension {
            self.extension = extension;
            self.refresh_cache();
        }
    }

    /// Reset scroll/selection view state to defaults (shared by the `set_code*`
    /// entry points).
    fn reset_view(&mut self) {
        self.inline.threads.clear();
        self.inline.loose.clear();
        self.inline.cursor_on = None;
        self.invalidate_layout();
        self.scroll_offset.set(0);
        self.h_scroll.set(0);
        self.selected_line = None;
        self.cursor_col = 0;
        self.selection_mode = false;
        self.search_column = false;
        self.visual_anchor = None;
        self.selected_range = None;
        self.user_moved = false;
    }

    /// Cache key for the current highlight: a hash of extension + code. The
    /// theme is not folded in because a theme change clears the whole cache.
    fn highlight_key(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.extension.hash(&mut hasher);
        self.code.hash(&mut hasher);
        hasher.finish()
    }

    /// Set the file header displayed above the code preview.
    pub fn set_file_header(&mut self, header: Option<String>) {
        self.file_header = header;
    }

    /// Set the syntax highlighting theme and rebuild the highlight cache.
    ///
    /// The theme is shared via `Arc`; resolve it once at the app level (e.g. via
    /// [`crate::theme::ThemeRegistry`]) and hand the same `Arc` to every preview.
    /// The theme the preview is highlighted with.
    pub fn theme(&self) -> &Arc<Theme> {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: Arc<Theme>) {
        self.theme = theme;
        // Cached highlights carry the old theme's colors; drop them.
        self.highlight_cache.borrow_mut().clear();
        self.refresh_cache();
    }

    /// Rebuild the highlight for the current code and store it as the displayed
    /// lines. Does not touch the keyed [`highlight_cache`](Self::highlight_cache)
    /// — that is populated only via [`set_code_keyed`](Self::set_code_keyed).
    fn refresh_cache(&self) {
        *self.cached_lines.borrow_mut() = Rc::new(self.build_highlighted_lines());
        self.refresh_scopes();
        self.invalidate_layout();
    }

    /// Point [`scopes`](Self::scopes) at the current code's containers,
    /// parsing it only when this code was not seen under the current set of
    /// grammars. Keying on the registry's generation makes a grammar
    /// installed (or reinstalled) mid-session take effect on the next visit
    /// instead of serving the scopes parsed without it.
    fn refresh_scopes(&self) {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.highlight_key().hash(&mut hasher);
        codemark_core::parser::registry::LanguageRegistry::generation().hash(&mut hasher);
        let key = hasher.finish();
        if let Some(scopes) = self.scope_cache.borrow().get(&key) {
            *self.scopes.borrow_mut() = Rc::clone(scopes);
            return;
        }
        let scopes = Rc::new(container_scopes(&self.code, &self.extension));
        let mut cache = self.scope_cache.borrow_mut();
        // Same crude cap as the highlight cache.
        if cache.len() >= HIGHLIGHT_CACHE_CAP {
            cache.clear();
        }
        cache.insert(key, Rc::clone(&scopes));
        *self.scopes.borrow_mut() = scopes;
    }

    /// Syntax-highlight the current code into gutter-prefixed lines.
    fn build_highlighted_lines(&self) -> Vec<Line<'static>> {
        let highlighted =
            super::highlight::highlight_lines(&self.code, &self.extension, &self.theme);

        // Pad every line number to the same width (the file's widest number, min
        // 3 digits) so the gutter is uniform across all lines. `{:>3}` alone
        // leaves lines 1-999 narrower than lines 1000+ in the same file, which
        // would desync the rendered gutter from `gutter_width()` and misplace
        // the cursor on the narrower lines.
        let num_width = line_number_width(highlighted.len());
        let dim = Style::default().fg(crate::theme::palette().dim);

        highlighted
            .into_iter()
            .enumerate()
            .map(|(i, ranges)| {
                // Gutter = 1-char sign column (filled with '┃' at render time for
                // lines in the bookmark range) + line number padded to
                // `num_width` + a trailing space.
                let mut spans = vec![
                    Span::styled(" ", dim),
                    Span::styled(format!("{:>num_width$} ", i + 1), dim),
                    // Comment sign column (`▾` / `▸` where a comment thread sits
                    // under the line), filled in at render time, then a separator.
                    Span::raw(" "),
                    Span::raw(" "),
                ];
                spans.extend(
                    ranges
                        .into_iter()
                        .map(|(fg, text)| Span::styled(text, Style::default().fg(fg))),
                );
                Line::from(spans)
            })
            .collect()
    }

    // @lat: [[tui-line-range-selection#CodePreview Component#Jump to Range]]
    /// Jump to and select a specific line index (0-indexed).
    pub fn jump_to_line(&mut self, line_index: usize) {
        self.jump_to_range(line_index, None);
    }

    /// Whether the user moved the cursor or scrolled since the code or its
    /// range was last set (by `set_code*`, [`Self::jump_to_range`] or
    /// [`Self::clear_selection`]). A range that arrives late, such as a live
    /// resolution landing after a placeholder, should then not move them.
    pub fn user_moved(&self) -> bool {
        self.user_moved
    }

    /// Update the highlighted line range (0-indexed, inclusive) without
    /// moving the cursor or the scroll.
    pub fn set_range_highlight(&mut self, start: usize, end: Option<usize>) {
        let Some(last) = self.code.lines().count().checked_sub(1) else { return };
        let start = start.min(last);
        self.selected_range = end.map(|e| {
            let e = e.min(last);
            (start.min(e), start.max(e))
        });
    }

    /// Jump to and select a line range (0-indexed).
    /// If end is None, only the start line is highlighted.
    pub fn jump_to_range(&mut self, start: usize, end: Option<usize>) {
        self.user_moved = false;
        self.inline.cursor_on = None;
        let line_count = self.code.lines().count();
        if line_count > 0 {
            let start = start.min(line_count - 1);
            let end_value = end.map(|e| e.min(line_count - 1)).unwrap_or(start);

            self.selected_line = Some(start);
            self.cursor_col = 0;
            // Use the clamped end_value and normalize the ordering.
            // Always set selected_range when end is Some, even for single-line ranges.
            self.selected_range = if end.is_some() {
                Some((start.min(end_value), start.max(end_value)))
            } else {
                None
            };

            // Adjust scroll offset immediately if we have area info
            let area_height = self.last_area.get().height as usize;

            let (start_row, end_row) = (self.row_of(start), self.row_of(end_value));
            if area_height > 0 {
                let offset = self.calculate_scroll_offset(start_row, end_row, area_height);
                // The range's first line must not land under a sticky header.
                let offset = self.clear_of_sticky(start_row, offset as usize, area_height);
                self.scroll_offset.set(offset as u16);
            } else {
                // No area info yet - set a reasonable default
                self.scroll_offset.set(start_row.saturating_sub(2) as u16);
            }
        }
    }

    /// Clear the line selection and range highlight, leaving the code and scroll
    /// position untouched.
    ///
    /// Used when a bookmark's query no longer resolves: the preview still shows
    /// the file, but without a range highlight (or gutter `┃`) that would point
    /// at a stale, misleading location.
    pub fn clear_selection(&mut self) {
        self.selected_line = None;
        self.inline.cursor_on = None;
        self.selected_range = None;
        self.selection_mode = false;
        self.search_column = false;
        self.visual_anchor = None;
        self.cursor_col = 0;
        self.user_moved = false;
    }

    /// Calculate the scroll offset for a given range of display rows.
    fn calculate_scroll_offset(&self, start: usize, end: usize, area_height: usize) -> u16 {
        let range_height = end.saturating_sub(start) + 1;

        if range_height >= area_height {
            // Range is larger than viewport, show from start with minimal padding
            start.saturating_sub(1) as u16
        } else {
            // Center the range in viewport
            let range_mid = start + range_height / 2;
            let half_height = area_height / 2;
            range_mid.saturating_sub(half_height) as u16
        }
    }

    /// Get the line count of the code.
    fn line_count(&self) -> usize {
        self.cached_lines.borrow().len()
    }

    /// Get the last rendered area.
    pub fn last_area(&self) -> Rect {
        self.last_area.get()
    }

    /// Move the viewport by `delta` lines (positive scrolls down, negative up),
    /// clamped to the content bounds. Returns true if the offset changed.
    ///
    /// This is a plain viewport move that leaves the line selection untouched, so
    /// callers can scroll the preview regardless of focus — e.g. `J`/`K` while
    /// focus stays on another pane.
    pub fn scroll_by(&mut self, delta: i32) -> bool {
        let height = self.last_area.get().height as usize;
        let max_offset = self.scroll_rows().saturating_sub(height) as i32;
        // Step from the offset on screen: the stored one can be past the end
        // (e.g. after the side list's extra range went away), and stepping
        // from there would take many presses before anything moved.
        let current = self.visible_offset() as i32;
        let next = (current + delta).clamp(0, max_offset);
        self.scroll_offset.set(next as u16);
        next != current
    }

    /// Width of the gutter (range sign + line number + space + comment sign +
    /// space) that precedes code content, used to map a code column to a
    /// buffer x position.
    ///
    /// Derived from the same [`line_number_width`] that `refresh_cache` pads with,
    /// so the cursor's x offset matches the rendered gutter for every line.
    fn gutter_width(&self) -> u16 {
        (1 + line_number_width(self.line_count()) + 1 + 2) as u16
    }

    /// Number of characters in the code content of `line_idx` (excluding the
    /// gutter and trailing newline). Used to clamp the cursor column.
    fn line_char_len(&self, line_idx: usize) -> usize {
        self.code.lines().nth(line_idx).map_or(0, |l| l.chars().count())
    }

    /// Width available for code content within the last rendered area, i.e. the
    /// pane width minus the gutter and the scrollbar (when one is shown).
    fn content_width(&self) -> usize {
        let scrollbar = usize::from(self.scrollbar_in_pane());
        (self.last_area.get().width as usize)
            .saturating_sub(self.gutter_width() as usize + scrollbar)
    }

    /// Whether [`Self::render_scrollbar`] draws in the code pane's last
    /// column. Beside the code it sits at the side list's edge instead.
    fn scrollbar_in_pane(&self) -> bool {
        let height = self.last_area.get().height as usize;
        !self.rail_shown() && !self.code.is_empty() && height > 0 && self.scroll_rows() > height
    }

    /// The furthest column the cursor may occupy on `line_idx`: just past its
    /// last character. Lines wider than the pane scroll horizontally to keep
    /// the cursor on screen (see [`Self::follow_cursor_horizontally`]).
    fn max_cursor_col(&self, line_idx: usize) -> usize {
        self.line_char_len(line_idx)
    }

    /// The line holding the column cursor, while it is shown.
    fn column_cursor_line(&self) -> Option<usize> {
        self.selected_line.filter(|_| self.selection_mode && self.focused)
    }

    /// Cells in the widest code line: how far the view can scroll right.
    fn widest_line_cells(&self) -> usize {
        let generation = self.inline.layout_gen.get();
        if let Some((cached_gen, cells)) = self.widest_line.get()
            && cached_gen == generation
        {
            return cells;
        }
        // Measured as drawn, like the cursor (see `cells_before`).
        let cells = self.code.lines().map(line_cells).max().unwrap_or(0);
        self.widest_line.set(Some((generation, cells)));
        cells
    }

    /// Move the view `delta` cells sideways (positive scrolls right), clamped
    /// so the widest line's end can reach the right edge. A column cursor is
    /// carried along to stay on screen, as in vim; on a line too short to
    /// reach the new view the cursor holds the view back instead. Returns
    /// whether the view moved.
    pub fn scroll_horizontally(&mut self, delta: i32) -> bool {
        let width = self.content_width();
        if width == 0 {
            return false;
        }
        let max = self.widest_line_cells().saturating_sub(width);
        let current = self.h_scroll.get().min(max);
        let next = current.saturating_add_signed(delta as isize).min(max);
        self.h_scroll.set(next);
        if let Some(line) = self.column_cursor_line() {
            let text = self.code.lines().nth(line).unwrap_or("");
            // Cell just past the cursor at `col`: a wide character needs both
            // its cells on screen; past the line's end the cursor takes one.
            let end = |col: usize| cells_before(text, col + 1).max(cells_before(text, col) + 1);
            if cells_before(text, self.cursor_col) < next {
                // First character starting at or after the left edge.
                self.cursor_col = (self.cursor_col..=self.max_cursor_col(line))
                    .find(|&col| cells_before(text, col) >= next)
                    .unwrap_or(self.max_cursor_col(line));
            } else if end(self.cursor_col) > next + width {
                // Last character ending at or before the right edge.
                self.cursor_col =
                    (0..self.cursor_col).rev().find(|&col| end(col) <= next + width).unwrap_or(0);
            }
            self.clamp_cursor_col();
        }
        let scrolled = self.follow_cursor_horizontally(width);
        tracing::debug!(target: "codemark::ui", delta, scroll = scrolled, "code preview wheel scroll");
        scrolled != current
    }

    /// Adjust [`Self::h_scroll`] so the column cursor's cell sits inside the
    /// `width`-cell content area, scrolling as little as possible. Without a
    /// column cursor the view stays where the wheel left it, clamped so the
    /// widest line's end doesn't scroll past the right edge.
    fn follow_cursor_horizontally(&self, width: usize) -> usize {
        let cursor_cell = self.column_cursor_line().filter(|_| width > 0).map(|line| {
            let text = self.code.lines().nth(line).unwrap_or("");
            let cell = cells_before(text, self.cursor_col);
            // A wide character needs both its cells on screen; past the
            // line's end the cursor takes one.
            let cursor_width = (cells_before(text, self.cursor_col + 1) - cell).max(1);
            (cell, cursor_width)
        });
        let scroll = match cursor_cell {
            None if width == 0 => self.h_scroll.get(),
            None => self.h_scroll.get().min(self.widest_line_cells().saturating_sub(width)),
            Some((cell, cursor_width)) => {
                let scroll = self.h_scroll.get();
                if cell < scroll {
                    cell
                } else if cell + cursor_width > scroll + width {
                    (cell + cursor_width).saturating_sub(width)
                } else {
                    scroll
                }
            }
        };
        if scroll != self.h_scroll.get() {
            tracing::trace!(target: "codemark::ui", scroll, width, "code preview horizontal scroll");
            self.h_scroll.set(scroll);
        }
        scroll
    }

    /// Clamp `cursor_col` to the current line after a vertical move.
    fn clamp_cursor_col(&mut self) {
        if let Some(line) = self.selected_line {
            self.cursor_col = self.cursor_col.min(self.max_cursor_col(line));
            // A visual selection includes the cursor's character, so keep it
            // on one rather than past the line's end.
            if self.visual_anchor.is_some() {
                self.cursor_col = self.cursor_col.min(self.line_char_len(line).saturating_sub(1));
            }
        }
    }

    /// Recompute the search's matches if the code changed since they were
    /// found. Keyed on the layout generation, which every code change bumps.
    fn refresh_search(&self) {
        let key = self.inline.layout_gen.get();
        self.search.borrow_mut().refresh(key, || self.code.lines());
    }

    /// Set the `/` search query (empty clears it). A new query moves the
    /// cursor to its first match at or after the cursor, so the code follows
    /// along as the query is typed. Returns whether the query changed.
    pub fn set_search(&mut self, query: &str) -> bool {
        if !self.search.get_mut().set_query(query) {
            return false;
        }
        tracing::debug!(target: "codemark::ui", query, "code preview search");
        if query.is_empty() {
            self.search_column = false;
        } else {
            self.search_jump(Jump::AtOrAfter);
        }
        true
    }

    /// Whether a `/` search is active, so `n` / `N` cycle its matches.
    pub fn search_active(&self) -> bool {
        self.search.borrow().is_active()
    }

    /// Index of the match the search last landed on.
    #[cfg(test)]
    fn search_current(&self) -> Option<usize> {
        self.refresh_search();
        self.search.borrow().current()
    }

    /// `n` / `N` from outside the preview (the comment list beside it):
    /// the next or previous search match.
    pub fn search_step(&mut self, forward: bool) -> bool {
        self.search_jump(if forward { Jump::Next } else { Jump::Prev })
    }

    /// Move the cursor to the search match `jump` picks relative to it.
    /// Handled (returns true) even without matches, so `n` doesn't fall
    /// through to comment navigation while a search is active.
    fn search_jump(&mut self, jump: Jump) -> bool {
        self.refresh_search();
        let (from, jump) = match self.selected_line {
            Some(line) => ((line, self.cursor_col), jump),
            // No cursor yet: search from the top, a match there included.
            None if jump == Jump::Prev => ((0, 0), jump),
            None => ((0, 0), Jump::AtOrAfter),
        };
        let Some(found) = self.search.get_mut().jump(from, jump) else {
            return true;
        };
        self.inline.cursor_on = None;
        self.selected_line = Some(found.line);
        // The column cursor goes on the match, so `v` / `c` start from it.
        self.selection_mode = true;
        self.search_column = true;
        self.cursor_col = found.start;
        self.clamp_cursor_col();
        self.user_moved = true;
        self.scroll_to_cursor();
        self.reveal_match(found);
        true
    }

    /// Scroll sideways just enough to show `found`, when no column cursor
    /// drives the horizontal scroll (it follows the cursor itself).
    fn reveal_match(&self, found: SearchMatch) {
        let width = self.content_width();
        if width == 0 || self.column_cursor_line().is_some() {
            return;
        }
        let text = self.code.lines().nth(found.line).unwrap_or("");
        let (from, to) = (cells_before(text, found.start), cells_before(text, found.end));
        let scroll = self.h_scroll.get();
        if from < scroll {
            self.h_scroll.set(from);
        } else if to > scroll + width {
            self.h_scroll.set(to.saturating_sub(width).min(from));
        }
    }

    /// Visible search matches as `(display row, from cell, to cell, current)`.
    fn visible_search_cells(
        &self,
        layout: &RowLayout,
        offset: usize,
        height: usize,
    ) -> Vec<(usize, usize, usize, bool)> {
        self.refresh_search();
        let search = self.search.borrow();
        let current = search.current();
        // Matches come in document order, so one cursor per line walks it
        // once: measuring each match from the line's start is quadratic on a
        // long line with many matches.
        let mut walk: Option<(usize, CellCursor)> = None;
        let mut cells = Vec::new();
        for (i, m) in search.matches().iter().enumerate() {
            let row = layout.row_of(m.line);
            if row < offset {
                continue;
            }
            if row >= offset + height {
                break;
            }
            if walk.as_ref().is_none_or(|(line, _)| *line != m.line) {
                let text = self.code.lines().nth(m.line).unwrap_or("");
                walk = Some((m.line, CellCursor::new(text)));
            }
            let Some((_, cursor)) = walk.as_mut() else { continue };
            let start = cursor.cells_before(m.start);
            let end = cursor.cells_before(m.end);
            cells.push((row, start, end, current == Some(i)));
        }
        cells
    }

    /// The code currently displayed.
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Cursor position: the line (0-indexed) and, while in selection mode,
    /// the column. `None` before the cursor is placed.
    pub fn cursor_position(&self) -> Option<(usize, Option<usize>)> {
        self.selected_line.map(|line| (line, self.selection_mode.then_some(self.cursor_col)))
    }

    /// The visual (`v`) selection as `((line, col), (line, col))`: ordered,
    /// 0-indexed, both ends included, columns in chars. `None` outside
    /// visual mode.
    pub fn visual_selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.visual_anchor?;
        let cursor = (self.selected_line?, self.cursor_col);
        Some(if anchor <= cursor { (anchor, cursor) } else { (cursor, anchor) })
    }

    /// Keys and mouse input; see [`Component::handle_event`].
    fn handle_input(&mut self, event: &Event) -> bool {
        match event {
            Event::Key(key) => {
                if !self.focused {
                    return false;
                }
                match key.code {
                    ratatui::crossterm::event::KeyCode::Down
                    | ratatui::crossterm::event::KeyCode::Char('j') => {
                        // Comment bubbles are cursor stops between lines,
                        // except while extending a visual selection.
                        if self.visual_anchor.is_some() {
                            self.visual_line_step(true);
                        } else {
                            self.cursor_down();
                        }
                        self.scroll_to_cursor();
                        self.clamp_cursor_col();
                        true
                    }
                    ratatui::crossterm::event::KeyCode::Up
                    | ratatui::crossterm::event::KeyCode::Char('k') => {
                        if self.visual_anchor.is_some() {
                            self.visual_line_step(false);
                        } else {
                            self.cursor_up();
                        }
                        self.scroll_to_cursor();
                        self.clamp_cursor_col();
                        true
                    }
                    ratatui::crossterm::event::KeyCode::Char('z') => self.toggle_fold(),
                    ratatui::crossterm::event::KeyCode::Char('Z') => self.toggle_fold_all(),
                    // `n` / `N` cycle search matches while a `/` search is
                    // active and comment threads otherwise; `}` / `{` always
                    // reach the threads.
                    ratatui::crossterm::event::KeyCode::Char('n') if self.search_active() => {
                        self.search_jump(Jump::Next)
                    }
                    ratatui::crossterm::event::KeyCode::Char('N') if self.search_active() => {
                        self.search_jump(Jump::Prev)
                    }
                    ratatui::crossterm::event::KeyCode::Char('n' | '}') => {
                        self.jump_to_thread(true)
                    }
                    ratatui::crossterm::event::KeyCode::Char('N' | '{') => {
                        self.jump_to_thread(false)
                    }
                    ratatui::crossterm::event::KeyCode::Enter => {
                        self.selection_mode = !self.selection_mode;
                        if !self.selection_mode {
                            self.search_column = false;
                            self.visual_anchor = None;
                        }
                        true
                    }
                    ratatui::crossterm::event::KeyCode::Char('v') => self.toggle_visual(),
                    ratatui::crossterm::event::KeyCode::Char(
                        c @ ('w' | 'b' | 'e' | '0' | '^' | '$'),
                    ) => self.line_motion(c),
                    ratatui::crossterm::event::KeyCode::Esc => {
                        if self.visual_anchor.take().is_some() {
                            true
                        } else if self.selection_mode {
                            self.selection_mode = false;
                            self.search_column = false;
                            // Back to the start of the lines, where the
                            // column cursor's scrolling began.
                            self.h_scroll.set(0);
                            true
                        } else {
                            false
                        }
                    }
                    ratatui::crossterm::event::KeyCode::Left
                    | ratatui::crossterm::event::KeyCode::Char('h') => {
                        if self.selection_mode && self.selected_line.is_some() && !self.on_bubble()
                        {
                            self.cursor_col = self.cursor_col.saturating_sub(1);
                            true
                        } else {
                            false
                        }
                    }
                    ratatui::crossterm::event::KeyCode::Right
                    | ratatui::crossterm::event::KeyCode::Char('l') => {
                        if self.selection_mode
                            && !self.on_bubble()
                            && let Some(line) = self.selected_line
                        {
                            self.cursor_col = (self.cursor_col + 1).min(self.max_cursor_col(line));
                            self.clamp_cursor_col();
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            Event::Mouse(mouse) => {
                let area = self.last_area.get();
                let is_hovered =
                    area.contains(ratatui::layout::Position::from((mouse.column, mouse.row)));

                match mouse.kind {
                    ratatui::crossterm::event::MouseEventKind::Down(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) if is_hovered => self.click_row(mouse.row),
                    ratatui::crossterm::event::MouseEventKind::ScrollDown if is_hovered => {
                        self.scroll_by(1)
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollUp if is_hovered => {
                        self.scroll_by(-1)
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollRight if is_hovered => {
                        self.scroll_horizontally(H_SCROLL_STEP)
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollLeft if is_hovered => {
                        self.scroll_horizontally(-H_SCROLL_STEP)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Whether the column cursor (selection mode) is on: Enter toggles it,
    /// so the help popup describes Enter from this.
    pub fn in_selection_mode(&self) -> bool {
        self.selection_mode
    }

    /// Whether Esc has a mode to leave here (visual selection or the column
    /// cursor), which it does before clearing a `/` search.
    pub fn has_mode_to_escape(&self) -> bool {
        self.visual_anchor.is_some() || self.selection_mode
    }

    /// Leave visual mode, keeping the column cursor where it is.
    pub fn exit_visual(&mut self) {
        self.visual_anchor = None;
    }

    /// `v`: start a visual selection at the cursor (at the line's first
    /// non-blank character when there is no column cursor yet), or end the
    /// current one. Does nothing on a comment bubble.
    fn toggle_visual(&mut self) -> bool {
        if self.visual_anchor.take().is_some() {
            return true;
        }
        let Some(line) = self.selected_line else { return false };
        if self.on_bubble() {
            return true;
        }
        if !self.selection_mode {
            self.selection_mode = true;
            self.cursor_col = self.first_non_blank(line);
        }
        // The column cursor alone may sit just past the line's end; a
        // selection includes its ends, so start it on a character.
        self.cursor_col = self.cursor_col.min(self.line_char_len(line).saturating_sub(1));
        self.visual_anchor = Some((line, self.cursor_col));
        true
    }

    /// Char column of the first non-blank character on `line_idx` (0 on a
    /// blank line).
    fn first_non_blank(&self, line_idx: usize) -> usize {
        let text = self.code.lines().nth(line_idx).unwrap_or("");
        if text.trim().is_empty() {
            return 0;
        }
        text.chars().take_while(|c| c.is_whitespace()).count()
    }

    /// Vim-style motions on the cursor line while the column cursor is on:
    /// `w` / `b` / `e` by word, `0` / `^` / `$` to the line's start, first
    /// non-blank and last character. Returns `false` outside selection mode
    /// so the key falls through.
    fn line_motion(&mut self, key: char) -> bool {
        if !self.selection_mode || self.on_bubble() {
            return false;
        }
        let Some(line) = self.selected_line else { return false };
        let chars: Vec<char> = self.code.lines().nth(line).unwrap_or("").chars().collect();
        let n = chars.len();
        let class = |i: usize| chars.get(i).map(|&c| char_class(c));
        let mut i = self.cursor_col.min(n);
        match key {
            'w' => {
                let start = class(i);
                while i < n && class(i) == start {
                    i += 1;
                }
                while i < n && class(i) == Some(CharClass::Blank) {
                    i += 1;
                }
            }
            'e' => {
                i += 1;
                while i < n && class(i) == Some(CharClass::Blank) {
                    i += 1;
                }
                let word = class(i);
                while i + 1 < n && class(i + 1) == word {
                    i += 1;
                }
            }
            'b' => {
                while i > 0 && class(i - 1) == Some(CharClass::Blank) {
                    i -= 1;
                }
                if let Some(word) = i.checked_sub(1).and_then(class) {
                    while i > 0 && class(i - 1) == Some(word) {
                        i -= 1;
                    }
                }
            }
            '0' => i = 0,
            '^' => i = self.first_non_blank(line),
            '$' => i = n.saturating_sub(1),
            _ => return false,
        }
        // Stay on a character: a visual selection includes its last column.
        self.cursor_col = i.min(n.saturating_sub(1)).min(self.max_cursor_col(line));
        true
    }

    /// Replace the inline comment threads, keeping folds for threads that are
    /// still present and the cursor's line at the same place on screen.
    pub fn set_threads(&mut self, mut threads: Vec<InlineThread>) {
        threads.sort_by_key(|t| (t.anchor_end, t.anchor_start));
        if threads == self.inline.threads {
            return;
        }
        self.inline.folded.retain(|id| threads.iter().any(|t| &t.root_id == id));
        self.relayout_keeping_cursor(|preview| preview.inline.threads = threads);
        self.drop_hidden_cursor_bubble();
    }

    /// The inline threads, in display order.
    pub fn threads(&self) -> &[InlineThread] {
        &self.inline.threads
    }

    /// Replace the threads that have no place in the code (listed in the
    /// side panel only).
    pub fn set_loose_threads(&mut self, loose: Vec<LooseThread>) {
        self.inline.loose = loose;
    }

    /// The threads with no place in the code.
    pub fn loose_threads(&self) -> &[LooseThread] {
        &self.inline.loose
    }

    /// Whether the cursor stands on an inline bubble (never beside the code).
    fn on_bubble(&self) -> bool {
        self.inline.cursor_on.is_some() && !self.inline.beside.get()
    }

    /// Whether threads are listed beside the code instead of inline.
    pub fn is_beside(&self) -> bool {
        self.inline.beside.get()
    }

    /// List threads beside the code ([`Self::render_rail`]) or inline under
    /// it. Keeps the cursor's line on the same screen row as bubble rows
    /// appear or vanish. Takes `&self` so the layout can set it while drawing.
    pub fn set_beside(&self, beside: bool) {
        if self.inline.beside.get() == beside {
            return;
        }
        let anchor = self.selected_line.unwrap_or(0);
        let screen_row = self.row_of(anchor) as i64 - self.scroll_offset.get() as i64;
        self.inline.beside.set(beside);
        self.invalidate_layout();
        if !beside {
            self.inline.rail_hits.borrow_mut().clear();
        }
        let height = self.last_area.get().height as usize;
        if height == 0 {
            return;
        }
        let max_offset = self.scroll_rows().saturating_sub(height) as i64;
        self.scroll_offset
            .set((self.row_of(anchor) as i64 - screen_row).clamp(0, max_offset) as u16);
        tracing::debug!(target: "codemark::comments", beside, "comment threads moved");
    }

    /// Tell the preview whether its side panel has focus, so the picked
    /// thread stays highlighted while keys go to the panel.
    pub fn set_rail_focused(&self, focused: bool) {
        self.inline.rail_focused.set(focused);
    }

    /// Fold keys from the side panel: `z` folds the picked thread's bubble,
    /// `Z` every bubble. Returns whether the key was used.
    pub fn handle_rail_key(&mut self, code: ratatui::crossterm::event::KeyCode) -> bool {
        match code {
            ratatui::crossterm::event::KeyCode::Char('z') => self.toggle_fold(),
            ratatui::crossterm::event::KeyCode::Char('Z') => self.toggle_fold_all(),
            _ => false,
        }
    }

    /// Pick the next (or previous) thread from the side panel: the same as
    /// `n` / `N` in the preview, which also scrolls its code into view.
    pub fn pick_thread(&mut self, forward: bool) -> bool {
        self.jump_to_thread(forward)
    }

    /// Keys for the thread picked beside the code, for the side panel's
    /// border: `None` unless threads are beside the code and one is picked.
    pub fn picked_thread_hint(&self) -> Option<String> {
        if !self.inline.beside.get() {
            return None;
        }
        let thread = &self.inline.threads[self.focused_thread()?];
        let fold = if thread.entries.len() > 1 { " · z fold" } else { "" };
        Some(format!(" r reply{fold} · n next "))
    }

    /// Whether the picked thread beside the code has replies to fold.
    pub fn picked_thread_has_replies(&self) -> bool {
        self.inline.beside.get()
            && self.focused_thread().is_some_and(|t| self.inline.threads[t].entries.len() > 1)
    }

    /// Whether the side list is drawn beside the code this frame.
    fn rail_shown(&self) -> bool {
        self.inline.beside.get() && self.inline.rail_width.get() > 0
    }

    /// Draw the vertical scrollbar in column `x`, over the code's rows, when
    /// the view can scroll.
    fn render_scrollbar(&self, x: u16, buf: &mut Buffer) {
        let code_area = self.last_area.get();
        let height = code_area.height as usize;
        let list_len = self.scroll_rows();
        if self.code.is_empty() || height == 0 || list_len <= height {
            return;
        }
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(None)
            .thumb_symbol(super::SCROLLBAR_THUMB)
            .thumb_style(super::scrollbar_style(self.has_active_focus()));

        // Ratatui 0.29's thumb math sizes the thumb as
        // `viewport / (content_length - 1 + viewport)` and caps the thumb position at
        // `content_length - 1`. Passing the raw line count there makes the thumb too
        // short and unable to reach the bottom (a gap of one thumb-height is left).
        // Instead, model `content_length` as the number of scroll positions
        // (`list_len - height + 1`) and leave `viewport_content_length` at its default
        // so Ratatui uses the track height as the viewport. This yields a thumb of size
        // `height^2 / list_len` (the correct visible/total ratio) and a max position of
        // `list_len - height`, so the thumb reaches the bottom on the last page.
        let scroll_positions = list_len - height + 1;
        let mut scrollbar_state =
            ScrollbarState::new(scroll_positions).position(self.visible_offset());
        let scrollbar_area = Rect { x, y: code_area.top(), width: 1, height: code_area.height };
        scrollbar.render(scrollbar_area, buf, &mut scrollbar_state);
    }

    /// Room for bubble text in the side list: its width less the scrollbar
    /// column and the bubble's chrome.
    fn rail_text_width(&self) -> usize {
        (self.inline.rail_width.get() as usize).saturating_sub(1 + BUBBLE_CHROME).max(1)
    }

    /// Clear the side panel's hit-test areas and scroll range when it is
    /// not drawn.
    pub fn invalidate_rail(&self) {
        self.inline.rail_hits.borrow_mut().clear();
        self.inline.rail_width.set(0);
    }

    /// Width the side panel's list will be drawn at this frame, or `0` when
    /// it isn't shown. Call before [`Component::render`]: the preview's
    /// scroll range reaches the list's last bubble, which depends on it.
    pub fn set_rail_width(&self, width: u16) {
        self.inline.rail_width.set(width);
    }

    /// Pick the thread whose bubble the side panel drew at screen row `y`.
    /// Returns whether a bubble was there.
    pub fn click_rail(&mut self, y: u16) -> bool {
        let hit = self
            .inline
            .rail_hits
            .borrow()
            .iter()
            .find(|(top, bottom, _)| (*top..=*bottom).contains(&y))
            .map(|&(_, _, thread)| thread);
        let Some(thread) = hit else { return false };
        let t = &self.inline.threads[thread];
        self.inline.cursor_on = Some(t.root_id.clone());
        self.selected_line = Some(t.anchor_start.min(self.line_count().saturating_sub(1)));
        self.cursor_col = t.start_col;
        self.clamp_cursor_col();
        self.visual_anchor = None;
        self.scroll_to_cursor();
        self.user_moved = true;
        true
    }

    /// The scroll offset the preview draws with: the stored one, clamped to
    /// the content (see the note in `render`).
    fn visible_offset(&self) -> usize {
        let height = self.last_area.get().height as usize;
        (self.scroll_offset.get() as usize).min(self.scroll_rows().saturating_sub(height))
    }

    /// Anchored threads in the side panel's order: by their node's first
    /// line, then its last.
    fn rail_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.inline.threads.len()).collect();
        order.sort_by_key(|&i| {
            let t = &self.inline.threads[i];
            (t.anchor_start, t.anchor_end)
        });
        order
    }

    /// The side panel's bubbles in list order (loose threads first), wrapped
    /// to its last width, and the row each starts on.
    fn rail_items(&self) -> (Vec<RailItem>, Vec<usize>) {
        let text_width = self.rail_text_width();
        let mut items: Vec<RailItem> = self
            .inline
            .loose
            .iter()
            .map(|t| RailItem {
                thread: None,
                desired: 0,
                lines: bubble_lines(&t.entries, t.tag, t.agent.as_ref(), text_width),
            })
            .collect();
        let layout = self.layout();
        items.extend(self.rail_order().into_iter().map(|i| {
            let t = &self.inline.threads[i];
            let lines = if self.inline.folded.contains(&t.root_id) {
                folded_bubble_lines(&t.entries, None, t.agent.as_ref(), text_width)
            } else {
                bubble_lines(&t.entries, None, t.agent.as_ref(), text_width)
            };
            RailItem { thread: Some(i), desired: layout.row_of(t.anchor_start), lines }
        }));
        drop(layout);
        let desired: Vec<usize> = items.iter().map(|i| i.desired).collect();
        let heights: Vec<usize> = items.iter().map(|i| i.lines.len()).collect();
        let starts = stack_rail(&desired, &heights);
        (items, starts)
    }

    /// Rows the preview can scroll through. Beside the code that is enough to
    /// bring the side panel's last bubble fully on screen, even past the end
    /// of the file; inline it is the display rows.
    fn scroll_rows(&self) -> usize {
        let rows = self.total_rows();
        if !self.inline.beside.get() || self.inline.rail_width.get() == 0 {
            return rows;
        }
        let (items, starts) = self.rail_items();
        let rail_end =
            items.iter().zip(&starts).map(|(item, start)| start + item.lines.len()).max();
        rows.max(rail_end.unwrap_or(0))
    }

    /// Rows of the picked thread's bubble beside the code, counted like code
    /// rows: it lines up with its node, so it covers the rows from there.
    fn picked_rail_rows(&self) -> Option<(usize, usize)> {
        if !self.inline.beside.get() || self.inline.rail_width.get() == 0 {
            return None;
        }
        let picked = self.cursor_thread()?;
        let (items, _) = self.rail_items();
        let item = items.iter().find(|item| item.thread == Some(picked))?;
        Some((item.desired, item.desired + item.lines.len().saturating_sub(1)))
    }

    /// Draw the threads as a list of bubbles in `area`, beside the preview.
    ///
    /// Each anchored bubble starts on the screen row of its node's first
    /// line, so the list scrolls with the code; a bubble that would overlap
    /// the one above is pushed down. The picked thread is always level with
    /// its code: the list shifts by however far it was pushed. Threads with
    /// no place in the code come first, from the top of the file.
    ///
    /// Call after [`Component::render`] in the same frame: the rows come
    /// from where the preview just drew its code.
    pub fn render_rail(&self, area: Rect, buf: &mut Buffer) {
        let mut hits = self.inline.rail_hits.borrow_mut();
        hits.clear();
        if area.width < 8 || area.height == 0 {
            return;
        }
        let palette = crate::theme::palette();
        // A tinted surface sets the list apart from the code beside it. Bubble
        // and hint spans set no background of their own, so it shows through.
        buf.set_style(area, Style::default().bg(palette.surface()));
        if self.inline.threads.is_empty() && self.inline.loose.is_empty() {
            let hint = Line::from(Span::styled(
                " No comments · c on a line adds one",
                Style::default().fg(palette.dim).add_modifier(Modifier::ITALIC),
            ));
            ratatui::widgets::Paragraph::new(hint).render(area, buf);
            drop(hits);
            self.render_scrollbar(area.right().saturating_sub(1), buf);
            return;
        }

        // The last column holds the scrollbar for code and comments alike.
        let width = (area.width as usize).saturating_sub(1);
        let code_area = self.last_area.get();
        let focused = self.focused_thread();

        let offset = self.visible_offset();
        let (items, starts) = self.rail_items();
        // How far the picked bubble was pushed below its code: shift the whole
        // list up by that much so it lines up.
        let shift = items
            .iter()
            .zip(&starts)
            .find(|(item, _)| item.thread.is_some() && item.thread == focused)
            .map_or(0, |(item, &start)| start - item.desired);
        // Screen row of list row 0: where code row 0 would be drawn.
        let origin = code_area.y as i64 - offset as i64 - shift as i64;

        for (item, &start) in items.iter().zip(&starts) {
            let is_focused = item.thread.is_some() && item.thread == focused;
            let style = BubbleStyle {
                border: if is_focused { palette.marker } else { palette.gray },
                text: palette.emphasis,
                dim: palette.dim,
                accent: palette.accent,
                warning: palette.warning,
                error: palette.error,
            };
            let top = origin + start as i64;
            let mut drawn: Option<(u16, u16)> = None;
            for (row, line) in item.lines.iter().enumerate() {
                let y = top + row as i64;
                if y < area.y as i64 || y >= area.bottom() as i64 {
                    continue;
                }
                let y = y as u16;
                // The picked thread's keys are on the panel's border instead
                // (see `picked_thread_hint`), so no bubble carries them.
                let rendered = render_bubble_line(line, 0, width, false, &style);
                ratatui::widgets::Paragraph::new(rendered)
                    .render(Rect { x: area.x, y, width: area.width, height: 1 }, buf);
                drawn = Some(drawn.map_or((y, y), |(first, _)| (first, y)));
            }
            if let (Some(thread), Some((first, last))) = (item.thread, drawn) {
                hits.push((first, last, thread));
            }
        }
        drop(hits);
        self.render_scrollbar(area.right().saturating_sub(1), buf);
    }

    /// Whether keys reach the preview's cursor: the preview has focus, or the
    /// side panel does while threads are beside the code (its keys pick
    /// threads, moving the preview's cursor).
    fn has_active_focus(&self) -> bool {
        self.focused || (self.inline.rail_focused.get() && self.inline.beside.get())
    }

    /// The narrowest thread whose anchored lines contain `line`.
    fn narrowest_thread_at(&self, line: usize) -> Option<usize> {
        self.inline
            .threads
            .iter()
            .enumerate()
            .filter(|(_, t)| t.anchor_start <= line && line <= t.anchor_end)
            .min_by_key(|(_, t)| t.anchor_end - t.anchor_start)
            .map(|(i, _)| i)
    }

    /// Index of the thread whose bubble the cursor is on.
    fn cursor_thread(&self) -> Option<usize> {
        let id = self.inline.cursor_on.as_deref()?;
        self.inline.threads.iter().position(|t| t.root_id == id)
    }

    /// The thread the cursor is on: the bubble under the cursor, else the
    /// narrowest thread whose anchored lines contain the cursor line. Only
    /// while the preview has focus.
    fn focused_thread(&self) -> Option<usize> {
        if !self.has_active_focus() {
            return None;
        }
        if let Some(t) = self.cursor_thread() {
            return Some(t);
        }
        self.narrowest_thread_at(self.selected_line?)
    }

    /// Root id of the thread the cursor is on (see [`Self::focused_thread`]).
    pub fn focused_thread_id(&self) -> Option<&str> {
        self.focused_inline_thread().map(|t| t.root_id.as_str())
    }

    /// The thread under the cursor, if any.
    pub fn focused_inline_thread(&self) -> Option<&InlineThread> {
        self.focused_thread().map(|i| &self.inline.threads[i])
    }

    /// The line a thread's bubble sits under (its anchor end, clamped).
    fn thread_line(&self, thread: &InlineThread) -> usize {
        thread.anchor_end.min(self.line_count().saturating_sub(1))
    }

    /// Indices of threads whose bubbles sit under `line`, in display order.
    fn threads_under(&self, line: usize) -> Vec<usize> {
        (0..self.inline.threads.len())
            .filter(|&i| self.thread_line(&self.inline.threads[i]) == line)
            .collect()
    }

    /// [`Self::threads_under`], expanded ones only: the bubbles the cursor
    /// can stop on.
    fn bubbles_under(&self, line: usize) -> Vec<usize> {
        if self.inline.beside.get() {
            return Vec::new();
        }
        self.threads_under(line)
            .into_iter()
            .filter(|&i| !self.inline.folded.contains(&self.inline.threads[i].root_id))
            .collect()
    }

    /// `z`: on a bubble, fold that thread (the cursor returns to its line);
    /// on a code line with threads under it, fold them all, or unfold them
    /// all when every one is folded. Any other line of a thread's node
    /// toggles that thread. Returns `false` when there is nothing to
    /// fold, so the key can fall through.
    fn toggle_fold(&mut self) -> bool {
        // Beside the code, fold the picked thread's bubble in the side panel
        // and keep it picked.
        if self.inline.beside.get() {
            // Only replies fold here: a thread without any has nothing to hide.
            let Some(t) =
                self.focused_thread().filter(|&t| self.inline.threads[t].entries.len() > 1)
            else {
                return false;
            };
            let id = self.inline.threads[t].root_id.clone();
            if !self.inline.folded.remove(&id) {
                self.inline.folded.insert(id);
            }
            self.invalidate_layout();
            return true;
        }
        if let Some(t) = self.cursor_thread() {
            let id = self.inline.threads[t].root_id.clone();
            self.relayout_keeping_cursor(|preview| {
                preview.inline.folded.insert(id);
                preview.inline.cursor_on = None;
            });
            return true;
        }
        let Some(line) = self.selected_line else { return false };
        // The threads whose bubbles hang under this line, else (on an upper
        // line of a multi-line node) the narrowest thread anchored over it.
        let mut under = self.threads_under(line);
        if under.is_empty() {
            under.extend(self.narrowest_thread_at(line));
        }
        let ids: Vec<String> =
            under.into_iter().map(|i| self.inline.threads[i].root_id.clone()).collect();
        if ids.is_empty() {
            return false;
        }
        let all_folded = ids.iter().all(|id| self.inline.folded.contains(id));
        self.relayout_keeping_cursor(|preview| {
            for id in ids {
                if all_folded {
                    preview.inline.folded.remove(&id);
                } else {
                    preview.inline.folded.insert(id);
                }
            }
        });
        true
    }

    /// Clear `cursor_on` when its thread was removed or folded away.
    fn drop_hidden_cursor_bubble(&mut self) {
        if let Some(id) = self.inline.cursor_on.clone()
            && (self.cursor_thread().is_none()
                || (!self.inline.beside.get() && self.inline.folded.contains(&id)))
        {
            self.inline.cursor_on = None;
        }
    }

    /// Move the cursor one stop down: through each expanded bubble under the
    /// current line, then to the next line.
    fn cursor_down(&mut self) {
        let line_count = self.line_count();
        if line_count == 0 {
            return;
        }
        let Some(line) = self.selected_line else {
            self.selected_line = Some(0);
            return;
        };
        let bubbles = self.bubbles_under(line);
        let next_bubble = match self.cursor_thread() {
            Some(t) => bubbles.iter().position(|&b| b == t).and_then(|p| bubbles.get(p + 1)),
            None => bubbles.first(),
        };
        if let Some(&b) = next_bubble {
            self.inline.cursor_on = Some(self.inline.threads[b].root_id.clone());
        } else if line + 1 < line_count {
            self.inline.cursor_on = None;
            self.selected_line = Some(line + 1);
        }
    }

    /// Move the cursor one stop up: through the bubbles under the current
    /// line back to the line, then into the previous line's last bubble.
    fn cursor_up(&mut self) {
        let Some(line) = self.selected_line else {
            self.selected_line = Some(0);
            return;
        };
        if let Some(t) = self.cursor_thread().filter(|_| !self.inline.beside.get()) {
            let bubbles = self.bubbles_under(line);
            let previous = bubbles.iter().position(|&b| b == t).filter(|&p| p > 0);
            self.inline.cursor_on =
                previous.map(|p| self.inline.threads[bubbles[p - 1]].root_id.clone());
            return;
        }
        if line == 0 {
            return;
        }
        self.selected_line = Some(line - 1);
        self.inline.cursor_on =
            self.bubbles_under(line - 1).last().map(|&b| self.inline.threads[b].root_id.clone());
    }

    /// Move the cursor a whole code line while extending a visual selection,
    /// passing over comment bubbles.
    fn visual_line_step(&mut self, down: bool) {
        let Some(line) = self.selected_line else { return };
        let next = if down { line + 1 } else { line.wrapping_sub(1) };
        if next < self.line_count() {
            self.inline.cursor_on = None;
            self.selected_line = Some(next);
        }
    }

    /// Display rows the cursor covers: its bubble, or its code line.
    fn cursor_rows(&self) -> Option<(usize, usize)> {
        if let Some(rows) = self.picked_rail_rows() {
            return Some(rows);
        }
        if let Some(t) = self.cursor_thread()
            && let Some(rows) = self.layout().bubble_rows(t)
        {
            return Some(rows);
        }
        self.selected_line.map(|line| {
            let row = self.row_of(line);
            (row, row)
        })
    }

    /// Scroll just enough to show the cursor; a whole bubble when it fits.
    /// Scrolling up keeps it clear of the sticky headers.
    fn scroll_to_cursor(&mut self) {
        let Some((first, last)) = self.cursor_rows() else { return };
        let height = self.last_area.get().height as usize;
        if height == 0 {
            return;
        }
        let offset = self.scroll_offset.get() as usize;
        let target = if last >= offset + height {
            (last + 1).saturating_sub(height).min(first)
        } else {
            offset
        };
        // Either way, the cursor's first row must not be under a pinned
        // header; when it can't all fit, its beginning wins.
        let clear = self.clear_of_sticky(first, target, height);
        if clear != offset {
            self.scroll_offset.set(clear as u16);
        }
    }

    /// Source line drawn at display row `row`: a code line, or the line a
    /// bubble sits under.
    fn line_at_row(&self, layout: &RowLayout, row: usize) -> Option<usize> {
        match *layout.rows.get(row)? {
            DisplayRow::Code(line) => Some(line),
            DisplayRow::Bubble { thread, .. } => {
                self.inline.threads.get(thread).map(|t| self.thread_line(t))
            }
        }
    }

    /// Source lines pinned at the top of a `height`-row view scrolled to
    /// display row `offset`, outermost first: the first line of each
    /// container whose header has scrolled off while its body is on screen.
    ///
    /// Each pinned header covers one more row, so the line it has to enclose
    /// is the one drawn just below it. A container is pinned only while some
    /// of its body is still visible under its header; as its last line
    /// scrolls up, its header is let go.
    fn sticky_lines(&self, layout: &RowLayout, offset: usize, height: usize) -> Vec<usize> {
        let max = MAX_STICKY_HEADERS.min(height / 3);
        let scopes = self.scopes.borrow();
        let mut pinned = Vec::new();
        for scope in scopes.iter() {
            if pinned.len() >= max {
                break;
            }
            let top = offset + pinned.len();
            let Some(top_line) = self.line_at_row(layout, top) else { break };
            // Scopes are in document order: none further down starts above.
            if scope.start_line > top_line {
                break;
            }
            let below = self.line_at_row(layout, top + 1).unwrap_or(top_line);
            if layout.row_of(scope.start_line) < top && scope.end_line >= below {
                pinned.push(scope.start_line);
            }
        }
        pinned
    }

    /// Scroll up just enough that a cursor on screen is not under the
    /// sticky headers. A cursor the user scrolled off screen stays there.
    fn keep_cursor_clear_of_sticky(&self) {
        let Some((first, _)) = self.cursor_rows() else { return };
        let height = self.last_area.get().height as usize;
        let offset = self.visible_offset();
        if first < offset || first >= offset + height {
            return;
        }
        let clear = self.clear_of_sticky(first, offset, height);
        if clear != offset {
            tracing::trace!(target: "codemark::ui", offset, clear, "sticky headers: uncovering the cursor");
            self.scroll_offset.set(clear as u16);
        }
    }

    /// Draw the sticky headers over the top rows of `code_area`, on a
    /// darkened background so they read as pinned rather than as code.
    /// ANSI themes have no surface color; the last header is underlined
    /// instead to mark where the pinned band ends.
    fn render_sticky(&self, headers: Vec<Line<'static>>, code_area: Rect, buf: &mut Buffer) {
        let Some(last) = headers.len().checked_sub(1) else { return };
        let surface = crate::theme::palette().sunken();
        let width = code_area.width.saturating_sub(u16::from(self.scrollbar_in_pane()));
        for (k, line) in headers.into_iter().enumerate() {
            let row = Rect { y: code_area.y + k as u16, height: 1, width, ..code_area };
            let mut style = Style::default().bg(surface);
            if surface == Color::Reset && k == last {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            ratatui::widgets::Clear.render(row, buf);
            ratatui::widgets::Paragraph::new(line).style(style).render(row, buf);
        }
    }

    /// The largest scroll offset, no further down than `offset`, that shows
    /// display row `row` below the sticky headers.
    fn clear_of_sticky(&self, row: usize, offset: usize, height: usize) -> usize {
        let layout = self.layout();
        let mut offset = offset.min(row);
        while offset > 0 && row < offset + self.sticky_lines(&layout, offset, height).len() {
            offset -= 1;
        }
        offset
    }

    /// `n` / `N`: jump to the next (or previous) comment thread in display
    /// order, wrapping around. A folded target is unfolded so it can be read.
    /// Returns `false` when there are no threads.
    fn jump_to_thread(&mut self, forward: bool) -> bool {
        let count = self.inline.threads.len();
        if count == 0 {
            return false;
        }
        let beside = self.inline.beside.get();
        // The order threads are shown in: the side panel's beside the code,
        // display order inline.
        let order: Vec<usize> = if beside { self.rail_order() } else { (0..count).collect() };
        // The line each thread is reached at, in the same terms as `line`.
        let reach = |t: &InlineThread| if beside { t.anchor_start } else { self.thread_line(t) };
        let line = self.selected_line.unwrap_or(0);
        let position = match (self.cursor_thread(), forward) {
            (Some(t), forward) => {
                let at = order.iter().position(|&i| i == t).unwrap_or(0);
                if forward { (at + 1) % count } else { (at + count - 1) % count }
            }
            (None, true) => {
                order.iter().position(|&i| reach(&self.inline.threads[i]) >= line).unwrap_or(0)
            }
            (None, false) => order
                .iter()
                .rposition(|&i| reach(&self.inline.threads[i]) < line)
                .unwrap_or(count - 1),
        };
        let target = order[position];
        let id = self.inline.threads[target].root_id.clone();
        // Inline a folded bubble is unfolded so it can be read; beside the
        // code a folded thread still shows its root, so the fold stays.
        if !beside && self.inline.folded.remove(&id) {
            self.invalidate_layout();
        }
        let thread = &self.inline.threads[target];
        // Beside the code the bubble lines up with the node's first line, so
        // put the cursor there; inline, the bubble is under its last line.
        self.selected_line = Some(if self.inline.beside.get() {
            thread.anchor_start.min(self.line_count().saturating_sub(1))
        } else {
            self.thread_line(thread)
        });
        if beside {
            // The block cursor marks the node's first character.
            self.cursor_col = thread.start_col;
            self.clamp_cursor_col();
        }
        // A selection can't end on a bubble: leave visual mode.
        self.visual_anchor = None;
        self.inline.cursor_on = Some(id);
        self.scroll_to_cursor();
        true
    }

    /// `Z`: fold every thread, or unfold them all when all are folded.
    fn toggle_fold_all(&mut self) -> bool {
        // Beside the code only threads with replies fold.
        let beside = self.inline.beside.get();
        let ids: Vec<String> = self
            .inline
            .threads
            .iter()
            .filter(|t| !beside || t.entries.len() > 1)
            .map(|t| t.root_id.clone())
            .collect();
        if ids.is_empty() {
            return false;
        }
        let all_folded = ids.iter().all(|id| self.inline.folded.contains(id));
        self.relayout_keeping_cursor(|preview| {
            if all_folded {
                preview.inline.folded.clear();
            } else {
                preview.inline.folded.extend(ids);
            }
        });
        true
    }

    /// Put the cursor on whatever is drawn at screen row `y`: a code line or
    /// a comment bubble. Returns whether the row held anything.
    fn click_row(&mut self, y: u16) -> bool {
        let area = self.last_area.get();
        let height = area.height as usize;
        let offset =
            (self.scroll_offset.get() as usize).min(self.scroll_rows().saturating_sub(height));
        self.scroll_offset.set(offset as u16);
        let screen_row = y.saturating_sub(area.y) as usize;
        // A click places the cursor, as in vim: it ends a `v` selection
        // rather than stretching it to wherever the click landed.
        let pinned = self.sticky_lines(&self.layout(), offset, height);
        if let Some(&line) = pinned.get(screen_row) {
            // A sticky header stands for its container's first line: go there.
            self.visual_anchor = None;
            self.selected_line = Some(line);
            self.inline.cursor_on = None;
            self.clamp_cursor_col();
            self.scroll_to_cursor();
            return true;
        }
        let row = offset + screen_row;
        let Some(&display_row) = self.layout().rows.get(row) else { return false };
        self.visual_anchor = None;
        match display_row {
            DisplayRow::Code(line) => {
                self.selected_line = Some(line);
                self.inline.cursor_on = None;
                self.clamp_cursor_col();
            }
            DisplayRow::Bubble { thread, .. } => {
                let thread = &self.inline.threads[thread];
                self.selected_line = Some(self.thread_line(thread));
                self.inline.cursor_on = Some(thread.root_id.clone());
            }
        }
        true
    }

    /// Apply `change` (which alters threads or folds), then shift the scroll
    /// offset so the cursor's line stays on the same screen row even when
    /// rows above it appeared or vanished.
    fn relayout_keeping_cursor(&mut self, change: impl FnOnce(&mut Self)) {
        let anchor = self.selected_line.unwrap_or(0);
        let screen_row = self.row_of(anchor) as i64 - self.scroll_offset.get() as i64;
        change(self);
        self.invalidate_layout();
        self.drop_hidden_cursor_bubble();
        let height = self.last_area.get().height as usize;
        if height == 0 {
            // No frame yet, so no screen position to keep.
            return;
        }
        let max_offset = self.scroll_rows().saturating_sub(height) as i64;
        self.scroll_offset
            .set((self.row_of(anchor) as i64 - screen_row).clamp(0, max_offset) as u16);
        // New bubble rows can put the cursor's line in a container's body as
        // seen from the top row, pinning its header over the cursor.
        self.keep_cursor_clear_of_sticky();
    }

    fn invalidate_layout(&self) {
        self.inline.layout_gen.set(self.inline.layout_gen.get().wrapping_add(1));
    }

    /// Room for bubble text at the current width; `0` before the first render
    /// (no wrapping). Always reserves the scrollbar column so the width does
    /// not depend on the row count it determines.
    fn bubble_text_width(&self) -> usize {
        let width = self.last_area.get().width as usize;
        if width == 0 {
            return 0;
        }
        width.saturating_sub(self.gutter_width() as usize + 1 + BUBBLE_CHROME).max(1)
    }

    /// The display-row layout, rebuilt if code, threads, folds or width changed.
    fn layout(&self) -> std::cell::Ref<'_, RowLayout> {
        let key = (self.inline.layout_gen.get(), self.bubble_text_width());
        let previous = self.inline.layout_key.get();
        if previous != Some(key) {
            // Only the width changed (a resize): bubbles re-wrap, so rows above
            // the cursor can grow or shrink. Note where the cursor sits on
            // screen to put it back there.
            let resized = previous.is_some_and(|(generation, _)| generation == key.0);
            let cursor_screen_row = resized
                .then(|| self.cursor_first_row(&self.inline.layout.borrow()))
                .flatten()
                .map(|row| row as i64 - self.scroll_offset.get() as i64);
            // Beside the code, threads take no rows in the preview.
            let threads: &[InlineThread] =
                if self.inline.beside.get() { &[] } else { &self.inline.threads };
            let layout = build_layout(self.line_count(), threads, &self.inline.folded, key.1);
            if let Some(screen_row) = cursor_screen_row
                && let Some(row) = self.cursor_first_row(&layout)
            {
                let height = self.last_area.get().height as usize;
                let max_offset = layout.total_rows().saturating_sub(height) as i64;
                self.scroll_offset.set((row as i64 - screen_row).clamp(0, max_offset) as u16);
            }
            *self.inline.layout.borrow_mut() = layout;
            self.inline.layout_key.set(Some(key));
        }
        self.inline.layout.borrow()
    }

    /// First display row of the cursor in `layout`: its bubble's top row, or
    /// its code line.
    fn cursor_first_row(&self, layout: &RowLayout) -> Option<usize> {
        if let Some(t) = self.cursor_thread()
            && let Some((first, _)) = layout.bubble_rows(t)
        {
            return Some(first);
        }
        self.selected_line.map(|line| layout.row_of(line))
    }

    /// Display row of source line `line`.
    fn row_of(&self, line: usize) -> usize {
        self.layout().row_of(line)
    }

    /// Display rows: source lines plus expanded bubble rows.
    fn total_rows(&self) -> usize {
        self.layout().total_rows()
    }
}

impl Component for CodePreview {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        // Render file header if set, and offset code area accordingly
        let code_area = if let Some(ref header) = self.file_header {
            if area.height < 2 {
                // Not enough room for header + code
                area
            } else {
                let header_area = Rect { height: 1, ..area };
                let code_area =
                    Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area };

                let header_line = Line::from(Span::styled(
                    format!(" {}", header),
                    Style::default()
                        .fg(crate::theme::palette().accent)
                        .add_modifier(Modifier::BOLD),
                ));
                ratatui::widgets::Paragraph::new(header_line).render(header_area, buf);

                code_area
            }
        } else {
            area
        };

        // Store the code area (not full area) so scroll calculations use the correct height
        let previous_height = self.last_area.get().height;
        self.last_area.set(code_area);
        // A taller pane can pin more headers, one of them over the cursor.
        // The first frame counts too: a range jumped to before it was placed
        // without knowing which headers this height pins.
        if previous_height != code_area.height {
            self.keep_cursor_clear_of_sticky();
        }
        // Only the code is mouse-selectable, not the line number gutter or
        // the scrollbar column.
        crate::selection::register_content_region(
            code_area,
            Rect {
                x: code_area.x + self.gutter_width(),
                width: code_area
                    .width
                    .saturating_sub(self.gutter_width() + u16::from(self.scrollbar_in_pane())),
                ..code_area
            },
        );

        let cached = self.cached_lines.borrow();
        let selected_range = self.selected_range;
        let height = code_area.height as usize;
        let layout = self.layout();
        // Beside the code the view can scroll past the file's end to show the
        // whole comment list.
        let list_len = self.scroll_rows();
        let palette = crate::theme::palette();
        let focused_thread = self.focused_thread();
        let gutter = self.gutter_width() as usize;
        let row_width = code_area.width as usize;
        let h_scroll = self.follow_cursor_horizontally(self.content_width());

        // Comment sign per line with threads under it: `▾` while any is
        // expanded, `▸` when all are folded.
        let mut comment_signs: HashMap<usize, bool> = HashMap::new();
        // Beside the code, the sign marks the line the bubble lines up with.
        let beside = self.inline.beside.get();
        // Lines with a thread waiting on its agent: the sign spins instead,
        // so a pending answer shows even while its bubble is folded.
        let mut spinning_lines: HashSet<usize> = HashSet::new();
        for t in &self.inline.threads {
            let line = if beside {
                t.anchor_start.min(self.line_count().saturating_sub(1))
            } else {
                self.thread_line(t)
            };
            let expanded = !self.inline.folded.contains(&t.root_id);
            *comment_signs.entry(line).or_default() |= expanded;
            if t.agent.as_ref().and_then(|a| a.pending.as_ref()).is_some_and(|p| p.spins()) {
                spinning_lines.insert(line);
            }
        }
        let cursor_thread = self.cursor_thread().filter(|_| self.has_active_focus());

        // Build only the visible rows: the paragraph is rendered pre-scrolled.
        // Clamp to the content: an offset set before the first frame (no
        // height known yet) or before bubbles were folded can overshoot, which
        // would hide the top of a file that fits on screen.
        let offset = (self.scroll_offset.get() as usize).min(list_len.saturating_sub(height));
        let mut text_lines = Vec::with_capacity(height);
        // Visible bubble rows per thread, as (screen row, whether it is the
        // box's top or bottom edge), for mouse selection below.
        let mut bubble_rows: HashMap<usize, Vec<(u16, bool)>> = HashMap::new();
        for display_row in layout.rows.iter().skip(offset).take(height) {
            match *display_row {
                DisplayRow::Code(i) => {
                    let Some(line) = cached.get(i) else { continue };
                    let in_range =
                        selected_range.is_some_and(|(start, end)| i >= start && i <= end);
                    // Sign column: ┃ (marker colour) for lines in the bookmark range.
                    let (sign, sign_color) =
                        if in_range { ("┃", palette.marker) } else { (" ", palette.dim) };
                    let mut new_spans = vec![Span::styled(sign, Style::default().fg(sign_color))];
                    // The cached line is range sign, line number, comment sign,
                    // separator, then content: swap in both signs.
                    new_spans.extend(line.spans.get(1).cloned());
                    new_spans.push(match comment_signs.get(&i) {
                        Some(_) if spinning_lines.contains(&i) => Span::styled(
                            super::inline_comments::spinner_frame(),
                            Style::default().fg(palette.accent),
                        ),
                        // Beside the code nothing folds into the gutter, so
                        // the sign only marks the line.
                        Some(_) if beside => Span::styled("●", Style::default().fg(palette.accent)),
                        Some(true) => Span::styled("▾", Style::default().fg(palette.accent)),
                        Some(false) => Span::styled("▸", Style::default().fg(palette.accent)),
                        None => Span::raw(" "),
                    });
                    // Span 3 is the gutter's separator: only code scrolls.
                    new_spans.extend(line.spans.get(3).cloned());
                    new_spans.extend(skip_cells(line.spans.iter().skip(4), h_scroll));
                    text_lines.push(Line::from(new_spans));
                }
                DisplayRow::Bubble { thread, row } => {
                    let focused = focused_thread == Some(thread);
                    let style = BubbleStyle {
                        border: if focused { palette.marker } else { palette.gray },
                        text: palette.emphasis,
                        dim: palette.dim,
                        accent: palette.accent,
                        warning: palette.warning,
                        error: palette.error,
                    };
                    let bubble_line = &layout.bubbles[thread][row];
                    bubble_rows.entry(thread).or_default().push((
                        code_area.y + text_lines.len() as u16,
                        matches!(bubble_line, BubbleLine::Top { .. } | BubbleLine::Bottom),
                    ));
                    text_lines.push(render_bubble_line(
                        bubble_line,
                        gutter,
                        // Leave the last column to the scrollbar.
                        row_width.saturating_sub(1),
                        focused,
                        &style,
                    ));
                }
            }
        }

        // Each visible bubble is selectable on its own, over the code region:
        // its rows as the pane, the text between `│ ` and ` │` on its body
        // rows as the content.
        let box_x = code_area.x + gutter as u16 + 1;
        let box_width = row_width.saturating_sub(1).saturating_sub(gutter + 1).max(6) as u16;
        for rows in bubble_rows.values() {
            let (Some(&(top, _)), Some(&(bottom, _))) = (rows.first(), rows.last()) else {
                continue;
            };
            // The whole rows: a press beside the box (the gutter) is still
            // on the bubble, not on code.
            let pane = Rect { y: top, height: bottom - top + 1, ..code_area };
            let body: Vec<u16> = rows.iter().filter(|(_, edge)| !edge).map(|(y, _)| *y).collect();
            let content = match (body.first(), body.last()) {
                (Some(&first), Some(&last)) => Some(Rect {
                    x: box_x + 2,
                    y: first,
                    width: box_width.saturating_sub(4),
                    height: last - first + 1,
                }),
                _ => None,
            };
            crate::selection::register_region(pane.intersection(code_area), content);
        }
        // The sticky headers are code drawn over whatever scrolled under
        // them, bubbles included: a drag from one selects as code. The band
        // is only the hit area; the bounds are the whole code, so the drag
        // can carry on into the lines below.
        let pinned = self.sticky_lines(&layout, offset, height);
        if !pinned.is_empty() {
            let band = Rect { height: pinned.len() as u16, ..code_area };
            crate::selection::register_region(
                band,
                Some(Rect {
                    x: code_area.x + self.gutter_width(),
                    width: code_area
                        .width
                        .saturating_sub(self.gutter_width() + u16::from(self.scrollbar_in_pane())),
                    ..code_area
                }),
            );
        }

        // The focused comment's node as (display row, from cell, to cell).
        let node_rows: Vec<(usize, usize, usize)> = focused_thread
            .map(|t| {
                let t = &self.inline.threads[t];
                block_cells(&self.code, (t.anchor_start, t.start_col), (t.anchor_end, t.end_col))
                    .into_iter()
                    .map(|(line, from, to)| (layout.row_of(line), from, to))
                    .collect()
            })
            .unwrap_or_default();
        // The visual selection, end column included.
        let visual_rows: Vec<(usize, usize, usize)> = self
            .visual_selection()
            .filter(|_| self.focused)
            .map(|(start, (end_line, end_col))| {
                span_cells(&self.code, start, (end_line, end_col + 1))
                    .into_iter()
                    .map(|(line, from, to)| (layout.row_of(line), from, to))
                    .collect()
            })
            .unwrap_or_default();
        // The cursor is on a code line, or on a bubble (shown by its border).
        let cursor_bubble = cursor_thread.and_then(|t| layout.bubble_rows(t));
        let cursor_row =
            self.selected_line.filter(|_| cursor_bubble.is_none()).map(|line| layout.row_of(line));
        // A thread picked beside the code (`n` / `N`, a click in the side
        // list) already shows its node; the cursor line's background over it
        // just muddies it, so only the block cursor marks the spot until the
        // cursor moves off the thread.
        let picked_beside = self.inline.beside.get() && cursor_thread.is_some();
        let selected_row = cursor_row.filter(|_| !picked_beside);
        let search_cells = self.visible_search_cells(&layout, offset, height);
        // Sticky headers, drawn over the top rows last. The cursor never
        // sits under them (see `scroll_to_cursor`), so nothing is lost.
        let sticky: Vec<Line<'static>> = pinned
            .into_iter()
            .filter_map(|i| {
                let line = cached.get(i)?;
                // No range or comment sign: the header only names its scope.
                let mut spans = vec![Span::raw(" ")];
                spans.extend(line.spans.get(1).cloned());
                spans.push(Span::raw(" "));
                spans.extend(line.spans.get(3).cloned());
                spans.extend(skip_cells(line.spans.iter().skip(4), h_scroll));
                Some(Line::from(spans))
            })
            .collect();
        drop(layout);
        drop(cached); // Drop cached before rendering

        ratatui::widgets::Paragraph::new(text_lines).render(code_area, buf);

        let paint_row = |buf: &mut Buffer, row: usize, color: Color| {
            if row >= offset && row - offset < height {
                let y = code_area.y + (row - offset) as u16;
                for x in code_area.left()..code_area.right() {
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_bg(color);
                    }
                }
            }
        };

        // Highlight the selected line's full-width background so it reads the
        // same as the list panes' selected row (see `crate::theme::SELECTION_BG`).
        // Painted after the paragraph and before the scrollbar so the scrollbar
        // thumb keeps its own styling on the highlighted row.
        if let Some(row) = selected_row {
            paint_row(buf, row, crate::theme::SELECTION_BG);
        }
        // The focused comment's node, over the cursor line's background: its
        // exact characters on one line, or one unbroken block from its first
        // character to its last across several (see `block_cells`).
        let code_x = code_area.x + self.gutter_width();
        let code_right = code_area.right().saturating_sub(u16::from(self.scrollbar_in_pane()));
        let paint_cells = |buf: &mut Buffer, rows: &[(usize, usize, usize)], color: Color| {
            for &(row, from, to) in rows {
                if row < offset || row - offset >= height {
                    continue;
                }
                let y = code_area.y + (row - offset) as u16;
                // Cells scrolled off the left edge are not drawn.
                let (from, to) = (from.max(h_scroll), to.max(from + 1).max(h_scroll));
                for col in from..to {
                    let Ok(col) = u16::try_from(col - h_scroll) else { break };
                    let x = code_x.saturating_add(col);
                    if x >= code_right {
                        break;
                    }
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_bg(color);
                    }
                }
            }
        };
        paint_cells(buf, &node_rows, crate::theme::COMMENT_ANCHOR_BG);
        // Search matches over the node; the current one brighter.
        for (row, from, to, current) in search_cells {
            let color = if current {
                crate::theme::SEARCH_CURRENT_BG
            } else {
                crate::theme::SEARCH_MATCH_BG
            };
            paint_cells(buf, &[(row, from, to)], color);
        }
        // The visual selection sits over the node so its extent stays visible.
        paint_cells(buf, &visual_rows, crate::theme::VISUAL_BG);

        // Draw the block cursor on the focused row/column. Painted on top of the
        // selection background by reversing the cell under the cursor, so it
        // keeps the underlying character and stays theme-independent.
        if ((self.focused && self.selection_mode) || picked_beside)
            && let Some(row) = cursor_row
            && row >= offset
        {
            let screen_row = (row - offset) as u16;
            // Terminal cells, like the selection: `界` takes two.
            let line = self.code.lines().nth(self.selected_line.unwrap_or(0)).unwrap_or("");
            let cell = cells_before(line, self.cursor_col).saturating_sub(h_scroll);
            let x = code_area.x + self.gutter_width() + cell as u16;
            if screen_row < code_area.height && x < code_area.right() {
                let y = code_area.y + screen_row;
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                }
            }
        }

        self.render_sticky(sticky, code_area, buf);

        // Beside the code the scrollbar sits at the far right of the side
        // list, so code and comments read as one viewport.
        if !self.rail_shown() {
            self.render_scrollbar(code_area.right().saturating_sub(1), buf);
        }
    }

    fn handle_event(&mut self, event: &Event) -> bool {
        let handled = self.handle_input(event);
        if handled && matches!(event, Event::Key(_) | Event::Mouse(_)) {
            self.user_moved = true;
        }
        handled
    }

    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        if focused {
            self.selection_mode |= self.search_column;
        } else {
            self.selection_mode = false;
            self.visual_anchor = None;
        }
    }
}

/// Character classes for word motions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Blank,
    Word,
    Punct,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Blank
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// Terminal cells taken by the first `col` chars of `text`: `界` takes two
/// cells, a combining mark none, a joined emoji sequence two. The one width
/// measure for drawing the cursor, bounding it, and painting spans.
/// [`cells_before`] for increasing columns of one line, walking it once.
/// Cells are summed grapheme by grapheme, as ratatui lays text out:
/// measuring a whole prefix in one go disagrees with what is drawn (`لا`
/// measures one cell but draws as two). Only the grapheme holding the
/// column, when a column splits one (`/👩` in `👩‍💻`), is measured up to it.
struct CellCursor<'a> {
    text: &'a str,
    /// Byte offset of char column `col`.
    byte: usize,
    col: usize,
    /// Byte offset where the grapheme holding `byte` starts.
    grapheme: usize,
    /// Cells before `grapheme`.
    cells: usize,
}

impl<'a> CellCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, byte: 0, col: 0, grapheme: 0, cells: 0 }
    }

    /// Cells before char column `col`; `col` must not decrease between calls.
    fn cells_before(&mut self, col: usize) -> usize {
        use unicode_segmentation::UnicodeSegmentation;
        let rest = &self.text[self.byte..];
        self.byte +=
            rest.char_indices().nth(col.saturating_sub(self.col)).map_or(rest.len(), |(i, _)| i);
        self.col = self.col.max(col);
        for g in self.text[self.grapheme..].graphemes(true) {
            if self.grapheme + g.len() > self.byte {
                break;
            }
            self.cells += unicode_width::UnicodeWidthStr::width(g);
            self.grapheme += g.len();
        }
        self.cells + unicode_width::UnicodeWidthStr::width(&self.text[self.grapheme..self.byte])
    }
}

fn cells_before(text: &str, col: usize) -> usize {
    CellCursor::new(text).cells_before(col)
}

/// Cells `text` takes when drawn: [`cells_before`] its end.
fn line_cells(text: &str) -> usize {
    cells_before(text, usize::MAX)
}

/// `spans` with their first `cells` terminal cells dropped, for drawing a
/// horizontally scrolled line. Steps over whole graphemes, so a joined emoji
/// counts as the two cells [`cells_before`] gives it. A wide grapheme cut by
/// the left edge becomes spaces so the rest of the line keeps its columns.
fn skip_cells<'a>(
    spans: impl Iterator<Item = &'a Span<'static>>,
    cells: usize,
) -> Vec<Span<'static>> {
    use unicode_segmentation::UnicodeSegmentation;
    let spans: Vec<&Span<'static>> = spans.collect();
    if cells == 0 {
        return spans.into_iter().cloned().collect();
    }
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    // Byte offset where the kept text starts, and the cells it overshoots by.
    let mut skipped = 0;
    let mut cut = text.len();
    for (i, g) in text.grapheme_indices(true) {
        if skipped >= cells {
            cut = i;
            break;
        }
        skipped += unicode_width::UnicodeWidthStr::width(g);
    }
    // Pad goes on the first kept span, in its style.
    let mut pad = skipped.saturating_sub(cells);
    let mut out = Vec::new();
    let mut start = 0;
    for span in spans {
        let end = start + span.content.len();
        if end > cut {
            let mut kept = " ".repeat(std::mem::take(&mut pad));
            kept.push_str(&span.content[cut.max(start) - start..]);
            out.push(Span::styled(kept, span.style));
        }
        start = end;
    }
    out
}

/// The span from `(line, col)` to `(line, col)` (end exclusive, columns in
/// chars) as `(line, from cell, to cell)` per line. Leading and middle lines
/// run to the line's end; middle and trailing lines start at column 0.
fn span_cells(
    code: &str,
    (start_line, start_col): (usize, usize),
    (end_line, end_col): (usize, usize),
) -> Vec<(usize, usize, usize)> {
    code.lines()
        .enumerate()
        .skip(start_line)
        .take((end_line + 1).saturating_sub(start_line))
        .map(|(line, text)| {
            let from = if line == start_line { start_col } else { 0 };
            let to = if line == end_line { end_col } else { text.chars().count() };
            (line, cells_before(text, from), cells_before(text, to))
        })
        .collect()
}

/// Like [`span_cells`], but shaped as one continuous block: a node on one
/// line keeps its exact cells, while a multi-line node runs from its first
/// character to the right edge, covers the lines between completely
/// (indentation, blank lines and all), and ends at its last character. A
/// `to` of `usize::MAX` means "to the edge of the code area".
fn block_cells(
    code: &str,
    (start_line, start_col): (usize, usize),
    (end_line, end_col): (usize, usize),
) -> Vec<(usize, usize, usize)> {
    if start_line >= end_line {
        return span_cells(code, (start_line, start_col), (end_line, end_col));
    }
    let mut lines = code.lines();
    let cells = |line: Option<&str>, col: usize| line.map_or(0, |text| cells_before(text, col));
    let first = cells(lines.nth(start_line), start_col);
    let last = cells(lines.nth(end_line - start_line - 1), end_col);
    // A node ending at column 0 stops at the line break before it.
    std::iter::once((start_line, first, usize::MAX))
        .chain((start_line + 1..end_line).map(|line| (line, 0, usize::MAX)))
        .chain((last > 0).then_some((end_line, 0, last)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeRegistry;

    /// Collect the foreground color of every cached span, so two highlight
    /// passes can be compared.
    fn span_colors(preview: &CodePreview) -> Vec<Option<Color>> {
        preview
            .cached_lines
            .borrow()
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.style.fg))
            .collect()
    }

    /// Render the preview into a fresh buffer of the given size.
    fn render_to_buffer(preview: &CodePreview, width: u16, height: u16) -> Buffer {
        let area = Rect { x: 0, y: 0, width, height };
        let mut buf = Buffer::empty(area);
        preview.render(area, &mut buf);
        buf
    }

    /// The background color of the first cell on a given row.
    fn row_bg(buf: &Buffer, y: u16) -> Color {
        buf.cell((0, y)).expect("cell within bounds").style().bg.unwrap_or(Color::Reset)
    }

    /// The rendered character at (x, y).
    fn cell_symbol(buf: &Buffer, x: u16, y: u16) -> String {
        buf.cell((x, y)).expect("cell within bounds").symbol().to_string()
    }

    /// Whether the cell at (x, y) carries the reversed (cursor) modifier.
    fn cell_reversed(buf: &Buffer, x: u16, y: u16) -> bool {
        buf.cell((x, y))
            .expect("cell within bounds")
            .style()
            .add_modifier
            .contains(Modifier::REVERSED)
    }

    /// Send a single character key to the preview.
    fn press(preview: &mut CodePreview, c: char) -> bool {
        preview.handle_event(&Event::Key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char(c),
        )))
    }

    #[test]
    fn navigation_keys_unhandled_when_not_in_selection_mode() {
        let mut preview = CodePreview::new("one\ntwo\n", "txt");
        preview.set_focus(true);
        // Select the first line
        assert!(press(&mut preview, 'j'));

        // h and l return false (unhandled) when selection mode is off
        assert!(!press(&mut preview, 'h'));
        assert!(!press(&mut preview, 'l'));

        // Left and Right return false when selection mode is off
        let press_key = |preview: &mut CodePreview, code: ratatui::crossterm::event::KeyCode| {
            preview.handle_event(&Event::Key(ratatui::crossterm::event::KeyEvent::from(code)))
        };
        assert!(!press_key(&mut preview, ratatui::crossterm::event::KeyCode::Left));
        assert!(!press_key(&mut preview, ratatui::crossterm::event::KeyCode::Right));

        // Enter selection mode
        assert!(press(&mut preview, 'v'));

        // Now they return true (handled)
        assert!(press_key(&mut preview, ratatui::crossterm::event::KeyCode::Right));
        assert!(press_key(&mut preview, ratatui::crossterm::event::KeyCode::Left));
    }

    #[test]
    fn hl_moves_cursor_column_and_renders_block_cursor() {
        let code = "one\ntwo\nthree\nfour\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);
        // Establish the rendered area so column clamping has a width to work with.
        render_to_buffer(&preview, 30, 4);

        // No cursor row until the user starts navigating: h/l are no-ops.
        assert!(!press(&mut preview, 'h'));
        assert!(!press(&mut preview, 'l'));
        assert_eq!(preview.cursor_col, 0);

        // Select the first line, then enter selection mode to walk the cursor right with `l`.
        assert!(press(&mut preview, 'j'));
        assert_eq!(preview.selected_line, Some(0));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'l'));
        assert!(press(&mut preview, 'l'));
        assert_eq!(preview.cursor_col, 2);

        // The block cursor is rendered (reversed) at gutter + cursor_col.
        let buf = render_to_buffer(&preview, 30, 4);
        assert!(cell_reversed(&buf, preview.gutter_width() + 2, 0));

        // `h` walks it back, saturating at column 0.
        assert!(press(&mut preview, 'h'));
        assert!(press(&mut preview, 'h'));
        assert!(press(&mut preview, 'h'));
        assert_eq!(preview.cursor_col, 0);
    }

    #[test]
    fn v_selects_a_range_with_word_and_line_motions() {
        let code = "    let total = sum(items);\nnext();\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 4);
        assert!(press(&mut preview, 'j'));
        assert_eq!(preview.visual_selection(), None);

        // From a plain line cursor, `v` starts at the first non-blank char.
        assert!(press(&mut preview, 'v'));
        assert_eq!(preview.visual_selection(), Some(((0, 4), (0, 4))));
        assert!(press(&mut preview, 'e'));
        assert_eq!(preview.visual_selection(), Some(((0, 4), (0, 6))), "end of `let`");
        assert!(press(&mut preview, 'w'));
        assert!(press(&mut preview, 'w'));
        assert!(press(&mut preview, 'w'));
        assert_eq!(preview.cursor_col, 16, "start of `sum`");
        assert!(press(&mut preview, 'b'));
        assert_eq!(preview.cursor_col, 14, "back to `=`");
        assert!(press(&mut preview, '$'));
        assert_eq!(preview.visual_selection(), Some(((0, 4), (0, 26))), "through `;`");
        assert!(press(&mut preview, '0'));
        assert_eq!(preview.visual_selection(), Some(((0, 0), (0, 4))), "ordered ends");
        assert!(press(&mut preview, '^'));
        assert_eq!(preview.cursor_col, 4);

        // Esc leaves visual mode but keeps the column cursor; `v` again
        // starts a new selection where the cursor is.
        assert!(press(&mut preview, 'l'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Esc));
        assert_eq!(preview.visual_selection(), None);
        assert_eq!(preview.cursor_position(), Some((0, Some(5))));
        assert!(press(&mut preview, 'v'));
        assert_eq!(preview.visual_selection(), Some(((0, 5), (0, 5))));
        assert!(press(&mut preview, 'v'), "v toggles visual off");
        assert_eq!(preview.visual_selection(), None);
    }

    #[test]
    fn word_motions_fall_through_without_a_column_cursor() {
        let mut preview = CodePreview::new("one two\n", "txt");
        preview.set_focus(true);
        assert!(press(&mut preview, 'j'));
        for c in ['w', 'b', 'e', '0', '$'] {
            assert!(!press(&mut preview, c), "{c} is free for other bindings");
        }
    }

    #[test]
    fn visual_selection_spans_lines_and_is_painted() {
        let code = "fn a() {\n    let x = 1;\n    x\n}\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 6);
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'w'));
        assert!(press(&mut preview, 'j'));
        assert_eq!(preview.visual_selection(), Some(((1, 4), (2, 4))));

        let buf = render_to_buffer(&preview, 40, 6);
        let gutter = preview.gutter_width();
        let painted = |y: u16| -> Vec<u16> {
            (gutter..40).filter(|&x| buf[(x, y)].bg == crate::theme::VISUAL_BG).collect()
        };
        assert_eq!(painted(1), (gutter + 4..gutter + 14).collect::<Vec<_>>(), "`let x = 1;`");
        assert_eq!(painted(2), (gutter..gutter + 5).collect::<Vec<_>>(), "line start to `x`");
        assert!(painted(0).is_empty() && painted(3).is_empty());

        // Losing focus drops the selection.
        preview.set_focus(false);
        assert_eq!(preview.visual_selection(), None);
    }

    #[test]
    fn cursor_moves_before_first_render() {
        // `last_area` is unset (0x0) until the first render. The cursor must
        // still move on h/l rather than being pinned to column 0 by a zero
        // content width.
        let mut preview = CodePreview::new("one\ntwo\n", "txt");
        preview.set_focus(true);
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'l'));
        assert_eq!(preview.cursor_col, 1);
    }

    #[test]
    fn cursor_col_clamps_to_shorter_line_on_vertical_move() {
        // Line 2 ("three") is longer than line 1 ("two").
        let code = "one\ntwo\nthree\nfour\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 30, 4);

        // Move to "three" and push the cursor near its end.
        press(&mut preview, 'j');
        press(&mut preview, 'j');
        press(&mut preview, 'j');
        assert_eq!(preview.selected_line, Some(2));
        // The column cursor alone (Enter) may sit just past the line's end.
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        for _ in 0..5 {
            press(&mut preview, 'l');
        }
        assert_eq!(preview.cursor_col, 5); // end of "three"

        // Moving up to "two" clamps the column to that line's length.
        press(&mut preview, 'k');
        assert_eq!(preview.selected_line, Some(1));
        assert_eq!(preview.cursor_col, 3); // end of "two"
    }

    #[test]
    fn gutter_width_grows_past_999_lines_and_cursor_tracks_it() {
        // Up to 999 lines the line-number field is 3 digits:
        // gutter = range sign + 3 + space + comment sign + space.
        let small: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        let preview = CodePreview::new(small, "txt");
        assert_eq!(preview.gutter_width(), 7);

        // At 1000+ lines the field widens to 4 digits, so the gutter (and the
        // cursor's x offset) must grow with it rather than stay pinned at 7.
        let big: String = (1..=1000).map(|n| format!("line {n}\n")).collect();
        let mut preview = CodePreview::new(big, "txt");
        assert_eq!(preview.gutter_width(), 8);

        preview.set_focus(true);
        render_to_buffer(&preview, 40, 6);
        press(&mut preview, 'j');
        press(&mut preview, 'v');
        press(&mut preview, 'l');
        let buf = render_to_buffer(&preview, 40, 6);
        let gutter = preview.gutter_width();

        // Verify against the *actual rendered characters*, not just the formula:
        // line 1 ("line 1") must be padded so its content starts exactly at the
        // gutter boundary even though it is a 1-3 digit number in a 4-digit file.
        assert_eq!(cell_symbol(&buf, gutter, 0), "l"); // column 0
        assert_eq!(cell_symbol(&buf, gutter + 1, 0), "i"); // column 1
        // The cursor (column 1) lands on that character.
        assert!(cell_reversed(&buf, gutter + 1, 0));
    }

    #[test]
    fn cursor_only_renders_when_focused() {
        let code = "one\ntwo\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 30, 2);
        press(&mut preview, 'j');
        press(&mut preview, 'v');
        press(&mut preview, 'l');

        let buf = render_to_buffer(&preview, 30, 2);
        assert!(cell_reversed(&buf, preview.gutter_width() + 1, 0));

        // Blur the pane: the cursor disappears.
        preview.set_focus(false);
        let buf = render_to_buffer(&preview, 30, 2);
        assert!(!cell_reversed(&buf, preview.gutter_width() + 1, 0));
    }

    #[test]
    fn jk_moves_selected_line_and_highlights_it() {
        let code = "one\ntwo\nthree\nfour\n";
        let mut preview = CodePreview::new(code, "txt");
        preview.set_focus(true);

        // No selection yet: nothing is highlighted.
        let buf = render_to_buffer(&preview, 20, 4);
        for y in 0..4 {
            assert_ne!(row_bg(&buf, y), crate::theme::SELECTION_BG);
        }

        // `j` selects the first line; it is highlighted with the shared color.
        let down = Event::Key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('j'),
        ));
        assert!(preview.handle_event(&down));
        assert_eq!(preview.selected_line, Some(0));
        let buf = render_to_buffer(&preview, 20, 4);
        assert_eq!(row_bg(&buf, 0), crate::theme::SELECTION_BG);
        assert_ne!(row_bg(&buf, 1), crate::theme::SELECTION_BG);

        // `j` again moves the highlight down a row.
        assert!(preview.handle_event(&down));
        assert_eq!(preview.selected_line, Some(1));
        let buf = render_to_buffer(&preview, 20, 4);
        assert_ne!(row_bg(&buf, 0), crate::theme::SELECTION_BG);
        assert_eq!(row_bg(&buf, 1), crate::theme::SELECTION_BG);

        // `k` moves it back up.
        let up = Event::Key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('k'),
        ));
        assert!(preview.handle_event(&up));
        assert_eq!(preview.selected_line, Some(0));
        let buf = render_to_buffer(&preview, 20, 4);
        assert_eq!(row_bg(&buf, 0), crate::theme::SELECTION_BG);
    }

    #[test]
    fn clear_selection_removes_range_highlight_and_gutter() {
        let code = "one\ntwo\nthree\nfour\n";
        let mut preview = CodePreview::new(code, "txt");

        // Selecting a range highlights it and draws the gutter bar.
        preview.jump_to_range(1, Some(2));
        assert_eq!(preview.selected_range, Some((1, 2)));
        let buf = render_to_buffer(&preview, 20, 4);
        assert_eq!(cell_symbol(&buf, 0, 1), "┃");
        assert_eq!(row_bg(&buf, 1), crate::theme::SELECTION_BG);

        // Clearing the selection drops both the gutter bar and the row highlight
        // while leaving the code intact.
        preview.clear_selection();
        assert_eq!(preview.selected_line, None);
        assert_eq!(preview.selected_range, None);
        let buf = render_to_buffer(&preview, 20, 4);
        for y in 0..4 {
            assert_eq!(cell_symbol(&buf, 0, y), " ");
            assert_ne!(row_bg(&buf, y), crate::theme::SELECTION_BG);
        }
    }

    #[test]
    fn set_theme_rehighlights_with_new_colors() {
        let code = "fn main() {\n    let x = 42;\n}\n";
        let mut preview = CodePreview::new(code, "rs");
        let before = span_colors(&preview);

        // Dracula differs from the default OneHalfDark palette, so the
        // highlighted span colors must change after applying it.
        let dracula = ThemeRegistry::new().resolve("Dracula");
        preview.set_theme(Arc::new(dracula));
        let after = span_colors(&preview);

        assert_ne!(before, after, "switching theme should change highlight colors");
    }

    #[test]
    fn set_code_keyed_reuses_highlight_on_revisit() {
        let mut preview = CodePreview::new("", "rs");

        preview.set_code_keyed("fn a() {}\n".to_string(), "rs".to_string());
        let first = Rc::clone(&preview.cached_lines.borrow());

        // Moving to a different step produces a distinct highlight.
        preview.set_code_keyed("fn b() {}\n".to_string(), "rs".to_string());
        assert!(!Rc::ptr_eq(&first, &preview.cached_lines.borrow()));

        // Returning to the first step swaps in the *same* cached Rc — no
        // re-highlight — which is the whole point of the cache.
        preview.set_code_keyed("fn a() {}\n".to_string(), "rs".to_string());
        assert!(Rc::ptr_eq(&first, &preview.cached_lines.borrow()));
    }

    #[test]
    fn set_theme_invalidates_keyed_cache() {
        let mut preview = CodePreview::new("", "rs");
        preview.set_code_keyed("fn a() {}\n".to_string(), "rs".to_string());
        let before = Rc::clone(&preview.cached_lines.borrow());

        preview.set_theme(Arc::new(ThemeRegistry::new().resolve("Dracula")));

        // A revisit after the theme change must re-highlight (fresh Rc), not
        // serve the stale pre-theme colors from the cache.
        preview.set_code_keyed("fn a() {}\n".to_string(), "rs".to_string());
        assert!(!Rc::ptr_eq(&before, &preview.cached_lines.borrow()));
    }

    fn key(code: ratatui::crossterm::event::KeyCode) -> Event {
        Event::Key(ratatui::crossterm::event::KeyEvent::from(code))
    }

    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn v_from_past_the_line_end_starts_on_the_last_char() {
        let mut preview = CodePreview::new("ab", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        for _ in 0..3 {
            press(&mut preview, 'l');
        }
        assert_eq!(preview.cursor_col, 2, "the column cursor alone may pass the end");
        assert!(press(&mut preview, 'v'));
        assert_eq!(preview.visual_selection(), Some(((0, 1), (0, 1))));
    }

    #[test]
    fn jumping_to_a_comment_leaves_visual_mode() {
        let mut preview = CodePreview::new("one\ntwo\nthree\n", "txt");
        preview.set_focus(true);
        preview.set_threads(vec![thread("t", 2, 2, &["hi"])]);
        render_to_buffer(&preview, 30, 8);
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'n'));
        assert_eq!(preview.focused_thread_id(), Some("t"));
        assert_eq!(preview.visual_selection(), None);
    }

    #[test]
    fn cursor_scrolls_the_view_past_the_pane_edge_on_wide_text() {
        let line = "界界界界界ABCDEFGHIJKLMNOP";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        let width = preview.content_width();
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        for _ in 0..30 {
            press(&mut preview, 'l');
        }
        assert_eq!(preview.cursor_col, line.chars().count(), "reaches the line's end");
        let buf = render_to_buffer(&preview, 20, 2);
        let cells = cells_before(line, preview.cursor_col);
        let scroll = preview.h_scroll.get();
        assert_eq!(scroll, cells + 1 - width, "scrolled just enough");
        let x = preview.gutter_width() + (cells - scroll) as u16;
        assert!(cell_reversed(&buf, x, 0), "cursor drawn at the right edge");
        assert!(row_text(&buf, 0).contains("NOP"), "{:?}", row_text(&buf, 0));

        // Back to the start scrolls the view back.
        assert!(press(&mut preview, '0'));
        let buf = render_to_buffer(&preview, 20, 2);
        assert_eq!(preview.h_scroll.get(), 0);
        assert!(row_text(&buf, 0).contains("界 界"), "{:?}", row_text(&buf, 0));
    }

    #[test]
    fn leaving_selection_mode_resets_the_horizontal_scroll() {
        let line = "a".repeat(60) + "END";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        assert!(press(&mut preview, '$'));
        let buf = render_to_buffer(&preview, 20, 2);
        assert!(preview.h_scroll.get() > 0);
        assert!(row_text(&buf, 0).contains("END"));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Esc));
        let buf = render_to_buffer(&preview, 20, 2);
        assert_eq!(preview.h_scroll.get(), 0);
        assert!(!row_text(&buf, 0).contains("END"));
    }

    fn wheel(kind: ratatui::crossterm::event::MouseEventKind) -> Event {
        Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind,
            column: 8,
            row: 0,
            modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
        })
    }

    #[test]
    fn the_horizontal_wheel_scrolls_the_code_sideways() {
        use ratatui::crossterm::event::MouseEventKind::{ScrollLeft, ScrollRight};
        let line = "a".repeat(30) + "END";
        let mut preview = CodePreview::new(format!("{line}\nshort\n"), "txt");
        render_to_buffer(&preview, 20, 3);
        let width = preview.content_width();

        // Unfocused, no column cursor: the wheel still moves the view.
        assert!(preview.handle_event(&wheel(ScrollRight)));
        let buf = render_to_buffer(&preview, 20, 3);
        assert_eq!(preview.h_scroll.get(), H_SCROLL_STEP as usize);
        assert!(!row_text(&buf, 0).contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        // It stops once the widest line's end reaches the right edge.
        for _ in 0..20 {
            preview.handle_event(&wheel(ScrollRight));
        }
        let buf = render_to_buffer(&preview, 20, 3);
        assert_eq!(preview.h_scroll.get(), line.len() - width);
        assert!(row_text(&buf, 0).trim_end().ends_with("END"), "{:?}", row_text(&buf, 0));
        assert!(!preview.handle_event(&wheel(ScrollRight)), "nothing further to the right");

        // And back to the start.
        for _ in 0..20 {
            preview.handle_event(&wheel(ScrollLeft));
        }
        assert_eq!(preview.h_scroll.get(), 0);
        assert!(!preview.handle_event(&wheel(ScrollLeft)));
    }

    #[test]
    fn the_horizontal_wheel_carries_the_column_cursor_along() {
        use ratatui::crossterm::event::MouseEventKind::{ScrollLeft, ScrollRight};
        let line = "a".repeat(60) + "END";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        assert_eq!(preview.cursor_col, 0);

        // Scrolling right pushes the cursor to the new left edge.
        assert!(preview.handle_event(&wheel(ScrollRight)));
        render_to_buffer(&preview, 20, 2);
        let scroll = preview.h_scroll.get();
        assert_eq!(scroll, H_SCROLL_STEP as usize, "the view stays where the wheel put it");
        assert_eq!(preview.cursor_col, scroll, "cursor on the first visible column");

        // `$` scrolls to the end; scrolling left pulls the cursor back
        // to the new right edge.
        assert!(press(&mut preview, '$'));
        render_to_buffer(&preview, 20, 2);
        assert!(preview.handle_event(&wheel(ScrollLeft)));
        render_to_buffer(&preview, 20, 2);
        let (scroll, width) = (preview.h_scroll.get(), preview.content_width());
        assert_eq!(preview.cursor_col + 1, scroll + width, "cursor on the last visible column");
    }

    #[test]
    fn skip_cells_pads_a_wide_char_cut_by_the_edge() {
        let spans = [Span::raw("界x"), Span::raw("yz")];
        let text = |n| {
            skip_cells(spans.iter(), n).iter().map(|s| s.content.to_string()).collect::<String>()
        };
        assert_eq!(text(0), "界xyz");
        assert_eq!(text(1), " xyz");
        assert_eq!(text(2), "xyz");
        assert_eq!(text(4), "z");

        // A joined emoji is one two-cell grapheme, as `cells_before` has it.
        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        let spans = [Span::raw(format!("{family}ab"))];
        let text = |n| {
            skip_cells(spans.iter(), n).iter().map(|s| s.content.to_string()).collect::<String>()
        };
        assert_eq!(cells_before(family, family.chars().count()), 2);
        assert_eq!(text(1), " ab");
        assert_eq!(text(2), "ab");
        assert_eq!(text(3), "b");
    }

    #[test]
    fn a_wide_char_under_the_cursor_scrolls_fully_into_view() {
        let line = "a".repeat(30) + "界";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        let width = preview.content_width();
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        assert!(press(&mut preview, '$'));
        let buf = render_to_buffer(&preview, 20, 2);
        assert_eq!(preview.h_scroll.get(), 32 - width, "both cells of `界` fit");
        let x = preview.gutter_width() + (width - 2) as u16;
        assert_eq!(buf.cell((x, 0)).unwrap().symbol(), "界", "{:?}", row_text(&buf, 0));
        assert!(cell_reversed(&buf, x, 0));
    }

    #[test]
    fn the_visual_selection_reaches_the_last_column_without_a_scrollbar() {
        let line = "a".repeat(40);
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(!preview.scrollbar_in_pane());
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, '$'));
        let buf = render_to_buffer(&preview, 20, 2);
        let bg = buf.cell((19, 0)).unwrap().style().bg;
        assert_eq!(bg, Some(crate::theme::VISUAL_BG), "last cell is selected");
    }

    #[test]
    fn scrolling_keeps_the_gutter_separator() {
        let line = "x".repeat(60) + "END";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        assert!(press(&mut preview, '$'));
        let buf = render_to_buffer(&preview, 20, 2);
        assert!(preview.h_scroll.get() > 0);
        let separator = preview.gutter_width() - 1;
        assert_eq!(buf.cell((separator, 0)).unwrap().symbol(), " ", "{:?}", row_text(&buf, 0));
        assert_eq!(buf.cell((separator + 1, 0)).unwrap().symbol(), "x");
    }

    #[test]
    fn cursor_reaches_text_after_a_joined_emoji() {
        // Four people joined by zero-width joiners: 7 chars, one glyph.
        let line = "👨\u{200d}👩\u{200d}👧\u{200d}👦X";
        let mut preview = CodePreview::new(format!("{line}\n"), "txt");
        preview.set_focus(true);
        // Pane narrow enough that summing per-char widths would stop early.
        let gutter = preview.gutter_width();
        render_to_buffer(&preview, gutter + 8, 2);
        assert!(press(&mut preview, 'j'));
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Enter));
        for _ in 0..7 {
            press(&mut preview, 'l');
        }
        assert_eq!(preview.cursor_col, 7, "on the X");
        assert!(cells_before(line, 7) < preview.content_width());
    }

    #[test]
    fn block_cursor_sits_in_terminal_cells() {
        let mut preview = CodePreview::new("界x\n", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 20, 2);
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'l'));
        assert_eq!(preview.cursor_col, 1);
        let buf = render_to_buffer(&preview, 20, 2);
        let gutter = preview.gutter_width();
        assert!(cell_reversed(&buf, gutter + 2, 0), "`x` is in the third cell");
        assert!(!cell_reversed(&buf, gutter + 1, 0));
    }

    fn thread(id: &str, start: usize, end: usize, bodies: &[&str]) -> InlineThread {
        InlineThread {
            root_id: id.into(),
            anchor_start: start,
            anchor_end: end,
            start_col: 0,
            end_col: 5,
            entries: bodies
                .iter()
                .map(|b| crate::component::InlineComment {
                    id: String::new(),
                    author: "claude".into(),
                    when: "2026-11-12 10:00".into(),
                    body: b.to_string(),
                })
                .collect(),
            agent: None,
        }
    }

    fn numbered_code(lines: usize) -> String {
        (0..lines).map(|i| format!("line{i}\n")).collect()
    }

    #[test]
    fn inline_thread_renders_under_its_anchored_line() {
        let mut preview = CodePreview::new(numbered_code(6), "txt");
        render_to_buffer(&preview, 60, 12);
        preview.set_threads(vec![thread("t1", 1, 1, &["lex runs on every call", "agreed"])]);
        let buf = render_to_buffer(&preview, 60, 12);

        assert!(row_text(&buf, 1).contains("line1"));
        assert!(row_text(&buf, 2).contains("┌ claude"), "{}", row_text(&buf, 2));
        assert!(row_text(&buf, 3).contains("lex runs on every call"));
        assert!(row_text(&buf, 4).contains("↳ claude · 2026-11-12 10:00"), "reply has a date");
        assert!(row_text(&buf, 5).contains("  agreed"), "reply body sits under its header");
        assert!(row_text(&buf, 6).contains("└"));
        assert!(row_text(&buf, 7).contains("line2"), "code resumes after the bubble");
    }

    #[test]
    fn z_folds_the_thread_under_the_cursor_and_keeps_its_line_in_place() {
        let mut preview = CodePreview::new(numbered_code(30), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 10);
        preview.set_threads(vec![thread("t1", 3, 4, &["one", "two"])]);
        preview.jump_to_line(4);
        render_to_buffer(&preview, 60, 10);
        let rows_before = preview.total_rows();
        let screen_row = preview.row_of(4) - preview.scroll_offset.get() as usize;

        assert!(preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Char('z'))));
        let buf = render_to_buffer(&preview, 60, 10);
        assert_eq!(preview.total_rows(), 30, "folded bubbles take no rows (was {rows_before})");
        assert_eq!(preview.row_of(4) - preview.scroll_offset.get() as usize, screen_row);
        let line4 = (0..10).map(|y| row_text(&buf, y)).find(|r| r.contains("line4")).unwrap();
        assert!(line4.contains("5 ▸ line4"), "folded sign sits beside the number: {line4}");

        // Off the thread, `z` falls through.
        preview.jump_to_line(10);
        assert!(!preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Char('z'))));
    }

    #[test]
    fn focused_thread_highlights_just_its_node_and_shows_key_hints() {
        let mut preview = CodePreview::new("fn a() {\n    call(x);\n}\n".to_string(), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 14);
        // Anchored to `call(x)`: line 1, chars 4..11.
        let mut t = thread("t1", 1, 1, &["why call here?"]);
        (t.start_col, t.end_col) = (4, 11);
        preview.set_threads(vec![t]);
        preview.jump_to_line(1);
        assert_eq!(preview.focused_thread_id(), Some("t1"), "cursor on the node's line");
        let buf = render_to_buffer(&preview, 60, 14);

        let gutter = preview.gutter_width();
        let bg = |x: u16| buf[(x, 1)].bg;
        assert_eq!(bg(gutter + 4), crate::theme::COMMENT_ANCHOR_BG, "node start");
        assert_eq!(bg(gutter + 10), crate::theme::COMMENT_ANCHOR_BG, "node end");
        assert_eq!(bg(gutter + 3), crate::theme::SELECTION_BG, "indent stays the cursor line");
        assert_eq!(bg(gutter + 11), crate::theme::SELECTION_BG, "`;` is not part of the node");
        assert!((0..14).any(|y| row_text(&buf, y).contains("r reply · z fold · n next")));

        // Off the node's lines, nothing is highlighted.
        preview.jump_to_line(2);
        assert_eq!(preview.focused_thread_id(), None);
        let buf = render_to_buffer(&preview, 60, 14);
        assert_ne!(buf[(gutter + 4, 1)].bg, crate::theme::COMMENT_ANCHOR_BG);
    }

    #[test]
    fn scrolling_and_scrollbar_count_bubble_rows() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        render_to_buffer(&preview, 60, 10);
        preview.set_threads(vec![thread("t1", 19, 19, &["at the very end"])]);
        render_to_buffer(&preview, 60, 10);
        // Scroll to the bottom: the bubble under the last line must be reachable.
        preview.scroll_by(1000);
        let buf = render_to_buffer(&preview, 60, 10);
        assert_eq!(preview.scroll_offset.get() as usize, preview.total_rows() - 10);
        assert!(row_text(&buf, 9).contains("└"), "last row is the bubble's bottom");
    }

    #[test]
    fn new_code_drops_threads() {
        let mut preview = CodePreview::new(numbered_code(4), "txt");
        preview.set_threads(vec![thread("t1", 0, 0, &["x"])]);
        preview.set_code(numbered_code(4));
        assert!(preview.threads().is_empty());
        assert_eq!(preview.total_rows(), 4);
    }

    #[test]
    fn expanded_threads_show_a_sign_beside_the_line_number() {
        let mut preview = CodePreview::new(numbered_code(4), "txt");
        render_to_buffer(&preview, 60, 12);
        preview.set_threads(vec![thread("t1", 1, 1, &["x"])]);
        let buf = render_to_buffer(&preview, 60, 12);
        assert!(row_text(&buf, 1).contains("2 ▾ line1"), "{}", row_text(&buf, 1));
        assert!(row_text(&buf, 0).contains("1   line0"), "no sign without a thread");
    }

    #[test]
    fn bubbles_are_closed_boxes_clear_of_the_scrollbar() {
        let mut preview = CodePreview::new(numbered_code(40), "txt");
        render_to_buffer(&preview, 50, 10);
        preview.set_threads(vec![thread("t1", 0, 0, &["body", "reply"])]);
        let buf = render_to_buffer(&preview, 50, 10);
        // Rows 1..=5: top, body, reply head, reply body, bottom. The
        // scrollbar owns column 49.
        assert_eq!(cell_symbol(&buf, 48, 1), "┐", "{}", row_text(&buf, 1));
        for y in 2..=4 {
            let row = row_text(&buf, y);
            assert_eq!(row.matches('│').count(), 2, "left and right border: {row}");
        }
        assert!(row_text(&buf, 5).contains('┘'));
        for y in 1..=5 {
            let edge = cell_symbol(&buf, 48, y);
            assert!(
                edge == "┐" || edge == "│" || edge == "┘",
                "box ends left of the scrollbar: {edge:?}"
            );
        }
    }

    #[test]
    fn dragging_across_a_bubble_copies_its_text_without_borders() {
        use crate::selection::{MouseOutcome, MouseSelector, begin_frame};
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut preview = CodePreview::new(numbered_code(40), "txt");
        render_to_buffer(&preview, 50, 10);
        preview.set_threads(vec![thread("t1", 0, 0, &["body", "reply"])]);
        begin_frame();
        let buf = render_to_buffer(&preview, 50, 10);
        let ev =
            |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        let mut selector = MouseSelector::new();
        // From the bubble's left border on its body row to past its right
        // border on the reply's body row (rows 2..=4 are inside the box).
        selector.handle(&ev(MouseEventKind::Down(MouseButton::Left), 0, 2), &buf);
        selector.handle(&ev(MouseEventKind::Drag(MouseButton::Left), 49, 4), &buf);
        let copied = match selector.handle(&ev(MouseEventKind::Up(MouseButton::Left), 49, 4), &buf)
        {
            MouseOutcome::Copy(text) => text,
            other => panic!("expected a copy, got {other:?}"),
        };
        begin_frame();
        assert!(!copied.contains('│'), "bubble borders were copied: {copied:?}");
        assert!(copied.contains("body") && copied.contains("reply"), "{copied:?}");
        // Code above or below the box is not part of it.
        assert!(!copied.contains("line"), "{copied:?}");
    }

    #[test]
    fn cursor_stops_on_every_bubble_under_a_line() {
        let mut preview = CodePreview::new(numbered_code(6), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 30);
        preview
            .set_threads(vec![thread("first", 2, 2, &["one"]), thread("second", 2, 2, &["two"])]);
        preview.jump_to_line(2);
        assert_eq!(preview.focused_thread_id(), Some("first"), "the line focuses its first thread");

        let down = key(ratatui::crossterm::event::KeyCode::Char('j'));
        let up = key(ratatui::crossterm::event::KeyCode::Char('k'));
        preview.handle_event(&down);
        assert_eq!(preview.focused_thread_id(), Some("first"));
        preview.handle_event(&down);
        assert_eq!(preview.focused_thread_id(), Some("second"), "the second bubble is reachable");
        preview.handle_event(&down);
        assert_eq!(preview.cursor_position(), Some((3, None)));
        preview.handle_event(&up);
        assert_eq!(preview.focused_thread_id(), Some("second"), "k re-enters the last bubble");
        assert_eq!(preview.cursor_position(), Some((2, None)));

        // The bubble under the cursor shows focus through its border, not a
        // background: no row of it is painted as selected.
        let buf = render_to_buffer(&preview, 60, 30);
        let two = (0..30).find(|&y| row_text(&buf, y).contains("two")).unwrap();
        let border_x = row_text(&buf, two)
            .find('│')
            .map(|b| row_text(&buf, two)[..b].chars().count())
            .unwrap() as u16;
        assert_eq!(buf[(border_x, two)].fg, crate::theme::palette().marker);
        assert_ne!(row_bg(&buf, two), crate::theme::SELECTION_BG);
        let one = (0..30).find(|&y| row_text(&buf, y).contains("one")).unwrap();
        assert_eq!(
            buf[(border_x, one)].fg,
            crate::theme::palette().gray,
            "other bubbles stay quiet"
        );
    }

    #[test]
    fn z_folds_the_bubble_under_the_cursor_or_every_thread_on_the_line() {
        let mut preview = CodePreview::new(numbered_code(6), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 30);
        preview.set_threads(vec![thread("a", 2, 2, &["one"]), thread("b", 2, 2, &["two"])]);
        preview.jump_to_line(2);
        let z = key(ratatui::crossterm::event::KeyCode::Char('z'));
        let down = key(ratatui::crossterm::event::KeyCode::Char('j'));

        // On the second bubble, `z` folds just that one and returns to the line.
        preview.handle_event(&down);
        preview.handle_event(&down);
        assert!(preview.handle_event(&z));
        assert_eq!(preview.inline.folded.iter().collect::<Vec<_>>(), vec!["b"]);
        assert_eq!(preview.cursor_position(), Some((2, None)));
        assert_eq!(preview.focused_thread_id(), Some("a"));

        // On the line, `z` folds everything under it, then unfolds it all.
        assert!(preview.handle_event(&z));
        assert_eq!(preview.inline.folded.len(), 2);
        assert_eq!(preview.total_rows(), 6);
        assert!(preview.handle_event(&z));
        assert!(preview.inline.folded.is_empty());
    }

    #[test]
    fn z_toggles_a_multi_line_thread_from_any_of_its_lines() {
        let mut preview = CodePreview::new(numbered_code(8), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 30);
        // An outer thread over lines 1-5 and a narrower one over 2-4.
        preview.set_threads(vec![thread("outer", 1, 5, &["o"]), thread("inner", 2, 4, &["i"])]);
        let z = key(ratatui::crossterm::event::KeyCode::Char('z'));

        // The node's first line folds the thread, and unfolds it again.
        preview.jump_to_line(1);
        assert!(preview.handle_event(&z));
        assert_eq!(preview.inline.folded.iter().collect::<Vec<_>>(), vec!["outer"]);
        assert!(preview.handle_event(&z));
        assert!(preview.inline.folded.is_empty());

        // A middle line toggles the narrowest thread over it.
        preview.jump_to_line(3);
        assert!(preview.handle_event(&z));
        assert_eq!(preview.inline.folded.iter().collect::<Vec<_>>(), vec!["inner"]);

        // Outside every node, `z` has nothing to do.
        preview.jump_to_line(7);
        assert!(!preview.handle_event(&z));
    }

    #[test]
    fn clicking_a_bubble_focuses_it_and_clicking_code_moves_the_cursor() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let click = |row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 20,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let mut preview = CodePreview::new(numbered_code(6), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 20);
        preview.set_threads(vec![thread("a", 1, 1, &["one"]), thread("b", 1, 1, &["two"])]);
        let buf = render_to_buffer(&preview, 60, 20);

        let two = (0..20).find(|&y| row_text(&buf, y).contains("two")).unwrap();
        assert!(preview.handle_event(&click(two)));
        assert_eq!(preview.focused_thread_id(), Some("b"));
        assert_eq!(preview.cursor_position(), Some((1, None)));

        let line4 = (0..20).find(|&y| row_text(&buf, y).contains("line4")).unwrap();
        assert!(preview.handle_event(&click(line4)));
        assert_eq!(preview.cursor_position(), Some((4, None)));
        assert_eq!(preview.focused_thread_id(), None);
    }

    #[test]
    fn user_moves_are_tracked_until_the_range_is_set_again() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        preview.set_focus(true);
        assert!(!preview.user_moved());
        assert!(press(&mut preview, 'j'));
        assert!(preview.user_moved(), "a handled key counts");
        preview.jump_to_range(4, Some(5));
        assert!(!preview.user_moved(), "placing the range resets it");
        assert!(!press(&mut preview, 'h'), "an unhandled key");
        assert!(!preview.user_moved());

        // Updating only the highlight moves neither cursor nor scroll.
        let before = (preview.cursor_position(), preview.scroll_offset.get());
        preview.set_range_highlight(8, Some(9));
        assert_eq!(preview.selected_range, Some((8, 9)));
        assert_eq!((preview.cursor_position(), preview.scroll_offset.get()), before);
        preview.set_range_highlight(0, None);
        assert_eq!(preview.selected_range, None);
    }

    #[test]
    fn a_click_ends_a_visual_selection() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let click = |row: u16| {
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 20,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let mut preview = CodePreview::new(numbered_code(8), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 20);
        preview.set_threads(vec![thread("a", 5, 5, &["note"])]);
        let buf = render_to_buffer(&preview, 60, 20);
        let row_with =
            |needle: &str| (0..20).find(|&y| row_text(&buf, y).contains(needle)).unwrap();

        // Clicking a bubble selects it and drops the selection.
        assert!(press(&mut preview, 'j'));
        assert!(press(&mut preview, 'v'));
        assert!(preview.visual_selection().is_some());
        assert!(preview.handle_event(&click(row_with("note"))));
        assert_eq!(preview.focused_thread_id(), Some("a"));
        assert_eq!(preview.visual_selection(), None);

        // Clicking code moves the cursor instead of extending a selection.
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Esc));
        assert!(press(&mut preview, 'k'));
        assert!(press(&mut preview, 'v'));
        assert!(preview.visual_selection().is_some());
        assert!(preview.handle_event(&click(row_with("line2"))));
        assert_eq!(preview.cursor_position().map(|(line, _)| line), Some(2));
        assert_eq!(preview.visual_selection(), None);
    }

    #[test]
    fn n_and_shift_n_cycle_through_threads_and_unfold_their_target() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 10);
        preview.set_threads(vec![
            thread("a", 2, 2, &["one"]),
            thread("b", 9, 9, &["two"]),
            thread("c", 15, 15, &["three"]),
        ]);
        preview.jump_to_line(5);
        let n = key(ratatui::crossterm::event::KeyCode::Char('n'));
        let shift_n = key(ratatui::crossterm::event::KeyCode::Char('N'));

        assert!(preview.handle_event(&n));
        assert_eq!(preview.focused_thread_id(), Some("b"), "next thread below the cursor");
        assert!(preview.handle_event(&n));
        assert_eq!(preview.focused_thread_id(), Some("c"));
        assert!(preview.handle_event(&n));
        assert_eq!(preview.focused_thread_id(), Some("a"), "wraps around");
        assert!(preview.handle_event(&shift_n));
        assert_eq!(preview.focused_thread_id(), Some("c"));

        // A folded thread is opened when n lands on it, and scrolled into view.
        preview.inline.folded.insert("a".into());
        preview.invalidate_layout();
        assert!(preview.handle_event(&n));
        assert_eq!(preview.focused_thread_id(), Some("a"));
        assert!(preview.inline.folded.is_empty());
        let (first, _) = preview.cursor_rows().unwrap();
        assert!(
            first >= preview.scroll_offset.get() as usize
                && first < preview.scroll_offset.get() as usize + 10
        );
    }

    #[test]
    fn shift_z_folds_everything_then_unfolds_everything() {
        let mut preview = CodePreview::new(numbered_code(8), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 30);
        preview.set_threads(vec![thread("a", 1, 1, &["one"]), thread("b", 4, 4, &["two"])]);
        let shift_z = key(ratatui::crossterm::event::KeyCode::Char('Z'));

        assert!(preview.handle_event(&shift_z));
        assert_eq!(preview.total_rows(), 8, "all bubbles folded");
        assert!(preview.handle_event(&shift_z));
        assert!(preview.inline.folded.is_empty());

        // A partially folded preview folds the rest first.
        preview.inline.folded.insert("a".into());
        preview.invalidate_layout();
        assert!(preview.handle_event(&shift_z));
        assert_eq!(preview.inline.folded.len(), 2);
    }

    /// Text of the rendered preview plus a mask of what is highlighted:
    /// `^` the focused comment's node, `=` the cursor line, `*` a focused
    /// (marker-coloured) bubble border. Catches layout and focus regressions
    /// that a text-only snapshot would miss.
    fn snapshot(preview: &CodePreview, width: u16, height: u16) -> String {
        let buf = render_to_buffer(preview, width, height);
        let marker = crate::theme::palette().marker;
        let mut out = String::new();
        for y in 0..height {
            out.push_str(row_text(&buf, y).trim_end());
            out.push('\n');
            let mask: String = (0..width)
                .map(|x| {
                    let cell = &buf[(x, y)];
                    if cell.bg == crate::theme::COMMENT_ANCHOR_BG {
                        '^'
                    } else if cell.bg == crate::theme::SELECTION_BG {
                        '='
                    } else if cell.fg == marker && "┌┐└┘│─".contains(cell.symbol()) {
                        '*'
                    } else {
                        ' '
                    }
                })
                .collect();
            if !mask.trim().is_empty() {
                out.push_str(&format!("{}\n", mask.trim_end()));
            }
        }
        out
    }

    fn snapshot_preview() -> CodePreview {
        let code = "fn parse(input: &str) -> usize {\n    let tokens = lex(input);\n    match tokens {\n        0 => helper(1),\n        _ => helper(2),\n    }\n}\n";
        let mut preview = CodePreview::new(code.to_string(), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 64, 24);
        let mut lex = thread("lex", 1, 1, &["lex runs on every call", "agreed, cache it"]);
        (lex.start_col, lex.end_col) = (4, 28);
        let mut arm = thread(
            "arm",
            4,
            4,
            &["the fallback arm hides unknown tokens; log them before defaulting"],
        );
        (arm.start_col, arm.end_col) = (8, 22);
        let mut second = thread("second", 4, 4, &["second thread on the same arm"]);
        (second.start_col, second.end_col) = (8, 22);
        preview.set_threads(vec![lex, arm, second]);
        preview
    }

    #[test]
    fn snapshot_threads_expanded() {
        let preview = snapshot_preview();
        insta::assert_snapshot!(snapshot(&preview, 64, 24));
    }

    #[test]
    fn snapshot_cursor_on_a_node_line() {
        let mut preview = snapshot_preview();
        preview.jump_to_line(1);
        insta::assert_snapshot!(snapshot(&preview, 64, 24));
    }

    #[test]
    fn snapshot_second_bubble_focused() {
        let mut preview = snapshot_preview();
        preview.jump_to_line(4);
        for _ in 0..2 {
            preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Char('j')));
        }
        insta::assert_snapshot!(snapshot(&preview, 64, 24));
    }

    #[test]
    fn snapshot_line_folded_and_all_folded() {
        let mut preview = snapshot_preview();
        preview.jump_to_line(4);
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Char('z')));
        let line_folded = snapshot(&preview, 64, 24);
        preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Char('Z')));
        let all_folded = snapshot(&preview, 64, 24);
        insta::assert_snapshot!(format!("{line_folded}--- Z ---\n{all_folded}"));
    }

    #[test]
    fn narrowing_the_pane_keeps_the_cursor_line_on_screen() {
        let mut preview = CodePreview::new(numbered_code(30), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 80, 12);
        let long = "a long comment body that wraps onto many more rows once the pane gets narrow";
        preview.set_threads(vec![thread("t1", 2, 2, &[long, long])]);
        preview.jump_to_line(9);
        render_to_buffer(&preview, 80, 12);
        let screen_row = preview.row_of(9) - preview.scroll_offset.get() as usize;

        // Narrower: the bubble above line 9 grows, but line 9 stays put.
        let buf = render_to_buffer(&preview, 40, 12);
        assert_eq!(preview.row_of(9) - preview.scroll_offset.get() as usize, screen_row);
        assert!(
            row_text(&buf, screen_row as u16).contains("line9"),
            "{}",
            row_text(&buf, screen_row as u16)
        );
    }

    #[test]
    fn multi_line_node_highlights_as_one_continuous_block() {
        // Anchored to the `if` block: line 1 col 4 through the `}` on line 4,
        // with a blank line and deeper indentation in between.
        let code = "fn a() {\n    if x {\n\n        call();\n    }\n}\n";
        let mut preview = CodePreview::new(code.to_string(), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 12);
        let mut t = thread("t1", 1, 4, &["c"]);
        (t.start_col, t.end_col) = (4, 5);
        preview.set_threads(vec![t]);
        preview.jump_to_line(1);
        assert_eq!(preview.focused_thread_id(), Some("t1"));
        let buf = render_to_buffer(&preview, 40, 12);
        let gutter = preview.gutter_width();
        let lit = |x: u16, y: u16| buf[(x, y)].bg == crate::theme::COMMENT_ANCHOR_BG;
        // Code row of each line: line 1 is followed by its bubble rows.
        let row = |needle: &str| (0..12).find(|&y| row_text(&buf, y).contains(needle)).unwrap();
        let (first, call, last) = (row("if x"), row("call()"), row("    }"));
        let blank = call - 1;
        assert!(!lit(gutter + 3, first) && lit(gutter + 4, first), "starts on the `if`");
        assert!(lit(gutter + 30, first), "first line runs to the edge");
        for y in [blank, call] {
            assert!(lit(gutter, y) && lit(gutter + 30, y), "middle row {y} is fully lit");
        }
        assert!(lit(gutter, last) && lit(gutter + 4, last), "last line starts at column 0");
        assert!(!lit(gutter + 5, last), "and ends on the `}}`");
        assert!(!lit(gutter, last + 1), "nothing past the node");
    }

    #[test]
    fn node_highlight_counts_wide_characters_as_two_cells() {
        // `界` is one char but two terminal cells, so `call()` starts at cell 8.
        let mut preview = CodePreview::new("x\n界 = 1; call();\n".to_string(), "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 10);
        let mut t = thread("t1", 1, 1, &["c"]);
        // Char columns of `call()`: after "界 = 1; " (7 chars).
        (t.start_col, t.end_col) = (7, 13);
        preview.set_threads(vec![t]);
        preview.jump_to_line(1);
        let buf = render_to_buffer(&preview, 60, 10);
        let gutter = preview.gutter_width();
        let node: String = (0..60)
            .filter(|&x| buf[(x, 1)].bg == crate::theme::COMMENT_ANCHOR_BG)
            .map(|x| buf[(x, 1)].symbol().to_string())
            .collect();
        assert_eq!(node, "call()");
        assert_eq!(buf[(gutter + 8, 1)].symbol(), "c", "highlight starts on the `c`");
    }

    use ratatui::crossterm::event::KeyCode;

    /// Render `preview` on the left and its side comment list on the right of
    /// one buffer, as the side-by-side layout does.
    fn render_beside(
        preview: &CodePreview,
        code_width: u16,
        rail_width: u16,
        height: u16,
    ) -> Buffer {
        let area = Rect { x: 0, y: 0, width: code_width + rail_width, height };
        let mut buf = Buffer::empty(area);
        preview.set_beside(true);
        preview.set_rail_width(rail_width);
        preview.render(Rect { width: code_width, ..area }, &mut buf);
        preview.render_rail(Rect { x: code_width, width: rail_width, ..area }, &mut buf);
        buf
    }

    /// Text of row `y` from column `x` on.
    fn row_from(buf: &Buffer, x: u16, y: u16) -> String {
        (x..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn beside_the_code_threads_take_no_rows_and_line_up_with_their_node() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_threads(vec![thread("t1", 3, 4, &["about line three"])]);
        let buf = render_beside(&preview, 30, 44, 12);

        for y in 0..12 {
            assert!(row_text(&buf, y).contains(&format!("line{y}")), "no bubble rows: {y}");
        }
        assert!(row_from(&buf, 30, 3).contains("┌ claude"), "{}", row_from(&buf, 30, 3));
        assert!(row_from(&buf, 30, 4).contains("about line three"));
        assert!(row_text(&buf, 3).contains('●'), "the gutter marks the thread without an arrow");
        assert!(!row_text(&buf, 3).contains('▾'));
    }

    #[test]
    fn the_side_list_scrolls_with_the_code() {
        let mut preview = CodePreview::new(numbered_code(40), "txt");
        preview.set_threads(vec![thread("t1", 10, 10, &["ten"])]);
        render_beside(&preview, 30, 44, 8);
        assert!(preview.scroll_by(6));
        let buf = render_beside(&preview, 30, 44, 8);
        assert!(row_text(&buf, 4).contains("line10"));
        assert!(row_from(&buf, 30, 4).contains("┌ claude"), "still level with line10");
    }

    #[test]
    fn crowded_bubbles_are_pushed_down_until_picked() {
        let mut preview = CodePreview::new(numbered_code(30), "txt");
        preview.set_focus(true);
        // Both bubbles are three rows; the second can't start on line 2.
        preview.set_threads(vec![thread("a", 1, 1, &["first"]), thread("b", 2, 2, &["second"])]);
        let buf = render_beside(&preview, 30, 44, 12);
        assert!(row_from(&buf, 30, 1).contains("┌ claude"));
        assert!(row_from(&buf, 30, 5).contains("second"), "pushed below the first bubble");

        // Picking it shifts the list so it sits level with line 2.
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("b"));
        let buf = render_beside(&preview, 30, 44, 12);
        assert!(row_from(&buf, 30, 2).contains("┌ claude"), "{}", row_from(&buf, 30, 2));
        assert!(row_from(&buf, 30, 3).contains("second"));
        assert_eq!(preview.selected_line, Some(2), "the cursor is on the node's first line");
    }

    #[test]
    fn landing_on_a_thread_beside_the_code_shows_only_the_block_cursor() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        preview.set_focus(true);
        let mut t = thread("a", 1, 1, &["first"]);
        (t.start_col, t.end_col) = (2, 4);
        preview.set_threads(vec![t]);
        render_beside(&preview, 30, 44, 10);
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        let buf = render_beside(&preview, 30, 44, 10);
        let gutter = preview.gutter_width();
        assert!(
            (0..30).all(|x| buf[(x, 1)].bg != crate::theme::SELECTION_BG),
            "no cursor-line background under the picked node"
        );
        assert!(
            (gutter + 2..gutter + 4).all(|x| buf[(x, 1)].bg == crate::theme::COMMENT_ANCHOR_BG)
        );
        let cursor = &buf[(gutter + 2, 1)];
        assert!(
            cursor.modifier.contains(Modifier::REVERSED),
            "block cursor on the node's first character"
        );

        // Moving off the thread brings the cursor line back.
        assert!(preview.handle_event(&key(KeyCode::Char('j'))));
        let buf = render_beside(&preview, 30, 44, 10);
        assert_eq!(buf[(0, 2)].bg, crate::theme::SELECTION_BG);
    }

    #[test]
    fn a_thread_picked_from_the_focused_side_panel_shows_only_the_block_cursor() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        let mut t = thread("a", 1, 1, &["first"]);
        (t.start_col, t.end_col) = (2, 4);
        preview.set_threads(vec![t]);
        render_beside(&preview, 30, 44, 10);
        // Keys go to the side panel, not the preview.
        preview.set_focus(false);
        preview.set_rail_focused(true);
        assert!(preview.pick_thread(true));
        let buf = render_beside(&preview, 30, 44, 10);
        let gutter = preview.gutter_width();
        assert!(
            (0..30).all(|x| buf[(x, 1)].bg != crate::theme::SELECTION_BG),
            "no cursor-line background under the picked node"
        );
        assert!(buf[(gutter + 2, 1)].modifier.contains(Modifier::REVERSED), "block cursor");
    }

    #[test]
    fn j_and_k_step_over_threads_beside_the_code() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        preview.set_focus(true);
        preview.set_threads(vec![thread("a", 1, 1, &["first"])]);
        render_beside(&preview, 30, 44, 10);
        preview.selected_line = Some(1);
        assert!(preview.handle_event(&key(KeyCode::Char('j'))));
        assert_eq!(preview.selected_line, Some(2), "no bubble stop under line 1");
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("a"));
        assert!(preview.handle_event(&key(KeyCode::Char('k'))));
        assert_eq!(preview.selected_line, Some(0), "k from a picked thread moves a line");
    }

    #[test]
    fn clicking_a_side_bubble_picks_its_thread() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_threads(vec![thread("a", 2, 2, &["first"]), thread("b", 8, 8, &["second"])]);
        render_beside(&preview, 30, 44, 12);
        preview.set_rail_focused(true);
        assert!(!preview.click_rail(0), "no bubble on row 0");
        assert!(preview.click_rail(9));
        assert_eq!(preview.focused_thread_id(), Some("b"));
        assert_eq!(preview.selected_line, Some(8));
    }

    #[test]
    fn loose_threads_lead_the_side_list_with_their_tag() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_threads(vec![thread("a", 1, 1, &["anchored"])]);
        preview.set_loose_threads(vec![LooseThread {
            root_id: "l".into(),
            tag: Some("orphaned"),
            entries: thread("l", 0, 0, &["lost"]).entries,
            agent: None,
        }]);
        let buf = render_beside(&preview, 30, 44, 12);
        assert!(row_from(&buf, 30, 0).contains("orphaned"), "{}", row_from(&buf, 30, 0));
        assert!(row_from(&buf, 30, 1).contains("lost"));
        assert!(row_from(&buf, 30, 3).contains("┌ claude"), "anchored one below it");
        assert!(row_from(&buf, 30, 4).contains("anchored"));
    }

    #[test]
    fn leaving_the_side_layout_brings_bubbles_back_inline() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        preview.set_threads(vec![thread("a", 1, 1, &["first"])]);
        render_beside(&preview, 30, 44, 10);
        preview.set_beside(false);
        let buf = render_to_buffer(&preview, 30, 10);
        assert!(row_text(&buf, 2).contains("┌ claude"), "{}", row_text(&buf, 2));
    }

    #[test]
    fn z_beside_the_code_collapses_replies_only() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_focus(true);
        preview.set_threads(vec![
            thread("a", 1, 1, &["root text", "a reply", "another"]),
            thread("b", 6, 6, &["alone"]),
        ]);
        render_beside(&preview, 30, 44, 14);
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert!(preview.handle_event(&key(KeyCode::Char('z'))));
        let buf = render_beside(&preview, 30, 44, 14);
        let rail: Vec<String> = (0..14).map(|y| row_from(&buf, 30, y)).collect();
        assert!(rail.iter().any(|r| r.contains("root text")), "the root stays: {rail:#?}");
        assert!(rail.iter().any(|r| r.contains("↳ 2 replies")), "{rail:#?}");
        assert!(!rail.iter().any(|r| r.contains("a reply")), "replies collapse");

        // A thread without replies has nothing to fold.
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("b"));
        assert!(!preview.handle_event(&key(KeyCode::Char('z'))));
    }

    #[test]
    fn a_comment_on_the_last_line_can_be_scrolled_fully_into_view() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        preview.set_focus(true);
        let long: Vec<String> = (0..6).map(|i| format!("paragraph {i}")).collect();
        preview.set_threads(vec![thread("end", 9, 9, &[&long.join("\n")])]);
        render_beside(&preview, 30, 44, 8);
        // Picking it scrolls past the end of the file to show it whole.
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        let buf = render_beside(&preview, 30, 44, 8);
        let rail: Vec<String> = (0..8).map(|y| row_from(&buf, 30, y)).collect();
        assert!(rail.iter().any(|r| r.contains("┌ claude")), "{rail:#?}");
        assert!(rail.iter().any(|r| r.contains("paragraph 5")), "{rail:#?}");
        assert!(rail.iter().any(|r| r.contains('└')), "{rail:#?}");
    }

    #[test]
    fn a_bubble_taller_than_the_view_scrolls_with_the_code() {
        let mut preview = CodePreview::new(numbered_code(4), "txt");
        let long: Vec<String> = (0..12).map(|i| format!("paragraph {i}")).collect();
        preview.set_threads(vec![thread("tall", 1, 1, &[&long.join("\n")])]);
        render_beside(&preview, 30, 44, 6);
        // Scrolling as far as it goes reaches the bubble's bottom border.
        while preview.scroll_by(1) {}
        let buf = render_beside(&preview, 30, 44, 6);
        let rail: Vec<String> = (0..6).map(|y| row_from(&buf, 30, y)).collect();
        assert!(rail.iter().any(|r| r.contains("paragraph 11")), "{rail:#?}");
        assert!(rail.last().unwrap().contains('└'), "{rail:#?}");
    }

    #[test]
    fn picking_threads_beside_the_code_keeps_their_folds() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_focus(true);
        preview.set_threads(vec![
            thread("a", 1, 1, &["one", "reply"]),
            thread("b", 6, 6, &["two", "reply"]),
        ]);
        render_beside(&preview, 30, 44, 14);
        assert!(preview.handle_event(&key(KeyCode::Char('Z'))));
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("b"));
        assert_eq!(preview.inline.folded.len(), 2, "both threads stay folded");
    }

    #[test]
    fn picking_beside_the_code_follows_the_side_list_order() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        preview.set_focus(true);
        // Stored by last line (inner first), listed by first line (outer first).
        preview.set_threads(vec![thread("outer", 1, 8, &["fn"]), thread("inner", 3, 3, &["call"])]);
        render_beside(&preview, 30, 44, 14);
        preview.selected_line = Some(0);
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("outer"));
        assert!(preview.handle_event(&key(KeyCode::Char('n'))));
        assert_eq!(preview.focused_thread_id(), Some("inner"));
        assert!(preview.handle_event(&key(KeyCode::Char('N'))));
        assert_eq!(preview.focused_thread_id(), Some("outer"));
    }

    #[test]
    fn the_first_frame_lines_the_list_up_with_the_code() {
        let mut preview = CodePreview::new(numbered_code(10), "txt");
        let long: Vec<String> = (0..5).map(|i| format!("paragraph {i}")).collect();
        preview.set_threads(vec![thread("end", 9, 9, &[&long.join("\n")])]);
        // Scrolled to the end before anything was drawn.
        preview.jump_to_line(9);
        let buf = render_beside(&preview, 30, 44, 8);
        let code_y = (0..8).find(|&y| row_text(&buf, y).contains("line9")).expect("line9 shown");
        assert!(row_from(&buf, 30, code_y).contains("┌ claude"), "header level with line9");
    }

    #[test]
    fn without_the_list_the_code_scrolls_only_to_its_end() {
        let mut preview = CodePreview::new(numbered_code(4), "txt");
        let long: Vec<String> = (0..12).map(|i| format!("paragraph {i}")).collect();
        preview.set_threads(vec![thread("tall", 1, 1, &[&long.join("\n")])]);
        render_beside(&preview, 30, 44, 6);
        // The layout hides the list (e.g. the Details tab is shown instead).
        preview.invalidate_rail();
        preview.render(
            Rect { x: 0, y: 0, width: 30, height: 6 },
            &mut Buffer::empty(Rect::new(0, 0, 30, 6)),
        );
        assert!(!preview.scroll_by(1), "four lines fit: nothing to scroll");
    }

    #[test]
    fn hiding_the_list_after_scrolling_past_the_end_scrolls_back_at_once() {
        let mut preview = CodePreview::new(numbered_code(20), "txt");
        let long: Vec<String> = (0..30).map(|i| format!("paragraph {i}")).collect();
        preview.set_threads(vec![thread("end", 19, 19, &[&long.join("\n")])]);
        render_beside(&preview, 30, 44, 8);
        while preview.scroll_by(1) {}
        let far = preview.scroll_offset.get();
        assert!(far > 12, "scrolled past the code's last screenful ({far})");

        // The list goes away (Details tab): the code shows its last screenful,
        // and one wheel-up moves it.
        preview.invalidate_rail();
        let area = Rect::new(0, 0, 30, 8);
        let buf = {
            let mut buf = Buffer::empty(area);
            preview.render(area, &mut buf);
            buf
        };
        assert!(row_text(&buf, 7).contains("line19"));
        let up = Event::Mouse(ratatui::crossterm::event::MouseEvent {
            kind: ratatui::crossterm::event::MouseEventKind::ScrollUp,
            column: 5,
            row: 3,
            modifiers: ratatui::crossterm::event::KeyModifiers::empty(),
        });
        assert!(preview.handle_event(&up), "the first wheel-up moves the code");
        assert_eq!(preview.scroll_offset.get(), 11);
    }

    #[test]
    fn beside_the_code_the_scrollbar_is_at_the_far_right_of_the_list() {
        let mut preview = CodePreview::new(numbered_code(40), "txt");
        preview.set_threads(vec![thread("a", 1, 1, &["one"])]);
        let buf = render_beside(&preview, 30, 44, 8);
        let thumb = |x: u16| (0..8).any(|y| buf[(x, y)].symbol() == super::super::SCROLLBAR_THUMB);
        assert!(thumb(30 + 44 - 1), "thumb in the list's last column");
        assert!(!thumb(29), "none at the code's edge");

        // Without the list, the code keeps its own scrollbar.
        preview.invalidate_rail();
        let buf = render_to_buffer(&preview, 30, 8);
        assert!((0..8).any(|y| buf[(29, y)].symbol() == super::super::SCROLLBAR_THUMB));
    }

    /// The display column of `needle` on row `y`, in terminal cells.
    fn col_of(buf: &Buffer, y: u16, needle: &str) -> u16 {
        let text = row_text(buf, y);
        let byte = text.find(needle).expect("needle on the row");
        text[..byte].chars().count() as u16
    }

    #[test]
    fn search_moves_the_cursor_and_n_cycles_matches_with_wraparound() {
        let mut preview = CodePreview::new("foo\nbar foo\nbaz\nFOO\n", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 8);
        // Typing lands on the first match at or after the cursor.
        assert!(preview.set_search("foo"));
        // The column cursor lands on the match.
        assert_eq!(preview.cursor_position(), Some((0, Some(0))));
        assert_eq!(preview.search_current(), Some(0));
        assert!(press(&mut preview, 'n'));
        assert_eq!((preview.selected_line, preview.cursor_col), (Some(1), 4));
        // Smartcase: a lowercase query matches `FOO` too.
        assert!(press(&mut preview, 'n'));
        assert_eq!((preview.selected_line, preview.cursor_col), (Some(3), 0));
        assert!(press(&mut preview, 'n'));
        assert_eq!((preview.selected_line, preview.cursor_col), (Some(0), 0));
        assert!(press(&mut preview, 'N'));
        assert_eq!((preview.selected_line, preview.cursor_col), (Some(3), 0));
        assert_eq!(preview.search_current(), Some(2));
        // Clearing the search gives `n` back to comment navigation.
        assert!(preview.set_search(""));
        assert!(!preview.search_active());
        assert_eq!(preview.search_current(), None);
    }

    #[test]
    fn n_cycles_matches_during_a_search_and_braces_always_reach_comments() {
        let mut preview = CodePreview::new(numbered_code(6), "txt");
        preview.set_focus(true);
        preview.set_threads(vec![thread("t", 4, 4, &["hi"])]);
        render_to_buffer(&preview, 40, 12);
        preview.set_search("line1");
        assert!(press(&mut preview, 'n'));
        // One match: `n` stays on it rather than jumping to the comment.
        assert_eq!(preview.selected_line, Some(1));
        assert_eq!(preview.focused_thread_id(), None);
        assert!(press(&mut preview, '}'));
        assert_eq!(preview.focused_thread_id(), Some("t"));
        // Without a search, `n` is comment navigation again.
        preview.set_search("");
        assert!(press(&mut preview, '{'));
        assert!(press(&mut preview, 'n'));
        assert_eq!(preview.focused_thread_id(), Some("t"));
    }

    #[test]
    fn cells_before_matches_where_ratatui_draws() {
        // `لا` is two graphemes ratatui draws in two cells, though
        // unicode-width measures the pair as one.
        for text in ["لا x", "界a x", "👩\u{200d}💻 x", "e\u{301} x"] {
            let mut buf = Buffer::empty(Rect::new(0, 0, 20, 1));
            buf.set_string(0, 0, text, Style::default());
            let drawn = (0..20).find(|&x| buf[(x, 0)].symbol() == "x").expect("x drawn");
            let col = text.chars().position(|c| c == 'x').expect("x");
            assert_eq!(cells_before(text, col), drawn as usize, "{text:?}");
        }
    }

    #[test]
    fn cell_cursor_agrees_with_cells_before() {
        let cases: [(&str, &[usize]); 3] = [
            ("界x a界 xx 🎉x", &[0, 1, 1, 2, 4, 5, 8, 10, 11, 40]),
            // `/👩` splits the joined emoji: the second match stays put.
            ("👩\u{200d}💻 👩", &[0, 1, 4, 5]),
            ("لا x", &[0, 1, 2, 3, 4]),
        ];
        for (text, cols) in cases {
            let mut cursor = CellCursor::new(text);
            for &col in cols {
                assert_eq!(cursor.cells_before(col), cells_before(text, col), "{text:?} at {col}");
            }
        }
    }

    #[test]
    fn v_after_a_search_starts_at_the_match_column() {
        let mut preview = CodePreview::new("    let foo = bar;\n", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 4);
        // As in the app: the `/` bar takes focus while the query is typed,
        // and Enter gives it back.
        preview.set_focus(false);
        preview.set_search("bar");
        preview.set_focus(true);
        assert_eq!(preview.cursor_position(), Some((0, Some(14))));
        assert!(press(&mut preview, 'v'));
        assert!(press(&mut preview, 'e'));
        assert_eq!(preview.visual_selection(), Some(((0, 14), (0, 16))));
    }

    #[test]
    fn a_search_without_matches_still_owns_n() {
        let mut preview = CodePreview::new(numbered_code(4), "txt");
        preview.set_focus(true);
        preview.set_threads(vec![thread("t", 2, 2, &["hi"])]);
        render_to_buffer(&preview, 40, 10);
        preview.set_search("nope");
        assert!(press(&mut preview, 'n'));
        assert_eq!(preview.focused_thread_id(), None);
        assert_eq!(preview.search_current(), None);
    }

    #[test]
    fn matches_are_painted_and_the_current_one_brighter() {
        let mut preview = CodePreview::new("ab foo\nfoo cd\n", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 6);
        preview.set_search("foo");
        let buf = render_to_buffer(&preview, 40, 6);
        let first = col_of(&buf, 0, "foo");
        let second = col_of(&buf, 1, "foo");
        let bg = |x: u16, y: u16| buf[(x, y)].style().bg;
        assert_eq!(bg(first, 0), Some(crate::theme::SEARCH_CURRENT_BG));
        assert_eq!(bg(first + 2, 0), Some(crate::theme::SEARCH_CURRENT_BG));
        assert_eq!(bg(second, 1), Some(crate::theme::SEARCH_MATCH_BG));
        assert_ne!(bg(first - 1, 0), Some(crate::theme::SEARCH_MATCH_BG));
    }

    #[test]
    fn search_follows_new_code_under_the_same_query() {
        let mut preview = CodePreview::new("foo\n", "txt");
        preview.set_focus(true);
        preview.set_search("foo");
        assert_eq!(preview.search_current(), Some(0));
        preview.set_code("x\nfoo foo\n".into());
        assert_eq!(preview.search_current(), None);
        assert!(press(&mut preview, 'n'));
        assert_eq!(preview.search_current(), Some(0));
    }

    #[test]
    fn esc_leaves_the_column_cursor_before_the_search_is_cleared() {
        let mut preview = CodePreview::new("foo\n", "txt");
        preview.set_focus(true);
        render_to_buffer(&preview, 40, 4);
        preview.set_search("foo");
        // Landing on a match turns the column cursor on.
        assert!(preview.has_mode_to_escape());
        assert!(preview.handle_event(&key(ratatui::crossterm::event::KeyCode::Esc)));
        assert!(!preview.has_mode_to_escape());
        assert!(preview.search_active(), "Esc in the preview leaves the search to the app");
        // Left column mode stays left across a focus change.
        preview.set_focus(false);
        preview.set_focus(true);
        assert!(!preview.has_mode_to_escape());
    }

    /// A Rust file nesting `fn run` in `impl Thing` in `mod outer`, with
    /// `body` statements in the function (lines 3 to `2 + body`).
    fn nested_rust(body: usize) -> String {
        let mut code = String::from("mod outer {\n    impl Thing {\n        fn run() {\n");
        for i in 0..body {
            code.push_str(&format!("            let a{i} = {i};\n"));
        }
        code.push_str("        }\n    }\n}\n");
        code
    }

    /// The cursor's display row is below the pinned headers.
    fn cursor_clear_of_sticky(preview: &CodePreview) -> bool {
        let height = preview.last_area().height as usize;
        let offset = preview.visible_offset();
        let pinned = preview.sticky_lines(&preview.layout(), offset, height).len();
        let row = preview.row_of(preview.cursor_position().unwrap().0);
        row >= offset + pinned
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn scrolled_off_containers_are_pinned_at_the_top() {
        let preview = CodePreview::new(nested_rust(30), "rs");
        render_to_buffer(&preview, 60, 12);
        let mut preview = preview;
        assert!(preview.scroll_by(6));
        let buf = render_to_buffer(&preview, 60, 12);

        assert!(row_text(&buf, 0).contains("mod outer {"), "{:?}", row_text(&buf, 0));
        assert!(row_text(&buf, 1).contains("impl Thing {"), "{:?}", row_text(&buf, 1));
        assert!(row_text(&buf, 2).contains("fn run() {"), "{:?}", row_text(&buf, 2));
        // The headers cover lines 6-8; code resumes with the line below them.
        assert!(row_text(&buf, 3).contains("let a6 = 6;"), "{:?}", row_text(&buf, 3));
        // Pinned headers keep their own line numbers.
        assert!(row_text(&buf, 0).contains("1 "), "{:?}", row_text(&buf, 0));
    }

    #[test]
    fn nothing_is_pinned_at_the_top_of_the_file_or_without_a_grammar() {
        let preview = CodePreview::new(nested_rust(30), "rs");
        let buf = render_to_buffer(&preview, 60, 12);
        assert!(row_text(&buf, 1).contains("impl Thing {"), "{:?}", row_text(&buf, 1));
        assert!(row_text(&buf, 3).contains("let a0 = 0;"), "{:?}", row_text(&buf, 3));

        let mut plain = CodePreview::new(nested_rust(30), "txt");
        render_to_buffer(&plain, 60, 12);
        assert!(plain.scroll_by(6));
        let buf = render_to_buffer(&plain, 60, 12);
        assert!(row_text(&buf, 0).contains("let a3 = 3;"), "{:?}", row_text(&buf, 0));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_header_is_released_once_its_body_scrolls_away() {
        // `fn run` ends on line 5; with its closing brace at the top there
        // is no body left to name, so only the outer two stay pinned.
        let mut preview = CodePreview::new(nested_rust(2) + &"// pad\n".repeat(20), "rs");
        render_to_buffer(&preview, 60, 12);
        assert!(preview.scroll_by(4));
        let buf = render_to_buffer(&preview, 60, 12);
        assert!(row_text(&buf, 0).contains("mod outer {"), "{:?}", row_text(&buf, 0));
        assert!(row_text(&buf, 1).contains("impl Thing {"), "{:?}", row_text(&buf, 1));
        assert!(!row_text(&buf, 2).contains("fn run"), "{:?}", row_text(&buf, 2));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn moving_up_keeps_the_cursor_clear_of_the_sticky_headers() {
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 12);
        preview.jump_to_range(20, None);
        render_to_buffer(&preview, 60, 12);
        while preview.cursor_position().unwrap().0 > 0 {
            assert!(press(&mut preview, 'k'));
            render_to_buffer(&preview, 60, 12);
            assert!(
                cursor_clear_of_sticky(&preview),
                "cursor on line {} hidden under a header",
                preview.cursor_position().unwrap().0
            );
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn jumping_to_a_nested_range_keeps_its_first_line_clear() {
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        render_to_buffer(&preview, 60, 12);
        // Taller than the pane, so the view starts just above the range.
        preview.jump_to_range(2, Some(33));
        render_to_buffer(&preview, 60, 12);
        assert!(cursor_clear_of_sticky(&preview));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn clicking_a_sticky_header_moves_the_cursor_to_it() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 12);
        assert!(preview.scroll_by(10));
        render_to_buffer(&preview, 60, 12);

        let click = Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 20,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert!(preview.handle_event(&click));
        assert_eq!(preview.cursor_position(), Some((1, None)), "the `impl Thing` header");
        render_to_buffer(&preview, 60, 12);
        assert!(cursor_clear_of_sticky(&preview));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn growing_the_pane_does_not_pin_a_header_over_the_cursor() {
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        preview.set_focus(true);
        for line in 3..25 {
            for offset in 0..line {
                render_to_buffer(&preview, 60, 6);
                preview.jump_to_range(line, None);
                preview.scroll_offset.set(offset as u16);
                render_to_buffer(&preview, 60, 6);
                if !cursor_clear_of_sticky(&preview) || preview.visible_offset() != offset {
                    continue;
                }
                render_to_buffer(&preview, 60, 9);
                assert!(
                    cursor_clear_of_sticky(&preview),
                    "cursor on line {line} at offset {offset} covered after growing the pane"
                );
            }
        }
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn dragging_over_a_header_pinned_above_a_bubble_copies_the_header() {
        use crate::selection::{MouseOutcome, MouseSelector, begin_frame};
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        render_to_buffer(&preview, 50, 12);
        preview.set_threads(vec![thread("t1", 4, 4, &["body"])]);
        // Find a view where a bubble row scrolled under a pinned header.
        let (offset, row) = (0..20)
            .find_map(|offset| {
                let layout = preview.layout();
                let pinned = preview.sticky_lines(&layout, offset, 12).len();
                (0..pinned)
                    .find(|k| matches!(layout.rows[offset + k], DisplayRow::Bubble { .. }))
                    .map(|k| (offset, k as u16))
            })
            .expect("some view pins a header over the bubble");
        preview.scroll_offset.set(offset as u16);
        begin_frame();
        let buf = render_to_buffer(&preview, 50, 12);
        let header = row_text(&buf, row);
        let ev =
            |kind, column, row| MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        let mut selector = MouseSelector::new();
        selector.handle(&ev(MouseEventKind::Down(MouseButton::Left), 0, row), &buf);
        selector.handle(&ev(MouseEventKind::Drag(MouseButton::Left), 49, row), &buf);
        let copied =
            match selector.handle(&ev(MouseEventKind::Up(MouseButton::Left), 49, row), &buf) {
                MouseOutcome::Copy(text) => text,
                other => panic!("expected a copy, got {other:?}"),
            };
        assert!(!copied.is_empty() && header.contains(copied.trim()), "{copied:?} vs {header:?}");

        // A drag from the header carries on into the code below it.
        let below = row + 3;
        let last_line = row_text(&buf, below);
        let mut selector = MouseSelector::new();
        selector.handle(&ev(MouseEventKind::Down(MouseButton::Left), 0, row), &buf);
        selector.handle(&ev(MouseEventKind::Drag(MouseButton::Left), 49, below), &buf);
        let copied =
            match selector.handle(&ev(MouseEventKind::Up(MouseButton::Left), 49, below), &buf) {
                MouseOutcome::Copy(text) => text,
                other => panic!("expected a copy, got {other:?}"),
            };
        begin_frame();
        let tail = copied.lines().last().unwrap_or_default().trim();
        assert!(
            !tail.is_empty() && last_line.contains(tail),
            "{copied:?} stopped short of {last_line:?}"
        );
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn a_range_jumped_to_before_the_first_frame_is_not_pinned_over() {
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        // No frame yet: the jump leaves two rows above line 6, which the
        // three enclosing headers would cover.
        preview.jump_to_range(6, None);
        render_to_buffer(&preview, 60, 12);
        assert!(cursor_clear_of_sticky(&preview));
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn picking_a_tall_comment_shows_its_top_below_the_sticky_headers() {
        let mut preview = CodePreview::new(nested_rust(30), "rs");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 12);
        let bodies: Vec<String> = (0..9).map(|i| format!("note {i}")).collect();
        let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
        preview.set_threads(vec![thread("tall", 19, 19, &bodies)]);
        render_to_buffer(&preview, 60, 12);
        assert!(press(&mut preview, 'n'));
        render_to_buffer(&preview, 60, 12);

        let (first, _) = preview.cursor_rows().expect("the comment is picked");
        let offset = preview.visible_offset();
        let pinned = preview.sticky_lines(&preview.layout(), offset, 12).len();
        assert!(first >= offset + pinned, "bubble top {first} under {pinned} headers at {offset}");
    }

    #[test]
    #[cfg_attr(not(feature = "wasm"), ignore = "needs the wasm feature to load registry grammars")]
    fn unfolding_a_comment_does_not_pin_a_header_over_the_cursor() {
        let code = "fn f() {\n}\n".to_string() + &"// pad\n".repeat(4);
        let mut preview = CodePreview::new(code, "rs");
        preview.set_focus(true);
        render_to_buffer(&preview, 60, 3);
        preview.set_threads(vec![thread("t", 1, 1, &["note"])]);
        preview.inline.folded.insert("t".into());
        preview.invalidate_layout();
        preview.jump_to_range(4, None);
        render_to_buffer(&preview, 60, 3);
        for _ in 0..3 {
            assert!(press(&mut preview, 'k'));
            render_to_buffer(&preview, 60, 3);
        }
        assert_eq!(preview.cursor_position(), Some((1, None)));
        assert!(press(&mut preview, 'z'));
        render_to_buffer(&preview, 60, 3);
        assert!(cursor_clear_of_sticky(&preview), "unfolding hid the cursor");
    }
}
