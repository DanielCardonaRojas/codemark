//! A component for rendering simple Markdown-like text for bookmark info.

use crate::component::Component;
use crate::component::search::{self, Jump, Search};
use crate::event::Event;
use pulldown_cmark::{Event as MdEvent, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget, Widget, Wrap,
    },
};
use unicode_width::UnicodeWidthStr;

/// The location and target of a rendered link, used to highlight the focused
/// link and open it.
#[derive(Debug, Clone)]
pub(crate) struct LinkSpan {
    /// Destination URL to open.
    pub(crate) url: String,
    /// The link's visible text: per line it is on (an index into
    /// [`MarkdownPanel::cached_text`]'s lines), the half-open range of that
    /// line's spans, in order. Several when a line break splits the text;
    /// generated prefixes (a blockquote bar, a list item's hang) are left out.
    /// Never empty, and every range holds a span.
    pub(crate) parts: Vec<(usize, std::ops::Range<usize>)>,
}

impl LinkSpan {
    /// The first line the link's text is on.
    fn first_line(&self) -> usize {
        self.parts[0].0
    }
}

/// A link whose text the parser is still reading.
struct PendingLink {
    url: String,
    /// Where the link's text starts in `current_spans`: past the generated
    /// prefix of each line it continues onto.
    from: usize,
    /// The parts on lines already flushed.
    parts: Vec<(usize, std::ops::Range<usize>)>,
}

/// Open a URL in the system default browser. The default `open_link` action;
/// mirrors how `codemark-cli` opens auth URLs (errors are ignored — there is no
/// useful recovery in a TUI redraw).
fn open_in_browser(url: &str) {
    let _ = open::that(url);
}

/// A component that renders simple markdown-style text.
#[derive(Debug, Clone)]
pub struct MarkdownPanel {
    /// The content to display
    content: String,
    /// Vertical scroll offset
    scroll_offset: u16,
    /// Whether the component is focused
    focused: bool,
    /// Last rendered area
    last_area: std::cell::Cell<Rect>,
    /// Cached parsed text to avoid re-parsing on every frame
    cached_text: std::cell::RefCell<Text<'static>>,
    /// Cached content hash to detect when content changes
    cached_content_hash: std::cell::Cell<u64>,
    /// Links discovered in the content, in document order. Rebuilt whenever the
    /// content changes (alongside `cached_text`).
    links: std::cell::RefCell<Vec<LinkSpan>>,
    /// The currently highlighted link, if any. Driven by `n`/`N` navigation and
    /// opened with `Enter`.
    focused_link_index: Option<usize>,
    /// How to open a focused link's URL. A function pointer (so the panel stays
    /// `Clone`/`Debug`) defaulting to the system browser; tests swap in a probe
    /// to capture the dispatched URL without launching anything.
    open_link: fn(&str),
    /// The `/` search over the rendered text. A `RefCell` so render can
    /// recompute the matches lazily after the content changed.
    search: std::cell::RefCell<Search>,
    /// Where the last search jump landed, `(line, char column)`: the next
    /// `n` / `N` (or a longer query) searches from there.
    search_anchor: Option<(usize, usize)>,
    /// A `codemark://` link followed with `Enter`, waiting for the owner to
    /// take it with [`Self::take_route`] and navigate. Internal links never
    /// reach `open_link`.
    pending_route: Option<String>,
}

impl Default for MarkdownPanel {
    fn default() -> Self {
        Self {
            content: String::new(),
            scroll_offset: 0,
            focused: false,
            last_area: std::cell::Cell::default(),
            cached_text: std::cell::RefCell::default(),
            cached_content_hash: std::cell::Cell::default(),
            links: std::cell::RefCell::default(),
            focused_link_index: None,
            open_link: open_in_browser,
            search: std::cell::RefCell::default(),
            search_anchor: None,
            pending_route: None,
        }
    }
}

impl MarkdownPanel {
    /// Create a new markdown panel.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the content.
    pub fn set_markdown(&mut self, content: impl Into<String>) {
        self.content = content.into();
        self.scroll_offset = 0;
        self.focused_link_index = None;
        // Invalidate cache by setting hash to 0
        self.cached_content_hash.set(0);
    }

    /// Take `saved`'s reading position (scroll, focused link) when it showed
    /// the same content: a reload through [`Self::set_markdown`] resets both.
    pub fn keep_position_of(&mut self, saved: &MarkdownPanel) {
        if self.content == saved.content {
            self.scroll_offset = saved.scroll_offset;
            self.focused_link_index = saved.focused_link_index;
        }
    }

    /// Drop the cached styled text so the next render re-reads the palette,
    /// keeping scroll and the focused link (unlike [`Self::set_markdown`]).
    pub fn invalidate_styles(&self) {
        self.cached_content_hash.set(0);
    }

    /// Get the current markdown content.
    pub fn markdown(&self) -> &str {
        &self.content
    }

    /// Where the panel was last drawn.
    #[cfg(test)]
    pub(crate) fn last_area(&self) -> Rect {
        self.last_area.get()
    }

    /// Invalidate the cached hit-test area.
    ///
    /// Mouse handling treats an empty area as "not hovered", so clearing it when
    /// the panel isn't rendered keeps a stale area from capturing scroll input.
    pub fn invalidate_area(&self) {
        self.last_area.set(Rect::default());
    }

    /// Move the viewport by `delta` lines (positive scrolls down, negative up),
    /// clamped to the content bounds. Returns true if the offset changed.
    ///
    /// Unlike the focus-gated key handling, this is a plain viewport move that
    /// callers can drive regardless of focus — e.g. scrolling the preview with
    /// `J`/`K` while focus stays on another pane.
    pub fn scroll_by(&mut self, delta: i32) -> bool {
        let height = self.last_area.get().height as usize;
        let line_count = self.line_count();
        let max_offset = line_count.saturating_sub(height) as i32;
        let old_offset = self.scroll_offset;
        self.scroll_offset = (self.scroll_offset as i32 + delta).clamp(0, max_offset) as u16;
        old_offset != self.scroll_offset
    }

    /// Convert the content into Ratatui `Text`; see [`parse_markdown`].
    fn parse_to_text(&self) -> (Text<'static>, Vec<LinkSpan>) {
        let (lines, links) = parse_markdown(&self.content);
        (Text::from(lines), links)
    }

    /// Advance the focused link by `delta` (`+1` next, `-1` previous), wrapping
    /// around the link list. With no links this is a no-op. From no selection,
    /// `+1` focuses the first link and `-1` the last. Scrolls the newly focused
    /// link into view. Returns whether anything changed (so the caller can mark
    /// the frame dirty).
    fn focus_link(&mut self, delta: isize) -> bool {
        self.refresh_cache();
        let count = self.links.borrow().len();
        if count == 0 {
            return false;
        }
        let next = match self.focused_link_index {
            None if delta > 0 => 0,
            None => count - 1,
            Some(cur) => (cur as isize + delta).rem_euclid(count as isize) as usize,
        };
        if self.focused_link_index == Some(next) {
            return false;
        }
        self.focused_link_index = Some(next);
        self.scroll_focused_link_into_view();
        true
    }

    /// How many lines the panel is scrolled down.
    #[cfg(test)]
    pub(crate) fn scroll_offset(&self) -> u16 {
        self.scroll_offset
    }

    /// Index of the link focused with `n` / `N`, if any.
    #[cfg(test)]
    pub(crate) fn focused_link(&self) -> Option<usize> {
        self.focused_link_index
    }

    /// Follow the currently focused link. An internal `codemark://` link is
    /// held for the owner to navigate to (see [`Self::take_route`]); any other
    /// link opens in the system browser. Returns whether a link was followed.
    fn open_focused_link(&mut self) -> bool {
        let url = self
            .focused_link_index
            .and_then(|idx| self.links.borrow().get(idx).map(|l| l.url.clone()));
        match url {
            Some(url) if crate::route::Route::is_internal(&url) => {
                tracing::debug!(target: "codemark::ui", %url, "following internal link");
                self.pending_route = Some(url);
                true
            }
            Some(url) => {
                (self.open_link)(&url);
                true
            }
            None => false,
        }
    }

    /// Index of the link drawn at screen cell `pos` in the last rendered
    /// frame, if any.
    ///
    /// Re-renders the cached text into a scratch buffer with the same wrap
    /// and scroll, each link's spans tagged with its index in the foreground
    /// color, then reads the tag back from the clicked cell. Wrapping
    /// depends only on the text, so this lands exactly where the frame drew
    /// the link, wrapped lines included, without tracking link geometry on
    /// every frame.
    fn link_at(&self, pos: Position) -> Option<usize> {
        let area = self.last_area.get();
        if !area.contains(pos) {
            return None;
        }
        // The scrollbar thumb is drawn over the rightmost column, hiding any
        // link text beneath it (the rest of the column shows the text).
        if pos.x == area.right() - 1 {
            let mut bar = Buffer::empty(area);
            self.render_scrollbar(area, &mut bar);
            if bar.cell(pos).is_some_and(|c| c.symbol() != " ") {
                return None;
            }
        }
        self.refresh_cache();
        let links = self.links.borrow();
        if links.is_empty() {
            return None;
        }
        let mut text = self.cached_text.borrow().clone();
        text.style = Style::default();
        for line in &mut text.lines {
            line.style = Style::default();
            for span in &mut line.spans {
                span.style = Style::default();
            }
        }
        for (idx, link) in links.iter().enumerate() {
            let Ok(tag) = u32::try_from(idx) else { break };
            let [_, r, g, b] = tag.to_be_bytes();
            for (line, range) in &link.parts {
                let spans = text.lines.get_mut(*line).and_then(|l| l.spans.get_mut(range.clone()));
                for span in spans.into_iter().flatten() {
                    span.style = Style::default().fg(Color::Rgb(r, g, b));
                }
            }
        }
        let mut scratch = Buffer::empty(area);
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((self.scroll_offset, 0))
            .render(area, &mut scratch);
        // Only a wide character's first cell carries its style: a click on
        // the cell it spills into belongs to the character on its left.
        let owner = pos
            .x
            .checked_sub(1)
            .filter(|&x| x >= area.x)
            .filter(|&x| scratch.cell((x, pos.y)).is_some_and(|c| c.symbol().width() > 1))
            .map_or(pos, |x| Position::new(x, pos.y));
        match scratch.cell(owner)?.fg {
            Color::Rgb(r, g, b) => Some(u32::from_be_bytes([0, r, g, b]) as usize),
            _ => None,
        }
    }

    /// Draw the scrollbar on the right edge when content overflows the
    /// viewport, mirroring the code preview. `line_count()` already returns
    /// the wrap-aware total, so the same overflow gating and thumb math apply.
    fn render_scrollbar(&self, area: Rect, buf: &mut Buffer) {
        let height = area.height as usize;
        let total = self.line_count();
        if total > height && height > 0 {
            let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol(super::SCROLLBAR_THUMB)
                .thumb_style(super::scrollbar_style(self.focused));

            // Model `content_length` as the number of scroll positions
            // (`total - height + 1`) so Ratatui 0.29's thumb math yields the
            // correct visible/total ratio and lets the thumb reach the bottom on
            // the last page. See the code preview for the derivation.
            let scroll_positions = total - height + 1;
            let mut scrollbar_state =
                ScrollbarState::new(scroll_positions).position(self.scroll_offset as usize);

            let scrollbar_area = Rect {
                x: area.right().saturating_sub(1),
                y: area.top(),
                width: 1,
                height: area.height,
            };

            scrollbar.render(scrollbar_area, buf, &mut scrollbar_state);
        }
    }

    /// Follow the link under a left click at `pos`, focusing it as `n` / `N`
    /// would. Returns whether the click landed on a link.
    fn click_link(&mut self, pos: Position) -> bool {
        let Some(idx) = self.link_at(pos) else { return false };
        tracing::debug!(target: "codemark::ui", idx, "link clicked");
        self.focused_link_index = Some(idx);
        self.open_focused_link();
        true
    }

    /// Take the `codemark://` URL of the internal link last followed with
    /// `Enter`, if any. The raw URL (not a parsed route) so the navigator can
    /// report a malformed link instead of it silently doing nothing.
    pub fn take_route(&mut self) -> Option<String> {
        self.pending_route.take()
    }

    /// Scroll so the focused link's first row sits within the viewport.
    /// Rows are wrapped rows, the unit `scroll_offset` counts in.
    fn scroll_focused_link_into_view(&mut self) {
        let height = self.last_area.get().height as usize;
        if height == 0 {
            return;
        }
        let Some(line) = self
            .focused_link_index
            .and_then(|idx| self.links.borrow().get(idx).map(LinkSpan::first_line))
        else {
            return;
        };
        let row = self.row_of_line(line);
        let top = self.scroll_offset as usize;
        if row < top {
            self.scroll_offset = row as u16;
        } else if row >= top + height {
            self.scroll_offset = (row + 1 - height) as u16;
        }
    }

    /// Refresh the cached text if content has changed.
    fn refresh_cache(&self) {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        // Calculate hash of current content
        let mut hasher = DefaultHasher::new();
        self.content.hash(&mut hasher);
        let current_hash = hasher.finish();

        // If content changed, re-parse and cache. The cache holds the *base*
        // (un-highlighted) text and the link table; the focused-link highlight is
        // a cheap render-time post-pass keyed on `focused_link_index`, so it
        // doesn't force a re-parse on every `n`/`N` press.
        if self.cached_content_hash.get() != current_hash {
            let (text, links) = self.parse_to_text();
            *self.cached_text.borrow_mut() = text;
            *self.links.borrow_mut() = links;
            self.cached_content_hash.set(current_hash);
        }
    }

    /// Recompute the search's matches if the content changed since they were
    /// found. Searches the rendered text (no markup), line by line.
    fn refresh_search(&self) {
        self.refresh_cache();
        let text = self.cached_text.borrow();
        self.search
            .borrow_mut()
            .refresh(self.cached_content_hash.get(), || text.lines.iter().map(line_plain_text));
    }

    /// Set the `/` search query (empty clears it). A new query scrolls to its
    /// first match from the last match (or the top of the view). Returns
    /// whether the query changed.
    pub fn set_search(&mut self, query: &str) -> bool {
        if !self.search.get_mut().set_query(query) {
            return false;
        }
        tracing::debug!(target: "codemark::ui", query, "markdown search");
        if query.is_empty() {
            self.search_anchor = None;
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
    pub(crate) fn search_current(&self) -> Option<usize> {
        self.refresh_search();
        self.search.borrow().current()
    }

    /// Scroll to the search match `jump` picks. Handled (returns true) even
    /// without matches, so `n` doesn't fall through to link navigation.
    fn search_jump(&mut self, jump: Jump) -> bool {
        self.refresh_search();
        let from = self
            .search_anchor
            .unwrap_or_else(|| (self.line_at_row(self.scroll_offset as usize), 0));
        // Without an anchor the view's top line is where searching starts,
        // so a match on it counts.
        let jump =
            if self.search_anchor.is_none() && jump == Jump::Next { Jump::AtOrAfter } else { jump };
        let Some(found) = self.search.get_mut().jump(from, jump) else {
            return true;
        };
        self.search_anchor = Some((found.line, found.start));
        let width = self.last_area.get().width;
        let within = match self.cached_text.borrow().lines.get(found.line) {
            Some(line) if width > 0 => match_row_within(line, found, width),
            _ => 0,
        };
        let row = self.row_of_line(found.line) + within;
        let height = self.last_area.get().height as usize;
        let top = self.scroll_offset as usize;
        if height > 0 && (row < top || row >= top + height) {
            // Land the match a third of the way down, keeping context above.
            let max = self.line_count().saturating_sub(height);
            self.scroll_offset = row.saturating_sub(height / 3).min(max) as u16;
        }
        true
    }

    /// Wrapped rows each parsed line takes at the current width (1 before
    /// the first render), wrapped the way the rendered paragraph wraps it.
    fn wrapped_rows(&self) -> Vec<usize> {
        self.refresh_cache();
        let width = self.last_area.get().width;
        self.cached_text
            .borrow()
            .lines
            .iter()
            .map(|l| if width == 0 { 1 } else { wrapped_line_rows(l, width) })
            .collect()
    }

    /// First wrapped row of parsed line `line`.
    fn row_of_line(&self, line: usize) -> usize {
        self.wrapped_rows().iter().take(line).sum()
    }

    /// Parsed line shown on wrapped row `row`.
    fn line_at_row(&self, row: usize) -> usize {
        let mut seen = 0;
        for (line, rows) in self.wrapped_rows().into_iter().enumerate() {
            seen += rows;
            if seen > row {
                return line;
            }
        }
        0
    }

    /// Get the rendered line count, accounting for line wrapping the way
    /// the rendered paragraph wraps (see [`wrapped_line_rows`]).
    fn line_count(&self) -> usize {
        if self.last_area.get().width == 0 {
            self.refresh_cache();
            return self.cached_text.borrow().lines.len();
        }
        self.wrapped_rows().iter().sum()
    }
}

/// Rows `line` takes in a paragraph `width` cells wide. Ratatui's own
/// wrapping (word boundaries, display widths), so search positions agree
/// with what is drawn. Lines wrap independently, so one line measures alone.
fn wrapped_line_rows(line: &Line<'static>, width: u16) -> usize {
    Paragraph::new(line.clone()).wrap(Wrap { trim: false }).line_count(width).max(1)
}

/// Which of `line`'s wrapped rows `found` starts on. Word wrapping has no
/// closed form, so the line is drawn alone with the match marked and the
/// mark looked up.
fn match_row_within(line: &Line<'static>, found: search::SearchMatch, width: u16) -> usize {
    const MARK: ratatui::style::Color = crate::theme::SEARCH_CURRENT_BG;
    let rows = wrapped_line_rows(line, width);
    let marked = search::highlight_line(line, &[(found.start, found.end, MARK)]);
    let area = Rect::new(0, 0, width, u16::try_from(rows).unwrap_or(u16::MAX));
    let mut buf = Buffer::empty(area);
    Paragraph::new(marked).wrap(Wrap { trim: false }).render(area, &mut buf);
    (0..area.height).find(|&y| (0..width).any(|x| buf[(x, y)].bg == MARK)).map_or(0, usize::from)
}

/// The text of `line`, as the search sees it.
fn line_plain_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Visual prefix prepended to every line inside a blockquote.
pub(crate) const QUOTE_PREFIX: &str = "┃ ";

/// Columns each list nesting level indents its items by.
const LIST_INDENT: usize = 2;

/// Whether `span` is block decoration rather than text: a list item's indent
/// or marker (`• `, `3. `) or a blockquote bar. Lets a caller that wraps the
/// lines of [`parse_markdown`] hang continuation rows under the text.
pub(crate) fn is_block_prefix(span: &str) -> bool {
    if span.is_empty() {
        return false;
    }
    if span == QUOTE_PREFIX || span == "• " || span.chars().all(|c| c == ' ') {
        return true;
    }
    span.strip_suffix(". ").is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The style currently at the top of the stack (defaulting if somehow empty).
fn top_style(style_stack: &[Style]) -> Style {
    style_stack.last().copied().unwrap_or_default()
}

/// Convert markdown into styled Ratatui [`Line`]s by walking the
/// `pulldown-cmark` event stream, plus the links found along the way.
///
/// `pulldown-cmark` handles CommonMark parsing (including backslash escapes
/// like `\_` and `\*`, which the templates emit via `escape_markdown`) so
/// we no longer scan for inline markers by hand. We translate the linear
/// event stream into styled lines, maintaining a [`Style`] stack so
/// nested inline formatting (`**bold**`, `_italic_`, `` `code` ``) composes
/// correctly, plus a little context to inject blockquote/list prefixes and
/// emulate the prior table layout.
///
/// Spans carry only what the markdown adds (plain text has the default
/// style), so a caller can lay its own base style under them with
/// [`Style::patch`]. Soft breaks end the line, keeping the author's line
/// breaks; nothing is wrapped to a width.
pub(crate) fn parse_markdown(content: &str) -> (Vec<Line<'static>>, Vec<LinkSpan>) {
    let palette = crate::theme::palette();

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();
    // Text inherits the style at the top of this stack.
    let mut style_stack: Vec<Style> = vec![Style::default()];

    // Links discovered so far, plus the in-progress link (if any). When a
    // `Tag::Link` opens we record its URL, the span index where its text
    // begins, and the line it begins on (`lines.len()`); when it closes we
    // capture the span range. Link text is single-line in practice, but a
    // soft break inside it would flush the line and invalidate the start span
    // index — the recorded start line lets us detect that and recover (see
    // `TagEnd::Link`) instead of silently dropping the link.
    let mut links: Vec<LinkSpan> = Vec::new();
    let mut pending_link: Option<PendingLink> = None;

    // Context flags/counters for prefixes and the table layout hack.
    let mut blockquote_depth: usize = 0;
    // One entry per open list: the next item's number, `None` for bullets.
    let mut lists: Vec<Option<u64>> = Vec::new();
    // One entry per open list item: the column its text starts at, where
    // the item's later lines (soft breaks, code lines) line up.
    let mut item_hang: Vec<usize> = Vec::new();
    // Whether the current line continues an open item and still needs that
    // item's indent before its first text.
    let mut continuation = false;
    let mut in_table = false;
    let mut cell_index: usize = 0;
    // The first ("key") table column is padded to a fixed width. Inline
    // formatting splits a cell into several text/code events, so accumulate
    // the cell's visible text here and pad it exactly once on cell close —
    // padding each fragment would inflate the column far past the target.
    let mut key_buf = String::new();

    // Whether `current_spans` holds anything beyond the blockquote prefix.
    macro_rules! has_content {
        () => {
            current_spans
                .iter()
                .any(|s| !s.content.is_empty() && s.content.as_ref() != QUOTE_PREFIX)
        };
    }

    // Push `current_spans` as a finished line (even when empty, so blank
    // lines and paragraph spacing survive), then start a fresh line. When
    // inside a blockquote, seed the new line with the `┃ ` prefix.
    macro_rules! flush_line {
        () => {{
            // A link open across the break keeps the part on this line.
            if let Some(link) = pending_link.as_mut() {
                let part = link.from..current_spans.len();
                if !part.is_empty() {
                    link.parts.push((lines.len(), part));
                }
            }
            lines.push(Line::from(std::mem::take(&mut current_spans)));
            if blockquote_depth > 0 {
                current_spans.push(Span::styled(QUOTE_PREFIX, Style::default().fg(palette.dim)));
            }
            if let Some(link) = pending_link.as_mut() {
                link.from = current_spans.len();
            }
            continuation = !item_hang.is_empty();
        }};
    }

    // Indent a line that continues a list item, before its first text.
    macro_rules! begin_text {
        () => {{
            if continuation {
                continuation = false;
                if let Some(&hang) = item_hang.last() {
                    current_spans.push(Span::raw(" ".repeat(hang)));
                    if let Some(link) = pending_link.as_mut() {
                        link.from = current_spans.len();
                    }
                }
            }
        }};
    }

    // Ensure a blank separator line precedes the next top-level block.
    // `pulldown-cmark` collapses the blank lines between blocks into block
    // structure, so we re-synthesize one space between adjacent blocks
    // (table → heading, paragraph → heading, etc.) — but never at the very
    // top and never two in a row. Nested blocks (list items, blockquote
    // bodies) opt out so their lines stay tight.
    macro_rules! ensure_blank {
        () => {{
            let has_pending = !current_spans.iter().all(|s| s.content.is_empty());
            let last_blank =
                lines.last().is_none_or(|l| l.spans.iter().all(|s| s.content.is_empty()));
            if !has_pending && !lines.is_empty() && !last_blank {
                lines.push(Line::from(""));
            }
        }};
    }

    // Text as written, in the current style. Inside a code block one event
    // can span several lines, so each newline ends the line.
    macro_rules! push_text {
        ($text:expr, $style:expr) => {{
            let style = $style;
            for (i, piece) in $text.split('\n').enumerate() {
                if i > 0 {
                    flush_line!();
                }
                if !piece.is_empty() {
                    begin_text!();
                    current_spans.push(Span::styled(piece.to_string(), style));
                }
            }
        }};
    }

    let parser = Parser::new_ext(content, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH);

    for event in parser {
        match event {
            MdEvent::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    // Headings always stand apart from the preceding block.
                    ensure_blank!();
                    let style = match level {
                        HeadingLevel::H1 => Style::default()
                            .fg(palette.warning)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        _ => Style::default().fg(palette.accent).add_modifier(Modifier::BOLD),
                    };
                    style_stack.push(style);
                }
                Tag::Paragraph => {
                    ensure_blank!();
                }
                Tag::BlockQuote(_) => {
                    ensure_blank!();
                    blockquote_depth += 1;
                    // Blockquote body renders gray + italic, prefixed `┃ `.
                    style_stack
                        .push(Style::default().fg(palette.gray).add_modifier(Modifier::ITALIC));
                    current_spans
                        .push(Span::styled(QUOTE_PREFIX, Style::default().fg(palette.dim)));
                }
                Tag::CodeBlock(_) => {
                    ensure_blank!();
                    style_stack.push(
                        top_style(&style_stack)
                            .fg(palette.warning)
                            .remove_modifier(Modifier::ITALIC),
                    );
                }
                Tag::HtmlBlock => {
                    ensure_blank!();
                }
                Tag::Table(_) => {
                    ensure_blank!();
                    in_table = true;
                }
                Tag::List(start) => {
                    if lists.is_empty() {
                        // Separate the list from the preceding block, but keep
                        // items themselves tight (no blank between them).
                        ensure_blank!();
                    } else if has_content!() {
                        // A nested list starts on its own line, not after
                        // the text of the item holding it.
                        flush_line!();
                    }
                    lists.push(start);
                }
                Tag::Item => {
                    // The item draws its own indent and marker.
                    continuation = false;
                    let depth = lists.len().saturating_sub(1);
                    if depth > 0 {
                        current_spans.push(Span::raw(" ".repeat(depth * LIST_INDENT)));
                    }
                    let marker = match lists.last_mut() {
                        Some(Some(n)) => {
                            *n += 1;
                            format!("{}. ", *n - 1)
                        }
                        _ => "• ".to_string(),
                    };
                    item_hang.push(depth * LIST_INDENT + marker.width());
                    current_spans.push(Span::styled(marker, Style::default().fg(palette.accent)));
                }
                Tag::Strong => {
                    let style = top_style(&style_stack).add_modifier(Modifier::BOLD);
                    style_stack.push(style);
                }
                Tag::Emphasis => {
                    let style = top_style(&style_stack).add_modifier(Modifier::ITALIC);
                    style_stack.push(style);
                }
                Tag::Strikethrough => {
                    let style = top_style(&style_stack).add_modifier(Modifier::CROSSED_OUT);
                    style_stack.push(style);
                }
                Tag::Link { dest_url, .. } => {
                    // Link text renders underlined in the informational color
                    // so it reads as a link; the spans it wraps inherit this
                    // via `top_style`. Remember where the text begins so the
                    // close can record the span range for highlighting/opening.
                    let style =
                        Style::default().fg(palette.info).add_modifier(Modifier::UNDERLINED);
                    style_stack.push(style);
                    // A link opening a list item's continuation line starts
                    // after the item's hang.
                    begin_text!();
                    pending_link = Some(PendingLink {
                        url: dest_url.into_string(),
                        from: current_spans.len(),
                        parts: Vec::new(),
                    });
                }
                Tag::TableHead => {
                    cell_index = 0;
                }
                Tag::TableRow => {
                    cell_index = 0;
                }
                Tag::TableCell => {
                    // Columns after the key are separated by a bar.
                    if cell_index > 1 {
                        current_spans.push(Span::styled(" │ ", Style::default().fg(palette.dim)));
                    }
                    // First column ("key") renders dim, like the prior layout.
                    let style = if cell_index == 0 {
                        Style::default().fg(palette.dim)
                    } else {
                        top_style(&style_stack)
                    };
                    style_stack.push(style);
                }
                _ => {}
            },
            MdEvent::End(tag) => match tag {
                TagEnd::Heading(_) => {
                    style_stack.pop();
                    flush_line!();
                    // H1 keeps a trailing blank line so the title stands out
                    // even when content follows immediately.
                    if matches!(tag, TagEnd::Heading(HeadingLevel::H1)) {
                        flush_line!();
                    }
                }
                TagEnd::Paragraph => {
                    flush_line!();
                }
                TagEnd::BlockQuote(_) => {
                    style_stack.pop();
                    blockquote_depth = blockquote_depth.saturating_sub(1);
                    // The inner paragraph's flush already emitted the quote's
                    // last line and speculatively re-seeded `current_spans`
                    // with a "┃ " prefix. If only that prefix (or nothing) is
                    // pending, drop it so the closed quote leaves no stray bar
                    // line; otherwise flush any genuine trailing content.
                    if has_content!() {
                        flush_line!();
                    } else {
                        current_spans.clear();
                    }
                }
                TagEnd::CodeBlock => {
                    style_stack.pop();
                    // The block's text ends in a newline, which already
                    // closed its last line.
                    if has_content!() {
                        flush_line!();
                    }
                }
                TagEnd::HtmlBlock => {
                    if has_content!() {
                        flush_line!();
                    }
                }
                TagEnd::List(_) => {
                    lists.pop();
                }
                TagEnd::Item => {
                    // An item whose last line a nested list or paragraph
                    // already emitted leaves nothing to flush.
                    // Pop first, so the next line continues the enclosing
                    // item, if any.
                    item_hang.pop();
                    if has_content!() {
                        flush_line!();
                    } else {
                        continuation = !item_hang.is_empty();
                    }
                }
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough => {
                    style_stack.pop();
                }
                TagEnd::Link => {
                    style_stack.pop();
                    // The last part sits on the line still being built, at
                    // the index it gets once flushed. A link with no visible
                    // text (`[](…)`) is skipped.
                    if let Some(mut link) = pending_link.take() {
                        let part = link.from..current_spans.len();
                        if !part.is_empty() {
                            link.parts.push((lines.len(), part));
                        }
                        if !link.parts.is_empty() {
                            links.push(LinkSpan { url: link.url, parts: link.parts });
                        }
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                }
                TagEnd::TableHead => {
                    flush_line!();
                }
                TagEnd::TableRow => {
                    flush_line!();
                }
                TagEnd::TableCell => {
                    if cell_index == 0 {
                        // Pad the fully-accumulated key once, so inline
                        // formatting in the cell can't inflate the width.
                        let style = top_style(&style_stack);
                        current_spans.push(Span::styled(format!("{:<14} ", key_buf), style));
                        key_buf.clear();
                    }
                    style_stack.pop();
                    cell_index += 1;
                }
                _ => {}
            },
            // Raw HTML is shown as written: `Vec<u8>` in prose parses as an
            // inline tag, and dropping it would silently lose characters.
            MdEvent::Text(text) | MdEvent::InlineHtml(text) => {
                if in_table && cell_index == 0 {
                    // Buffer the key column; padded once at TagEnd::TableCell.
                    key_buf.push_str(text.as_ref());
                } else {
                    push_text!(text, top_style(&style_stack));
                }
            }
            // A block of HTML arrives a line at a time, each ending in `\n`.
            MdEvent::Html(text) => {
                push_text!(text, top_style(&style_stack));
            }
            MdEvent::Code(text) => {
                if in_table && cell_index == 0 {
                    // Inline code in a key cell still counts toward its width.
                    key_buf.push_str(text.as_ref());
                } else {
                    begin_text!();
                    // Code stays upright even inside emphasis or a quote.
                    let style = top_style(&style_stack)
                        .fg(palette.warning)
                        .remove_modifier(Modifier::ITALIC);
                    current_spans.push(Span::styled(text.into_string(), style));
                }
            }
            MdEvent::SoftBreak | MdEvent::HardBreak => {
                flush_line!();
            }
            MdEvent::Rule => {
                flush_line!();
                lines.push(Line::from(Span::styled(
                    "─".repeat(20),
                    Style::default().fg(palette.dim),
                )));
            }
            _ => {}
        }
    }

    // Emit any trailing spans that weren't terminated by a block end.
    if has_content!() {
        lines.push(Line::from(std::mem::take(&mut current_spans)));
    }

    // Drop trailing blank lines so block terminators (paragraphs, the H1
    // spacer) don't leave dangling empty rows at the end of the panel.
    // A link's parts always hold spans, so trimming never invalidates a
    // recorded part.
    while lines.last().is_some_and(|l| l.spans.iter().all(|s| s.content.is_empty())) {
        lines.pop();
    }

    (lines, links)
}

impl Component for MarkdownPanel {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.last_area.set(area);
        self.refresh_cache();
        let mut text = self.cached_text.borrow().clone();
        // Highlight the focused link by reversing its spans. Done here (not in
        // the cache) so navigation doesn't re-parse; the link table indexes into
        // the same line/span layout `cached_text` holds.
        if let Some(idx) = self.focused_link_index
            && let Some(link) = self.links.borrow().get(idx)
        {
            for (line, range) in &link.parts {
                let spans = text.lines.get_mut(*line).and_then(|l| l.spans.get_mut(range.clone()));
                for span in spans.into_iter().flatten() {
                    span.style = span.style.add_modifier(Modifier::REVERSED);
                }
            }
        }
        // Paint search matches over the text, the current one brighter.
        self.refresh_search();
        {
            let search = self.search.borrow();
            let mut by_line: std::collections::BTreeMap<usize, Vec<(usize, usize, _)>> =
                std::collections::BTreeMap::new();
            for (i, m) in search.matches().iter().enumerate() {
                let color = if search.current() == Some(i) {
                    crate::theme::SEARCH_CURRENT_BG
                } else {
                    crate::theme::SEARCH_MATCH_BG
                };
                by_line.entry(m.line).or_default().push((m.start, m.end, color));
            }
            for (line, ranges) in by_line {
                if let Some(l) = text.lines.get_mut(line) {
                    *l = search::highlight_line(l, &ranges);
                }
            }
        }
        let paragraph =
            Paragraph::new(text).wrap(Wrap { trim: false }).scroll((self.scroll_offset, 0));

        paragraph.render(area, buf);

        self.render_scrollbar(area, buf);
    }

    fn handle_event(&mut self, event: &Event) -> bool {
        match event {
            Event::Key(key) => {
                if !self.focused {
                    return false;
                }
                match key.code {
                    ratatui::crossterm::event::KeyCode::Down
                    | ratatui::crossterm::event::KeyCode::Char('j') => self.scroll_by(1),
                    ratatui::crossterm::event::KeyCode::Up
                    | ratatui::crossterm::event::KeyCode::Char('k') => self.scroll_by(-1),
                    // Link navigation: `n` focuses the next link, `N` the previous
                    // one (wrapping). `n`/`N` reach the panel only when the right
                    // pane is focused. `Tab` (focus cycling) and `[`/`]` (tab
                    // switching in `TabbedPanel`) are both claimed upstream, so
                    // neither can drive link navigation here.
                    // While a `/` search is active `n` / `N` cycle its
                    // matches; `}` / `{` always move between links.
                    ratatui::crossterm::event::KeyCode::Char('n') if self.search_active() => {
                        self.search_jump(Jump::Next)
                    }
                    ratatui::crossterm::event::KeyCode::Char('N') if self.search_active() => {
                        self.search_jump(Jump::Prev)
                    }
                    ratatui::crossterm::event::KeyCode::Char('n' | '}') => self.focus_link(1),
                    ratatui::crossterm::event::KeyCode::Char('N' | '{') => self.focus_link(-1),
                    // Open the focused link in the system browser.
                    ratatui::crossterm::event::KeyCode::Enter => self.open_focused_link(),
                    _ => false,
                }
            }
            Event::Mouse(mouse) => {
                let area = self.last_area.get();
                let pos = Position::new(mouse.column, mouse.row);
                let is_hovered = area.contains(pos);

                match mouse.kind {
                    // A click on a link follows it, like `n` / `N` then `Enter`.
                    ratatui::crossterm::event::MouseEventKind::Down(
                        ratatui::crossterm::event::MouseButton::Left,
                    ) if is_hovered => self.click_link(pos),
                    ratatui::crossterm::event::MouseEventKind::ScrollDown if is_hovered => {
                        let height = area.height as usize;
                        let line_count = self.line_count();
                        if line_count > height {
                            let old_offset = self.scroll_offset;
                            self.scroll_offset = self
                                .scroll_offset
                                .saturating_add(1)
                                .min((line_count - height) as u16);
                            return old_offset != self.scroll_offset;
                        }
                        false
                    }
                    ratatui::crossterm::event::MouseEventKind::ScrollUp if is_hovered => {
                        let old_offset = self.scroll_offset;
                        self.scroll_offset = self.scroll_offset.saturating_sub(1);
                        old_offset != self.scroll_offset
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
        // Clear the focused link when focus leaves so the REVERSED highlight,
        // which `render` applies unconditionally, doesn't linger on an unfocused
        // panel after the user tabs away.
        if !focused {
            self.focused_link_index = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render `input` through the full markdown pipeline and collapse the
    /// result into the visible text it produces, one entry per line.
    fn rendered_lines(input: &str) -> Vec<String> {
        let mut panel = MarkdownPanel::new();
        panel.set_markdown(input);
        panel
            .parse_to_text()
            .0
            .lines
            .into_iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect()
    }

    /// Render `input` and join every line's visible text into one string.
    fn rendered_text(input: &str) -> String {
        rendered_lines(input).join("\n")
    }

    /// The index of the line whose visible text equals `needle`.
    fn line_index(lines: &[String], needle: &str) -> usize {
        lines.iter().position(|l| l == needle).unwrap_or_else(|| panic!("missing {needle:?}"))
    }

    #[test]
    fn adjacent_blocks_are_separated_by_a_blank_line() {
        // pulldown-cmark collapses the blank lines between blocks into block
        // structure, so the renderer must re-synthesize a separator. A heading
        // following a table (as in `codemark_show.md`'s Metadata → Resolution
        // History) previously butted right up against the table's last row.
        let md = "## Metadata\n| Property | Value |\n|---|---|\n| **Commit** | abc |\n\n## Resolution History\n\nbody";
        let lines = rendered_lines(md);

        let commit = line_index(&lines, "Commit         abc");
        let history = line_index(&lines, "Resolution History");
        assert!(history > commit + 1, "expected blank line between table and heading: {lines:?}");
        assert!(lines[commit + 1].is_empty(), "line after table row should be blank: {lines:?}");

        // The heading is likewise separated from the paragraph that follows it.
        let body = line_index(&lines, "body");
        assert!(body > history + 1, "expected blank line between heading and body: {lines:?}");
    }

    #[test]
    fn consecutive_label_lines_stay_tight() {
        // Resolution History emits `**ID:** ...\n**Date:** ...` with single
        // newlines (soft breaks); those must remain adjacent, not blank-separated.
        let lines = rendered_lines("**ID:** 56c2fc13\n**Date:** 2026");
        let id = line_index(&lines, "ID: 56c2fc13");
        assert_eq!(lines.get(id + 1).map(String::as_str), Some("Date: 2026"), "{lines:?}");
    }

    #[test]
    fn no_leading_blank_line() {
        // The first block never gets a synthesized blank line above it.
        let lines = rendered_lines("# Title\n\nbody");
        assert_eq!(lines.first().map(String::as_str), Some("Title"));
    }

    /// Find the first span whose content matches `needle`, returning its style.
    fn style_of(panel: &MarkdownPanel, needle: &str) -> Option<Style> {
        panel
            .parse_to_text()
            .0
            .lines
            .into_iter()
            .flat_map(|line| line.spans.into_iter())
            .find(|s| s.content.contains(needle))
            .map(|s| s.style)
    }

    #[test]
    fn backslash_escapes_are_consumed() {
        // Underscores escaped by the templates (via `escape_markdown`) must not
        // show their backslash. pulldown-cmark unescapes them per CommonMark.
        assert_eq!(rendered_text("function upsert\\_repo"), "function upsert_repo");
        assert_eq!(rendered_text("resolve\\_server\\_and\\_token"), "resolve_server_and_token");
        // Other escaped punctuation is likewise unescaped.
        assert_eq!(rendered_text("a\\*b\\#c"), "a*b#c");
        // Escaped double quotes (e.g. from a query predicate's string literal)
        // are unescaped too. CommonMark unescapes any backslashed ASCII
        // punctuation, so `\"` collapses to a literal `"`.
        assert_eq!(rendered_text("match \\\"create_session\\\""), "match \"create_session\"");
    }

    #[test]
    fn escaped_formatting_chars_are_literal() {
        // An escaped backtick stays literal rather than opening a code span.
        assert_eq!(rendered_text("use \\`code\\` here"), "use `code` here");
        // A trailing backslash with nothing to escape is preserved.
        assert_eq!(rendered_text("ends with\\"), "ends with\\");
    }

    #[test]
    fn generic_signatures_survive_in_prose_and_code_spans() {
        // Bare `<T>` parses as inline HTML; it is shown as written rather
        // than dropped, so comments mentioning `Vec<u8>` keep their text.
        assert_eq!(rendered_text("impl<T> Service<T> {"), "impl<T> Service<T> {");
        assert_eq!(rendered_text("<details>\nhidden\n</details>"), "<details>\nhidden\n</details>");
        // Wrapped, it comes through verbatim too — angle brackets included.
        assert_eq!(rendered_text("`impl<T> Service<T> {`"), "impl<T> Service<T> {");
        // A breadcrumb line as the templates now emit it.
        assert_eq!(
            rendered_text("`6` `    async fn get<K: Key>(&self) -> Result<Vec<u8>> {`"),
            "6     async fn get<K: Key>(&self) -> Result<Vec<u8>> {"
        );
    }

    #[test]
    fn ordered_lists_keep_their_numbers() {
        assert_eq!(rendered_lines("3. three\n4. four"), vec!["3. three", "4. four"]);
    }

    #[test]
    fn nested_lists_start_their_own_indented_lines() {
        assert_eq!(
            rendered_lines("- outer\n  - inner\n  - inner two\n- next"),
            vec!["• outer", "  • inner", "  • inner two", "• next"]
        );
    }

    #[test]
    fn list_items_keep_their_indent_across_line_breaks() {
        assert_eq!(
            rendered_lines("- outer\n  - first\n    second\n- next\n  more"),
            vec!["• outer", "  • first", "    second", "• next", "  more"]
        );
        assert_eq!(
            rendered_lines("1. code:\n\n   ```\n   a\n   b\n   ```\n\nafter"),
            vec!["1. code:", "", "   a", "   b", "", "after"]
        );
    }

    #[test]
    fn table_cells_after_the_key_are_separated() {
        assert_eq!(
            rendered_lines(
                "| check | state | next |\n|---|---|---|\n| a_very_long_key | failed | retry |"
            ),
            vec!["check          state │ next", "a_very_long_key failed │ retry"]
        );
    }

    #[test]
    fn code_blocks_keep_their_lines_and_indentation() {
        let md = "before\n\n```rust\nfn main() {\n    run();\n}\n```\nafter";
        assert_eq!(
            rendered_lines(md),
            vec!["before", "", "fn main() {", "    run();", "}", "", "after"]
        );
        let mut panel = MarkdownPanel::new();
        panel.set_markdown(md);
        let style = style_of(&panel, "run();").unwrap();
        assert_eq!(style.fg, Some(crate::theme::palette().warning));
    }

    #[test]
    fn code_spans_stay_upright_inside_emphasis() {
        let mut panel = MarkdownPanel::new();
        panel.set_markdown("_see `x` here_");
        let code = style_of(&panel, "x").unwrap();
        assert!(code.sub_modifier.contains(Modifier::ITALIC), "{code:?}");
        let em = style_of(&panel, "see").unwrap();
        assert!(em.add_modifier.contains(Modifier::ITALIC), "{em:?}");
    }

    #[test]
    fn strikethrough_is_crossed_out() {
        let mut panel = MarkdownPanel::new();
        panel.set_markdown("a ~~gone~~ b");
        assert_eq!(rendered_text("a ~~gone~~ b"), "a gone b");
        let style = style_of(&panel, "gone").unwrap();
        assert!(style.add_modifier.contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn unescaped_formatting_still_applies() {
        // Code spans and bold/italic markers are stripped, leaving plain text.
        assert_eq!(rendered_text("see `registry.rs` now"), "see registry.rs now");
        assert_eq!(rendered_text("this is **bold** text"), "this is bold text");
        assert_eq!(rendered_text("this is _italic_ text"), "this is italic text");
    }

    #[test]
    fn inline_styles_carry_their_modifiers() {
        let mut panel = MarkdownPanel::new();
        panel.set_markdown("a **bold** and `code` and _em_ word");

        let bold = style_of(&panel, "bold").expect("bold span");
        assert!(bold.add_modifier.contains(Modifier::BOLD));

        let em = style_of(&panel, "em").expect("italic span");
        assert!(em.add_modifier.contains(Modifier::ITALIC));

        let code = style_of(&panel, "code").expect("code span");
        assert_eq!(code.fg, Some(crate::theme::palette().warning));
    }

    #[test]
    fn headings_get_their_styles_and_h1_spacing() {
        let lines = rendered_lines("# Title\n\nbody");
        // H1 keeps the trailing blank line the prior renderer emitted.
        assert_eq!(lines.first().map(String::as_str), Some("Title"));
        assert_eq!(lines.get(1).map(String::as_str), Some(""));

        let mut panel = MarkdownPanel::new();
        panel.set_markdown("# Title");
        let h1 = style_of(&panel, "Title").expect("h1 span");
        assert_eq!(h1.fg, Some(crate::theme::palette().warning));
        assert!(h1.add_modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));

        panel.set_markdown("## Sub");
        let h2 = style_of(&panel, "Sub").expect("h2 span");
        assert_eq!(h2.fg, Some(crate::theme::palette().accent));
        assert!(h2.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn list_items_get_bullet_prefix() {
        let lines = rendered_lines("- one\n- two");
        assert!(lines.iter().any(|l| l == "• one"));
        assert!(lines.iter().any(|l| l == "• two"));
    }

    #[test]
    fn blockquotes_get_bar_prefix() {
        let lines = rendered_lines("> quoted text");
        assert!(lines.iter().any(|l| l.starts_with("┃ ") && l.contains("quoted text")));
        // The quote must not leave a stray prefix-only "┃ " line behind it: the
        // flush at `End(BlockQuote)` should not emit the seeded prefix as a line.
        assert!(!lines.iter().any(|l| l.trim_end() == "┃"), "stray blockquote bar line: {lines:?}");
    }

    #[test]
    fn multiline_blockquote_has_no_phantom_lines() {
        // Each quoted line keeps its prefix; no extra bar line trails the block.
        let lines = rendered_lines("> line one\n> line two\n\nafter");
        let bar_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("┃ ")).collect();
        assert_eq!(bar_lines.len(), 2, "expected exactly two quoted lines: {lines:?}");
        assert!(lines.iter().any(|l| l == "after"));
    }

    #[test]
    fn tag_line_and_thematic_break_render_sanely() {
        // The `## Tags` body in the templates renders ` #foo #bar ` — the
        // leading space means it is plain text, not an ATX heading.
        assert_eq!(rendered_lines(" #foo #bar "), vec!["#foo #bar".to_string()]);

        // The `---` separator between comments is a thematic break, drawn as a
        // dim horizontal rule rather than literal dashes.
        let lines = rendered_lines("first\n\n---\n\nsecond");
        assert!(lines.iter().any(|l| l.contains('─')), "expected rule, got {lines:?}");
        assert!(!lines.iter().any(|l| l == "---"), "raw dashes leaked: {lines:?}");
    }

    #[test]
    fn tables_pad_the_key_column_and_drop_separator() {
        let table = "| Property | Value |\n|----------|-------|\n| **File** | src/lib.rs |";
        let lines = rendered_lines(table);
        // Header row renders, padded to the fixed key width.
        assert!(lines.iter().any(|l| l.starts_with("Property") && l.contains("Value")));
        // The `---` separator row is consumed, not rendered.
        assert!(!lines.iter().any(|l| l.contains("---")));
        // The key column is left-padded to 15 columns.
        let file_row = lines.iter().find(|l| l.contains("src/lib.rs")).expect("value row");
        assert!(file_row.starts_with("File           "), "got: {file_row:?}");
    }

    #[test]
    fn table_key_with_inline_formatting_pads_once() {
        // A key cell split into several events by inline formatting must be
        // padded as a single 15-wide field, not per fragment.
        let table = "| Key **X** | val |\n|---|---|\n| Row | v |";
        let lines = rendered_lines(table);
        let header = lines.iter().find(|l| l.contains("val")).expect("header row");
        // The cell text ("Key X") is padded to a single 15-wide field, then the
        // value follows — not each fragment padded separately.
        assert!(header.starts_with("Key X          val"), "got: {header:?}");
        // The value sits at column 15, proving the key was padded exactly once.
        assert_eq!(header.find("val"), Some(15), "value not at column 15: {header:?}");
    }

    // ── Links ────────────────────────────────────────────────────────────

    use ratatui::crossterm::event::{KeyCode, KeyEvent};

    // Captures the last URL passed to `open_link`, so a test can assert which
    // link `Enter` dispatched without launching a browser. `fn` pointers can't
    // close over locals, so the probe writes through this thread-local.
    thread_local! {
        static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_open(url: &str) {
        OPENED.with(|o| o.borrow_mut().push(url.to_string()));
    }

    /// A focused panel whose `Enter` action records the URL instead of opening it.
    fn link_panel(input: &str) -> MarkdownPanel {
        OPENED.with(|o| o.borrow_mut().clear());
        let mut panel = MarkdownPanel::new();
        panel.open_link = record_open;
        panel.set_markdown(input);
        panel.set_focus(true);
        // Give the panel a viewport so scroll-into-view math has a height.
        panel.last_area.set(Rect::new(0, 0, 80, 24));
        panel
    }

    fn press(panel: &mut MarkdownPanel, code: KeyCode) -> bool {
        panel.handle_event(&Event::Key(KeyEvent::from(code)))
    }

    #[test]
    fn link_text_renders_styled_without_markup() {
        // `[text](url)` shows just `text`, underlined in the info color — no
        // brackets or parenthesized URL leak into the visible output.
        let panel = link_panel("see [the docs](https://example.com/docs) now");
        let lines: Vec<String> = panel
            .parse_to_text()
            .0
            .lines
            .into_iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect();
        assert_eq!(lines, vec!["see the docs now".to_string()]);

        let style = style_of(&panel, "the docs").expect("link span");
        assert_eq!(style.fg, Some(crate::theme::palette().info));
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn links_are_parsed_in_document_order() {
        // The link table captures each destination URL, in order.
        let panel = link_panel("[a](https://a.test) and [b](https://b.test)");
        panel.refresh_cache();
        let urls: Vec<String> = panel.links.borrow().iter().map(|l| l.url.clone()).collect();
        assert_eq!(urls, vec!["https://a.test".to_string(), "https://b.test".to_string()]);
    }

    #[test]
    fn n_and_shift_n_cycle_focused_link_with_wraparound() {
        // `n` advances through links and wraps; `N` steps back and wraps. The
        // focused link's spans pick up the REVERSED highlight on render.
        let mut panel = link_panel("[a](https://a.test) [b](https://b.test)");
        assert_eq!(panel.focused_link_index, None);

        assert!(press(&mut panel, KeyCode::Char('n')));
        assert_eq!(panel.focused_link_index, Some(0));
        assert!(press(&mut panel, KeyCode::Char('n')));
        assert_eq!(panel.focused_link_index, Some(1));
        // Wrap forward back to the first link.
        assert!(press(&mut panel, KeyCode::Char('n')));
        assert_eq!(panel.focused_link_index, Some(0));
        // `N` wraps backward to the last link.
        assert!(press(&mut panel, KeyCode::Char('N')));
        assert_eq!(panel.focused_link_index, Some(1));
    }

    #[test]
    fn navigation_keys_are_inert_without_links() {
        // With no links, `n`/`N` don't claim the key (return false) so they can
        // fall through to any other handler.
        let mut panel = link_panel("plain text, no links");
        assert!(!press(&mut panel, KeyCode::Char('n')));
        assert!(!press(&mut panel, KeyCode::Char('N')));
        assert_eq!(panel.focused_link_index, None);
    }

    #[test]
    fn focused_link_is_highlighted_on_render() {
        // The rendered (post-pass) text reverses exactly the focused link's spans.
        let mut panel = link_panel("[a](https://a.test) [b](https://b.test)");
        press(&mut panel, KeyCode::Char('n')); // focus link 0

        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 4));
        panel.render(Rect::new(0, 0, 80, 4), &mut buf);

        // The first cell of "a" should be reversed.
        let a_cell = buf.cell((0, 0)).expect("cell at link a");
        assert!(a_cell.modifier.contains(Modifier::REVERSED), "link a not highlighted");
    }

    #[test]
    fn enter_opens_the_focused_link() {
        let mut panel = link_panel("go to [home](https://home.test)");
        // Enter with no focus opens nothing.
        assert!(!press(&mut panel, KeyCode::Enter));
        OPENED.with(|o| assert!(o.borrow().is_empty()));

        press(&mut panel, KeyCode::Char('n')); // focus the link
        assert!(press(&mut panel, KeyCode::Enter));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://home.test".to_string()]));
    }

    #[test]
    fn enter_holds_an_internal_link_as_a_route_instead_of_opening_it() {
        let mut panel = link_panel("[web](https://web.test) [step](codemark://bookmark/1a2b3c4d)");
        assert_eq!(panel.take_route(), None);

        press(&mut panel, KeyCode::Char('N')); // focus the last link
        assert!(press(&mut panel, KeyCode::Enter));
        OPENED.with(|o| assert!(o.borrow().is_empty(), "internal link reached the browser"));
        assert_eq!(panel.take_route().as_deref(), Some("codemark://bookmark/1a2b3c4d"));
        // Taking it consumes it.
        assert_eq!(panel.take_route(), None);
    }

    fn click(panel: &mut MarkdownPanel, x: u16, y: u16) -> bool {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        panel.handle_event(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }))
    }

    /// Render `panel` into `area`, as a frame would before a click.
    fn draw(panel: &MarkdownPanel, area: Rect) {
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
    }

    #[test]
    fn clicking_a_link_opens_it_and_focuses_it() {
        let mut panel = link_panel("go to [home](https://home.test) or [away](https://away.test)");
        let area = Rect::new(2, 1, 60, 5);
        draw(&panel, area);
        // "go to " is 6 cells, so "home" spans columns 8..12.
        assert!(!click(&mut panel, 7, 1), "a click before the link opens nothing");
        OPENED.with(|o| assert!(o.borrow().is_empty()));

        assert!(click(&mut panel, 9, 1));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://home.test".to_string()]));
        assert_eq!(panel.focused_link_index, Some(0));
    }

    #[test]
    fn clicking_an_internal_link_holds_it_as_a_route() {
        let mut panel = link_panel("[step](codemark://bookmark/1a2b3c4d)");
        draw(&panel, Rect::new(0, 0, 40, 3));
        assert!(click(&mut panel, 1, 0));
        OPENED.with(|o| assert!(o.borrow().is_empty(), "internal link reached the browser"));
        assert_eq!(panel.take_route().as_deref(), Some("codemark://bookmark/1a2b3c4d"));
    }

    #[test]
    fn clicks_hit_wrapped_and_scrolled_links() {
        // Narrow enough that the link wraps onto the second row.
        let mut panel = link_panel("some words then [a wrapped link](https://wrap.test)\n\nend");
        let area = Rect::new(0, 0, 20, 2);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        let row1: String = (0..20).map(|x| buf[(x, 1)].symbol().to_string()).collect();
        let col = row1.find("link").expect("link wrapped onto row 1") as u16;
        assert!(click(&mut panel, col, 1));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://wrap.test".to_string()]));

        // Scrolled one row down, the wrapped half sits on the top row.
        OPENED.with(|o| o.borrow_mut().clear());
        panel.scroll_offset = 1;
        draw(&panel, area);
        assert!(click(&mut panel, col, 0));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://wrap.test".to_string()]));
    }

    #[test]
    fn every_line_of_a_split_link_is_clickable() {
        let mut panel = link_panel("[multi\nline link](https://split.test)");
        draw(&panel, Rect::new(0, 0, 40, 4));
        assert!(click(&mut panel, 1, 0), "first line of the link");
        assert!(click(&mut panel, 1, 1), "second line of the link");
        OPENED.with(|o| assert_eq!(o.borrow().len(), 2));
    }

    #[test]
    fn clicks_on_the_scrollbar_thumb_do_not_open_links() {
        // Links reach the last column of an overflowing panel: the thumb
        // hides the one on the top row; the bottom row's is drawn.
        let mut panel = link_panel(
            "[abcde](https://top.test)\n\n[vwxyz](https://bottom.test)\n\nmore\n\nlines\n\nhere",
        );
        let area = Rect::new(0, 0, 5, 3);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        assert_eq!(buf[(4, 0)].symbol(), super::super::SCROLLBAR_THUMB, "thumb on the top row");
        assert_ne!(buf[(4, 2)].symbol(), super::super::SCROLLBAR_THUMB, "no thumb on row 2");

        assert!(!click(&mut panel, 4, 0), "under the thumb");
        assert!(click(&mut panel, 3, 0));
        assert!(click(&mut panel, 4, 2), "visible text in the scrollbar column");
        OPENED.with(|o| {
            let opened = o.borrow();
            assert_eq!(opened.as_slice(), ["https://top.test", "https://bottom.test"]);
        });
    }

    #[test]
    fn a_split_link_in_a_blockquote_leaves_out_the_bar() {
        let mut panel = link_panel("> [first\n> second\n> third](https://quote.test)");
        let area = Rect::new(0, 0, 30, 4);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        let row = |y: u16| (0..30).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        for y in 0..3 {
            assert!(row(y).starts_with(QUOTE_PREFIX), "row {y}: {}", row(y));
        }
        let bar = QUOTE_PREFIX.width() as u16;
        assert!(!click(&mut panel, 0, 1), "the bar on a continuation line");
        assert!(!click(&mut panel, 0, 2), "the bar on the last line");
        assert!(click(&mut panel, bar, 1));
        assert!(click(&mut panel, bar, 2));
        OPENED.with(|o| assert_eq!(o.borrow().len(), 2));

        // The focus highlight leaves the bar alone too.
        press(&mut panel, KeyCode::Char('n'));
        panel.render(area, &mut buf);
        assert!(!buf[(0, 2)].modifier.contains(Modifier::REVERSED), "bar highlighted");
        assert!(buf[(bar, 2)].modifier.contains(Modifier::REVERSED), "label not highlighted");
    }

    #[test]
    fn a_split_link_ending_on_an_empty_line_is_kept() {
        let mut panel = link_panel("[abc\n](https://tail.test)");
        draw(&panel, Rect::new(0, 0, 20, 3));
        assert_eq!(panel.links.borrow().len(), 1);
        assert!(click(&mut panel, 1, 0));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://tail.test".to_string()]));
    }

    #[test]
    fn label_text_that_looks_like_a_prefix_stays_part_of_the_link() {
        // The code span `1. ` reads like a list marker but is label text.
        let panel = link_panel("[first\n`1. `](https://label.test)");
        panel.refresh_cache();
        assert_eq!(panel.links.borrow()[0].parts, vec![(0, 0..1), (1, 0..1)]);
    }

    #[test]
    fn a_link_on_a_list_continuation_line_leaves_out_the_hang() {
        let mut panel = link_panel("- before\n  [target](https://hang.test)");
        draw(&panel, Rect::new(0, 0, 30, 3));
        // `• ` hangs the continuation line two columns in.
        assert!(!click(&mut panel, 0, 1), "the hang");
        assert!(click(&mut panel, 2, 1));
        OPENED.with(|o| assert_eq!(o.borrow().as_slice(), ["https://hang.test".to_string()]));
    }

    #[test]
    fn a_link_whose_first_line_is_empty_starts_on_its_text() {
        let panel = link_panel("[\nlabel](https://head.test)");
        panel.refresh_cache();
        assert_eq!(panel.links.borrow()[0].parts, vec![(1, 0..1)]);
    }

    #[test]
    fn focusing_a_link_below_wrapped_text_scrolls_it_into_view() {
        // 100 characters wrap to 5 rows at width 20: the link is on parsed
        // line 2 but wrapped row 6.
        let mut panel =
            link_panel(&format!("{}\n\n[target](https://row.test)", "word ".repeat(20)));
        let area = Rect::new(0, 0, 20, 3);
        draw(&panel, area);
        press(&mut panel, KeyCode::Char('n'));
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        let shown = (0..3).any(|y| {
            (0..20).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>().contains("target")
        });
        assert!(shown, "focused link scrolled into view (offset {})", panel.scroll_offset);
    }

    #[test]
    fn both_cells_of_a_wide_character_link_are_clickable() {
        let mut panel = link_panel("[界](https://wide.test) x");
        draw(&panel, Rect::new(0, 0, 20, 2));
        assert!(click(&mut panel, 0, 0), "left cell");
        assert!(click(&mut panel, 1, 0), "right cell");
        assert!(!click(&mut panel, 3, 0), "plain text after the link");
        OPENED.with(|o| assert_eq!(o.borrow().len(), 2));
    }

    #[test]
    fn clicks_outside_the_panel_are_ignored() {
        let mut panel = link_panel("[a](https://a.test)");
        draw(&panel, Rect::new(10, 10, 20, 2));
        assert!(!click(&mut panel, 0, 0));
        OPENED.with(|o| assert!(o.borrow().is_empty()));
    }

    #[test]
    fn losing_focus_clears_the_highlight() {
        // The REVERSED highlight must not linger after the panel is unfocused:
        // `set_focus(false)` clears the focused link so render adds no highlight.
        let mut panel = link_panel("[a](https://a.test) [b](https://b.test)");
        press(&mut panel, KeyCode::Char('n')); // focus link 0
        assert_eq!(panel.focused_link_index, Some(0));

        panel.set_focus(false);
        assert_eq!(panel.focused_link_index, None, "focus loss must clear the focused link");

        let mut buf = Buffer::empty(Rect::new(0, 0, 80, 4));
        panel.render(Rect::new(0, 0, 80, 4), &mut buf);
        let a_cell = buf.cell((0, 0)).expect("cell at link a");
        assert!(
            !a_cell.modifier.contains(Modifier::REVERSED),
            "highlight should not persist on an unfocused panel"
        );
    }

    #[test]
    fn link_text_split_across_a_soft_break_is_still_tracked() {
        // A soft break inside the link text flushes the line mid-link: the
        // link keeps a part on each line.
        let panel = link_panel("[multi\nline link](https://wrapped.test)");
        panel.refresh_cache();
        let links = panel.links.borrow();
        assert_eq!(links.len(), 1, "wrapped link was dropped: {links:?}");
        assert_eq!(links[0].url, "https://wrapped.test");
        assert_eq!(links[0].parts, vec![(0, 0..1), (1, 0..1)]);
    }

    // ── Scrollbar ────────────────────────────────────────────────────────

    /// Whether the right-edge column of `buf` contains the scrollbar thumb.
    fn has_scrollbar(buf: &Buffer, area: Rect) -> bool {
        let x = area.right() - 1;
        (area.top()..area.bottom())
            .any(|y| buf.cell((x, y)).is_some_and(|c| c.symbol() == super::super::SCROLLBAR_THUMB))
    }

    #[test]
    fn scrollbar_appears_only_when_content_overflows() {
        // Content taller than the viewport draws a scrollbar thumb on the right
        // edge; content that fits does not.
        let many = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n\n");
        let mut panel = MarkdownPanel::new();
        panel.set_markdown(many);
        let area = Rect::new(0, 0, 20, 6);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        assert!(has_scrollbar(&buf, area), "overflowing content should show a scrollbar");

        let mut small = MarkdownPanel::new();
        small.set_markdown("just one line");
        let mut buf2 = Buffer::empty(area);
        small.render(area, &mut buf2);
        assert!(!has_scrollbar(&buf2, area), "content that fits should not show a scrollbar");
    }

    #[test]
    fn scroll_by_moves_the_viewport_and_clamps() {
        // `scroll_by` drives the viewport without requiring focus, so the preview
        // can be scrolled with `J`/`K` from another pane.
        let many = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n\n");
        let mut panel = MarkdownPanel::new();
        panel.set_markdown(many);
        let area = Rect::new(0, 0, 20, 6);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);

        assert!(!panel.focused, "scroll_by must work even while unfocused");
        assert!(panel.scroll_by(5));
        assert_eq!(panel.scroll_offset, 5);

        // Scrolling up clamps at the top and reports no movement past it.
        assert!(panel.scroll_by(-100));
        assert_eq!(panel.scroll_offset, 0);
        assert!(!panel.scroll_by(-1));

        // Scrolling down clamps at the last page (line_count - height).
        let max = panel.line_count().saturating_sub(area.height as usize) as u16;
        assert!(panel.scroll_by(10_000));
        assert_eq!(panel.scroll_offset, max);
        assert!(!panel.scroll_by(1));
    }

    #[test]
    fn search_highlights_matches_and_n_cycles_them_while_braces_cycle_links() {
        let mut panel =
            link_panel("alpha [beta](https://b.example) alpha [gamma](https://g.example)\n\nalpha");
        assert!(panel.set_search("alpha"));
        assert_eq!(panel.search_current(), Some(0));
        assert!(press(&mut panel, KeyCode::Char('n')));
        assert_eq!(panel.search_current(), Some(1));
        assert!(press(&mut panel, KeyCode::Char('N')));
        assert!(press(&mut panel, KeyCode::Char('N')));
        assert_eq!(panel.search_current(), Some(2));
        // `n` doesn't touch links during a search; `}` does.
        assert_eq!(panel.focused_link(), None);
        assert!(press(&mut panel, KeyCode::Char('}')));
        assert_eq!(panel.focused_link(), Some(0));

        let area = Rect::new(0, 0, 40, 6);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        let bgs: Vec<_> = (0..5).map(|x| buf[(x, 0)].style().bg).collect();
        assert_eq!(bgs, vec![Some(crate::theme::SEARCH_MATCH_BG); 5]);

        // Cleared: `n` cycles links again.
        assert!(panel.set_search(""));
        assert!(press(&mut panel, KeyCode::Char('n')));
        assert_eq!(panel.focused_link(), Some(1));
    }

    #[test]
    fn search_finds_the_row_word_wrapping_puts_a_match_on() {
        // 10 columns: by char count `needle` (col 12) would sit on row 1,
        // but word wrapping puts `bbbbbbb needle` on rows 1 and 2.
        let mut panel = link_panel(&format!("{}\n\naaa bbbbbbb needle", "x\n\n".repeat(30)));
        panel.last_area.set(Rect::new(0, 0, 10, 4));
        panel.set_search("needle");
        let area = Rect::new(0, 0, 10, 4);
        let mut buf = Buffer::empty(area);
        panel.render(area, &mut buf);
        let shown =
            (0..4).any(|y| (0..10).any(|x| buf[(x, y)].bg == crate::theme::SEARCH_CURRENT_BG));
        assert!(shown, "the current match is on screen");
    }

    #[test]
    fn search_scrolls_a_match_below_the_view_into_it() {
        let body: String = (0..40).map(|i| format!("line {i}\n\n")).collect();
        let mut panel = link_panel(&body);
        panel.last_area.set(Rect::new(0, 0, 40, 10));
        panel.set_search("line 30");
        let row = panel.row_of_line(panel.search.borrow().matches()[0].line);
        let top = panel.scroll_offset as usize;
        assert!(row >= top && row < top + 10, "match row {row} visible from {top}");
    }
}
