//! Inline comment threads for [`CodePreview`](super::CodePreview).
//!
//! An anchored comment renders as a bubble directly under the last line of the
//! code it points at. Bubbles are extra *display rows* interleaved with the
//! source lines, so everything that scrolls (offset, scrollbar, cursor) works
//! in display rows. [`RowLayout`] is that mapping, rebuilt whenever threads are
//! added, folded or unfolded, or the pane width changes (bodies wrap).
//!
//! Comment bodies are markdown: they render through the same parser as the
//! info panel ([`parse_markdown`]), then wrap here span by span, because the
//! layout must know each bubble's height before anything is drawn.

use std::collections::HashSet;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::markdown_panel::{QUOTE_PREFIX, is_block_prefix, parse_markdown};

/// One comment thread shown under its anchored code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineThread {
    /// Id of the thread's root comment; identifies the thread across reloads.
    pub root_id: String,
    /// First line of the anchored node (0-indexed).
    pub anchor_start: usize,
    /// Last line of the anchored node (0-indexed). The bubble goes below it.
    pub anchor_end: usize,
    /// Char column where the node starts on `anchor_start`.
    pub start_col: usize,
    /// Char column just past the node's end on `anchor_end`.
    pub end_col: usize,
    /// The root comment first, then its replies in order.
    pub entries: Vec<InlineComment>,
    /// The live agent that owns the thread, when one does.
    pub agent: Option<ThreadAgent>,
}

/// The agent side of a thread: who owns it and what the user is waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadAgent {
    /// Name shown in the status row (`claude`).
    pub name: String,
    /// What the newest reply is waiting on; `None` when nothing is pending.
    pub pending: Option<AgentPending>,
}

/// The state of the newest reply on an agent-owned thread. Times are kept as
/// timestamps so the elapsed seconds tick at render time without a relayout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentPending {
    /// Written; the agent's adapter has not picked it up yet.
    Sending {
        since: String,
    },
    /// Pushed into the agent; waiting for its answer.
    Answering {
        since: String,
    },
    /// The agent's session is not running; the reply waits for it.
    Offline,
    /// A pull-only agent reads replies on its next turn.
    NextTurn,
    /// Delivered, with no answer for too long.
    Overdue,
    Failed(String),
}

impl AgentPending {
    /// Whether the status row shows a spinner.
    pub fn spins(&self) -> bool {
        matches!(self, Self::Sending { .. } | Self::Answering { .. })
    }
}

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The spinner frame for now: wall-clock based, so every pending row spins
/// in step and nothing has to count ticks.
pub(crate) fn spinner_frame() -> &'static str {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    SPINNER_FRAMES[(ms / 100 % SPINNER_FRAMES.len() as u128) as usize]
}

fn elapsed(since: &str) -> String {
    match codemark_core::engine::agent::age_secs(since) {
        Some(s) if s >= 60 => format!(" {}m {}s", s / 60, s % 60),
        Some(s) if s >= 0 => format!(" {s}s"),
        _ => String::new(),
    }
}

/// A thread with no place in the code: a comment on the bookmark as a
/// whole, or one whose anchor no longer resolves. Listed beside the anchored
/// threads in the side-by-side layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LooseThread {
    /// Id of the thread's root comment.
    pub root_id: String,
    /// Why it has no place, shown in its header (`orphaned`, `suspended`);
    /// `None` for a whole-bookmark comment.
    pub tag: Option<&'static str>,
    /// The root comment first, then its replies in order.
    pub entries: Vec<InlineComment>,
    /// The live agent that owns the thread, when one does.
    pub agent: Option<ThreadAgent>,
}

/// One comment in a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineComment {
    /// The comment's id, so an action on it (edit) knows which row to update.
    pub id: String,
    pub author: String,
    /// Short, already-formatted timestamp (e.g. `2026-11-12 10:04`).
    pub when: String,
    pub body: String,
}

/// A row of the preview as displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayRow {
    /// A source line (0-indexed).
    Code(usize),
    /// Row `row` of thread `thread`'s bubble.
    Bubble { thread: usize, row: usize },
}

/// The text of one bubble row, styled at render time (the focused thread's
/// border is highlighted, so styling can't be baked into the layout). Body
/// rows carry only the markdown's own styling; the bubble's text style goes
/// under it when drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BubbleLine {
    Top {
        author: String,
        when: String,
    },
    Body(Line<'static>),
    /// A reply's header: who wrote it and when.
    ReplyHead {
        author: String,
        when: String,
    },
    /// A row of a reply's body, indented under its header.
    ReplyBody(Line<'static>),
    /// A folded thread's stand-in for its replies: `↳ N replies`.
    Replies(usize),
    /// What the thread is waiting on from its agent.
    Status {
        name: String,
        pending: AgentPending,
    },
    Bottom,
}

/// Display-row mapping for the current code, threads, folds and width.
#[derive(Debug, Clone, Default)]
pub(crate) struct RowLayout {
    pub rows: Vec<DisplayRow>,
    /// Display row of each source line.
    pub line_row: Vec<usize>,
    /// Bubble rows per thread (empty while folded).
    pub bubbles: Vec<Vec<BubbleLine>>,
    /// Display row of each thread's first bubble row; `None` while folded.
    pub bubble_start: Vec<Option<usize>>,
}

impl RowLayout {
    /// Display row of source line `line`, clamped to the last line.
    pub fn row_of(&self, line: usize) -> usize {
        match self.line_row.get(line) {
            Some(row) => *row,
            None => self.line_row.last().copied().unwrap_or(0),
        }
    }

    pub fn total_rows(&self) -> usize {
        self.rows.len()
    }

    /// First and last display row of thread `thread`'s bubble, if expanded.
    pub fn bubble_rows(&self, thread: usize) -> Option<(usize, usize)> {
        let start = (*self.bubble_start.get(thread)?)?;
        Some((start, start + self.bubbles[thread].len().saturating_sub(1)))
    }
}

/// Columns a bubble row spends on chrome around its text: a space after the
/// gutter, `│ ` on the left and ` │` on the right.
pub(crate) const BUBBLE_CHROME: usize = 5;

/// Columns a reply's body is indented under its `↳ author` header.
const REPLY_INDENT: usize = 2;

/// Build the display rows for `line_count` source lines.
///
/// `text_width` is the room for bubble text; `0` (before the first render)
/// disables wrapping so every body line is one row.
pub(crate) fn build_layout(
    line_count: usize,
    threads: &[InlineThread],
    folded: &HashSet<String>,
    text_width: usize,
) -> RowLayout {
    let bubbles: Vec<Vec<BubbleLine>> = threads
        .iter()
        .map(|t| {
            if folded.contains(&t.root_id) {
                Vec::new()
            } else {
                bubble_lines(&t.entries, None, t.agent.as_ref(), text_width)
            }
        })
        .collect();

    // Threads below each line, in the order given.
    let mut below: Vec<Vec<usize>> = vec![Vec::new(); line_count];
    for (i, t) in threads.iter().enumerate() {
        if line_count > 0 {
            below[t.anchor_end.min(line_count - 1)].push(i);
        }
    }

    let mut rows = Vec::with_capacity(line_count);
    let mut line_row = Vec::with_capacity(line_count);
    let mut bubble_start = vec![None; threads.len()];
    for (line, threads_here) in below.iter().enumerate() {
        line_row.push(rows.len());
        rows.push(DisplayRow::Code(line));
        for &thread in threads_here {
            if !bubbles[thread].is_empty() {
                bubble_start[thread] = Some(rows.len());
            }
            rows.extend((0..bubbles[thread].len()).map(|row| DisplayRow::Bubble { thread, row }));
        }
    }
    RowLayout { rows, line_row, bubbles, bubble_start }
}

/// The rows of a bubble holding `entries`, bodies wrapped to `width`. A
/// `tag` is shown before the root's time; an `agent` with a reply pending
/// adds its status row.
pub(crate) fn bubble_lines(
    entries: &[InlineComment],
    tag: Option<&str>,
    agent: Option<&ThreadAgent>,
    width: usize,
) -> Vec<BubbleLine> {
    let mut lines = Vec::new();
    let Some((root, replies)) = entries.split_first() else {
        return lines;
    };
    let when = match tag {
        Some(tag) => format!("{tag} · {}", root.when),
        None => root.when.clone(),
    };
    lines.push(BubbleLine::Top { author: root.author.clone(), when });
    lines.extend(body_rows(&root.body, width).map(BubbleLine::Body));
    for reply in replies {
        lines
            .push(BubbleLine::ReplyHead { author: reply.author.clone(), when: reply.when.clone() });
        let room = width.saturating_sub(REPLY_INDENT);
        lines.extend(body_rows(&reply.body, room).map(BubbleLine::ReplyBody));
    }
    if let Some(ThreadAgent { name, pending: Some(pending) }) = agent {
        lines.push(BubbleLine::Status { name: name.clone(), pending: pending.clone() });
    }
    lines.push(BubbleLine::Bottom);
    lines
}

/// A folded thread beside the code: the root comment in full, its replies
/// collapsed to a `↳ N replies` row. A thread without replies has nothing to
/// fold and is shown whole.
pub(crate) fn folded_bubble_lines(
    entries: &[InlineComment],
    tag: Option<&str>,
    agent: Option<&ThreadAgent>,
    width: usize,
) -> Vec<BubbleLine> {
    let mut lines = bubble_lines(entries.get(..1).unwrap_or_default(), tag, agent, width);
    let replies = entries.len().saturating_sub(1);
    if replies > 0 {
        // Under the root, above any agent status row.
        let at = lines
            .iter()
            .position(|l| matches!(l, BubbleLine::Status { .. } | BubbleLine::Bottom))
            .unwrap_or(lines.len());
        lines.insert(at, BubbleLine::Replies(replies));
    }
    lines
}

/// Rows of the side-by-side comment list at which each bubble starts.
///
/// Bubble `i` wants to start at row `desired[i]` (its anchor's code row) and
/// is `heights[i]` rows tall. Bubbles keep their order and never overlap, so
/// one that would run into the bubble above is pushed down below it.
pub(crate) fn stack_rail(desired: &[usize], heights: &[usize]) -> Vec<usize> {
    let mut next_free = 0;
    desired
        .iter()
        .zip(heights)
        .map(|(&want, &height)| {
            let at = want.max(next_free);
            next_free = at + height;
            at
        })
        .collect()
}

/// The rows of a comment `body`: its markdown rendered, then wrapped to
/// `width` display columns.
///
/// A bubble can't open links, so each link's destination follows its text
/// (`docs (https://…)`) unless the text already is the destination.
fn body_rows(body: &str, width: usize) -> impl Iterator<Item = Line<'static>> {
    let (mut lines, links) = parse_markdown(body);
    // Last link first, so inserting a span leaves earlier ranges valid.
    for link in links.iter().rev() {
        let text: String = link
            .parts
            .iter()
            .filter_map(|(line, range)| lines.get(*line)?.spans.get(range.clone()))
            .flatten()
            .map(|s| s.content.as_ref())
            .collect();
        if text == link.url || link.url.is_empty() {
            continue;
        }
        // After the link's last line of text.
        let Some((line, range)) = link.parts.last() else { continue };
        let Some(line) = lines.get_mut(*line) else { continue };
        let dim = Style::default().fg(crate::theme::palette().dim);
        line.spans.insert(range.end, Span::styled(format!(" ({})", link.url), dim));
    }
    lines.into_iter().flat_map(move |line| wrap_line(&line, width))
}

/// One character of styled text.
type Cell = (char, Style);

/// Display width of `cells`.
fn cells_width(cells: &[Cell]) -> usize {
    cells.iter().map(|(c, _)| c.width().unwrap_or(0)).sum()
}

/// `cells` regrouped into spans, one per run of a single style.
fn cells_to_spans(cells: &[Cell]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style = None;
    for &(c, style) in cells {
        if run_style.is_some_and(|s| s != style) {
            spans.push(Span::styled(std::mem::take(&mut run), run_style.unwrap_or_default()));
        }
        run_style = Some(style);
        run.push(c);
    }
    if let Some(style) = run_style {
        spans.push(Span::styled(run, style));
    }
    spans
}

/// Word-wrap a styled `line` to `width` display columns; `0` means no
/// wrapping. A list item's marker, a quote's bar and leading indentation
/// form a prefix that continuation rows hang under (a quote keeps its bar
/// on every row), unless it leaves no room for text.
pub(crate) fn wrap_line(line: &Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 || line.width() <= width {
        return vec![line.clone()];
    }
    let lead = line.spans.iter().take_while(|s| is_block_prefix(&s.content)).count();
    let mut cells: Vec<Cell> = line.spans[lead..]
        .iter()
        .flat_map(|s| s.content.chars().map(move |c| (c, s.style)))
        .collect();
    let indent = cells.iter().take_while(|(c, _)| *c == ' ').count();
    let mut first: Vec<Span<'static>> = line.spans[..lead].to_vec();
    first.extend(cells_to_spans(&cells[..indent]));
    let mut hang: Vec<Span<'static>> =
        line.spans[..lead]
            .iter()
            .map(|s| {
                if s.content == QUOTE_PREFIX { s.clone() } else { Span::raw(" ".repeat(s.width())) }
            })
            .collect();
    if indent > 0 {
        hang.push(Span::raw(" ".repeat(indent)));
    }
    let prefix_width = first.iter().map(Span::width).sum::<usize>();
    // The widest character must fit beside the prefix, or its row would
    // overflow the box.
    let widest = cells[indent..].iter().map(|(c, _)| c.width().unwrap_or(0)).max().unwrap_or(0);
    if prefix_width + widest.max(1) > width {
        // No room beside the prefix: wrap it along with the text.
        cells =
            line.spans.iter().flat_map(|s| s.content.chars().map(move |c| (c, s.style))).collect();
        return wrap_cells(&cells, width)
            .iter()
            .map(|row| Line::from(cells_to_spans(row)))
            .collect();
    }
    let rows = wrap_cells(&cells[indent..], width - prefix_width);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let mut spans = if i == 0 { first.clone() } else { hang.clone() };
            spans.extend(cells_to_spans(row));
            Line::from(spans)
        })
        .collect()
}

/// Word-wrap plain `text` to `width` display columns; see [`wrap_cells`].
#[cfg(test)]
pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let cells: Vec<Cell> = text.chars().map(|c| (c, Style::default())).collect();
    wrap_cells(&cells, width).iter().map(|row| row.iter().map(|(c, _)| c).collect()).collect()
}

/// Word-wrap `cells` to `width` display columns; `0` means no wrapping.
/// Words longer than a line are split. Every row takes at least one
/// character, so a character wider than `width` (`界` at width 1) gets a row
/// of its own instead of stalling the wrap.
fn wrap_cells(cells: &[Cell], width: usize) -> Vec<Vec<Cell>> {
    if width == 0 || cells_width(cells) <= width {
        return vec![cells.to_vec()];
    }
    let mut out = Vec::new();
    let mut line: Vec<Cell> = Vec::new();
    // Each word with the style of the space before it, which joins it to
    // the word before on the same row.
    let mut words: Vec<(&[Cell], Style)> = Vec::new();
    let mut start = 0;
    let mut space = Style::default();
    for (i, &(c, style)) in cells.iter().enumerate() {
        if c == ' ' {
            words.push((&cells[start..i], space));
            space = style;
            start = i + 1;
        }
    }
    words.push((&cells[start..], space));
    for (word, space) in words {
        let word_width = cells_width(word);
        if line.is_empty() && word_width <= width {
            line.extend_from_slice(word);
            continue;
        }
        if !line.is_empty() && cells_width(&line) + 1 + word_width <= width {
            line.push((' ', space));
            line.extend_from_slice(word);
            continue;
        }
        if !line.is_empty() {
            out.push(std::mem::take(&mut line));
        }
        if word_width <= width {
            line.extend_from_slice(word);
            continue;
        }
        // A word wider than a line: split it, one character at least per row.
        for &cell in word {
            if !line.is_empty() && cells_width(&line) + cell.0.width().unwrap_or(0) > width {
                out.push(std::mem::take(&mut line));
            }
            line.push(cell);
        }
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

/// Colours for one bubble row.
pub(crate) struct BubbleStyle {
    pub border: Color,
    pub text: Color,
    pub dim: Color,
    pub accent: Color,
    pub warning: Color,
    pub error: Color,
}

/// Render one bubble row as part of a closed box that starts one column
/// after the gutter (`indent`) and ends at `width`, the room left of the
/// scrollbar. `focused` adds key hints to the bottom border.
pub(crate) fn render_bubble_line(
    line: &BubbleLine,
    indent: usize,
    width: usize,
    focused: bool,
    style: &BubbleStyle,
) -> Line<'static> {
    let border = Style::default().fg(style.border);
    // Italic sets comment text apart from the code around the bubble.
    let text_style = Style::default().fg(style.text).add_modifier(Modifier::ITALIC);
    // Box width from its left corner to its right corner.
    let box_width = width.saturating_sub(indent + 1).max(6);
    let inner = box_width - 4;
    let mut spans = vec![Span::raw(" ".repeat(indent + 1))];
    let pad = |used: usize| Span::raw(" ".repeat(inner.saturating_sub(used)));
    match line {
        BubbleLine::Top { author, when } => {
            // Inside the corners, keep one rule character and a space on
            // each side of the label.
            let (author, when) = fit_header(author, when, (box_width - 3).saturating_sub(2));
            let when = when.map(|w| format!(" · {w}")).unwrap_or_default();
            let label = if author.is_empty() { String::new() } else { format!(" {author}{when} ") };
            spans.push(Span::styled("┌", border));
            if !label.is_empty() {
                spans.push(Span::styled(
                    format!(" {author}"),
                    Style::default().fg(style.accent).add_modifier(Modifier::BOLD),
                ));
                spans.push(Span::styled(format!("{when} "), Style::default().fg(style.dim)));
            }
            spans.push(Span::styled(
                "─".repeat((box_width - 2).saturating_sub(label.width())),
                border,
            ));
            spans.push(Span::styled("┐", border));
        }
        BubbleLine::Body(text) => {
            spans.push(Span::styled("│ ", border));
            spans.extend(styled_body(text, text_style));
            spans.push(pad(text.width()));
            spans.push(Span::styled(" │", border));
        }
        BubbleLine::ReplyHead { author, when } => {
            let (author, when) = fit_header(author, when, inner.saturating_sub(2));
            let when = when.map(|w| format!(" · {w}")).unwrap_or_default();
            spans.push(Span::styled("│ ", border));
            spans.push(Span::styled("↳ ", Style::default().fg(style.dim)));
            spans.push(Span::styled(author.clone(), Style::default().fg(style.accent)));
            spans.push(Span::styled(when.clone(), Style::default().fg(style.dim)));
            spans.push(pad(2 + author.width() + when.width()));
            spans.push(Span::styled(" │", border));
        }
        BubbleLine::ReplyBody(text) => {
            spans.push(Span::styled("│ ", border));
            spans.push(Span::raw(" ".repeat(REPLY_INDENT)));
            spans.extend(styled_body(text, text_style));
            spans.push(pad(REPLY_INDENT + text.width()));
            spans.push(Span::styled(" │", border));
        }
        BubbleLine::Replies(count) => {
            let label = if *count == 1 {
                "↳ 1 reply".to_string()
            } else {
                format!("↳ {count} replies")
            };
            let label = truncate(&label, inner);
            spans.push(Span::styled("│ ", border));
            spans.push(Span::styled(label.clone(), Style::default().fg(style.dim)));
            spans.push(pad(label.width()));
            spans.push(Span::styled(" │", border));
        }
        BubbleLine::Status { name, pending } => {
            let (icon, text, color) = match pending {
                AgentPending::Sending { since } => {
                    (spinner_frame(), format!("sending to {name}…{}", elapsed(since)), style.dim)
                }
                AgentPending::Answering { since } => (
                    spinner_frame(),
                    format!("{name} is answering…{}", elapsed(since)),
                    style.accent,
                ),
                AgentPending::Offline => {
                    ("○", format!("{name} is offline: delivers when it reconnects"), style.dim)
                }
                AgentPending::NextTurn => {
                    ("○", format!("waiting for {name}'s next turn"), style.dim)
                }
                AgentPending::Overdue => ("▲", format!("no answer from {name} yet"), style.warning),
                AgentPending::Failed(e) => ("✕", format!("delivery failed: {e}"), style.error),
            };
            let text = truncate(&text, inner.saturating_sub(4));
            spans.push(Span::styled("│ ", border));
            spans.push(Span::raw(" ".repeat(REPLY_INDENT)));
            spans.push(Span::styled(icon, Style::default().fg(color)));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(text.clone(), Style::default().fg(color)));
            spans.push(pad(REPLY_INDENT + 2 + text.width()));
            spans.push(Span::styled(" │", border));
        }
        BubbleLine::Bottom => {
            // The key hint, shortened or left out when the box is too narrow.
            let room = box_width.saturating_sub(3);
            let hint = [" r reply · z fold · n next ", " r · z · n "]
                .into_iter()
                .find(|h| focused && h.width() <= room)
                .unwrap_or("");
            spans.push(Span::styled("└", border));
            spans.push(Span::styled(
                "─".repeat((box_width - 2).saturating_sub(hint.width())),
                border,
            ));
            spans.push(Span::styled(hint, Style::default().fg(style.dim)));
            spans.push(Span::styled("┘", border));
        }
    }
    Line::from(spans)
}

/// A body row's spans over the bubble's `base` text style, so plain text
/// takes the bubble's look and markdown only adds to it.
fn styled_body<'a>(
    text: &'a Line<'static>,
    base: Style,
) -> impl Iterator<Item = Span<'static>> + 'a {
    text.spans.iter().map(move |s| Span::styled(s.content.clone(), base.patch(s.style)))
}

/// Fit an `author · when` header into `room` columns: shorten the author
/// with `…` first, then drop the time, then shorten the author alone.
/// Returns the author to show (empty when nothing fits) and the time, if kept.
fn fit_header<'a>(author: &str, when: &'a str, room: usize) -> (String, Option<&'a str>) {
    let with_time = room.saturating_sub(" · ".width() + when.width());
    if author.width() <= with_time {
        return (author.to_string(), Some(when));
    }
    if with_time >= 2 {
        return (truncate(author, with_time), Some(when));
    }
    (truncate(author, room), None)
}

/// `text` cut to `room` columns, ending in `…` when shortened.
fn truncate(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_string();
    }
    if room == 0 {
        return String::new();
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + c.to_string().width() + 1 > room {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, start: usize, end: usize, bodies: &[&str]) -> InlineThread {
        InlineThread {
            root_id: id.into(),
            anchor_start: start,
            anchor_end: end,
            start_col: 0,
            end_col: 1,
            entries: bodies
                .iter()
                .map(|b| InlineComment {
                    id: String::new(),
                    author: "a".into(),
                    when: "t".into(),
                    body: b.to_string(),
                })
                .collect(),
            agent: None,
        }
    }

    #[test]
    fn bubbles_follow_their_anchor_line() {
        let threads = vec![thread("t1", 1, 2, &["hello", "reply"])];
        let layout = build_layout(5, &threads, &HashSet::new(), 40);
        // Code 0,1,2 then 5 bubble rows (top, body, reply head, reply body,
        // bottom), then code 3,4.
        assert_eq!(layout.total_rows(), 10);
        assert_eq!(layout.row_of(2), 2);
        assert_eq!(layout.row_of(3), 8);
        assert_eq!(layout.rows[3], DisplayRow::Bubble { thread: 0, row: 0 });
        assert_eq!(layout.bubbles[0].len(), 5);
    }

    #[test]
    fn rail_bubbles_sit_at_their_anchor_unless_pushed_down() {
        // Room for both: each starts at its anchor.
        assert_eq!(stack_rail(&[2, 10], &[3, 3]), vec![2, 10]);
        // The second would overlap the first, so it starts right below it.
        assert_eq!(stack_rail(&[2, 3, 4], &[3, 2, 2]), vec![2, 5, 7]);
        assert_eq!(stack_rail(&[], &[]), Vec::<usize>::new());
    }

    #[test]
    fn tags_lead_the_header_and_folds_keep_only_the_frame() {
        let entries = vec![
            InlineComment {
                id: "1".into(),
                author: "a".into(),
                when: "today".into(),
                body: "one".into(),
            },
            InlineComment {
                id: "2".into(),
                author: "b".into(),
                when: "now".into(),
                body: "two".into(),
            },
        ];
        let lines = bubble_lines(&entries, Some("orphaned"), None, 40);
        assert_eq!(
            lines[0],
            BubbleLine::Top { author: "a".into(), when: "orphaned · today".into() }
        );
        assert_eq!(
            folded_bubble_lines(&entries, None, None, 40),
            vec![
                BubbleLine::Top { author: "a".into(), when: "today".into() },
                BubbleLine::Body(Line::from("one")),
                BubbleLine::Replies(1),
                BubbleLine::Bottom,
            ],
            "the root stays, its reply collapses"
        );
        assert_eq!(
            folded_bubble_lines(&entries[..1], None, None, 40),
            bubble_lines(&entries[..1], None, None, 40),
            "nothing to fold without replies"
        );
    }

    #[test]
    fn folded_threads_take_no_rows() {
        let threads = vec![thread("t1", 0, 0, &["hello"])];
        let folded: HashSet<String> = ["t1".to_string()].into();
        let layout = build_layout(3, &threads, &folded, 40);
        assert_eq!(layout.total_rows(), 3);
        assert_eq!(layout.row_of(2), 2);
    }

    #[test]
    fn narrower_panes_wrap_into_more_rows() {
        let threads = vec![thread("t1", 0, 0, &["one two three four five six"])];
        let wide = build_layout(1, &threads, &HashSet::new(), 80);
        let narrow = build_layout(1, &threads, &HashSet::new(), 10);
        assert!(narrow.total_rows() > wide.total_rows());
    }

    #[test]
    fn anchors_past_the_end_clamp_to_the_last_line() {
        let threads = vec![thread("t1", 9, 9, &["x"])];
        let layout = build_layout(2, &threads, &HashSet::new(), 40);
        assert_eq!(layout.rows[2], DisplayRow::Bubble { thread: 0, row: 0 });
    }

    #[test]
    fn wrap_breaks_on_words_and_splits_long_words() {
        assert_eq!(wrap("aa bb cc", 5), vec!["aa bb", "cc"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap("short", 0), vec!["short"]);
        assert_eq!(wrap("", 10), vec![""]);
        // Wide characters in a column narrower than they are still advance.
        assert_eq!(wrap("界界 a", 1), vec!["界", "界", "a"]);
        assert_eq!(wrap("a界b", 2), vec!["a", "界", "b"]);
    }

    #[test]
    fn long_authors_are_shortened_to_keep_the_box_closed() {
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let text = |line: &BubbleLine| -> String {
            render_bubble_line(line, 4, 40, false, &style)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        let author = "Daniel Cardona Rojas the Very Long".to_string();
        let when = "today 00:26".to_string();
        let top = text(&BubbleLine::Top { author: author.clone(), when: when.clone() });
        let head = text(&BubbleLine::ReplyHead { author, when });
        assert_eq!(top.width(), 40, "{top}");
        assert!(top.ends_with("─┐") && top.contains('…') && top.contains("today 00:26"), "{top}");
        assert_eq!(head.width(), 40, "{head}");
        assert!(
            head.ends_with(" │") && head.contains('…') && head.contains("today 00:26"),
            "{head}"
        );
    }

    #[test]
    fn comment_text_is_italic_and_the_chrome_is_not() {
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let italic = |line: &BubbleLine, needle: &str| -> bool {
            render_bubble_line(line, 4, 40, false, &style)
                .spans
                .iter()
                .find(|s| s.content.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not rendered"))
                .style
                .add_modifier
                .contains(Modifier::ITALIC)
        };
        assert!(italic(&BubbleLine::Body(Line::from("root text")), "root text"));
        assert!(italic(&BubbleLine::ReplyBody(Line::from("reply text")), "reply text"));
        let top = BubbleLine::Top { author: "claude".into(), when: "today 10:00".into() };
        assert!(!italic(&top, "claude"), "the author stays upright");
        assert!(!italic(&BubbleLine::Body(Line::from("x")), "│"), "borders stay upright");
    }

    #[test]
    fn every_row_fits_even_very_narrow_boxes() {
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let thread = InlineThread {
            root_id: "t".into(),
            anchor_start: 0,
            anchor_end: 0,
            start_col: 0,
            end_col: 1,
            entries: vec![
                InlineComment {
                    id: String::new(),
                    author: "Daniel Cardona Rojas".into(),
                    when: "yesterday 23:39".into(),
                    body: "a body long enough to wrap".into(),
                },
                InlineComment {
                    id: String::new(),
                    author: "claude".into(),
                    when: "today 09:05".into(),
                    body: "ok".into(),
                },
            ],
            agent: None,
        };
        for width in [14, 18, 24, 30] {
            // Same arithmetic as the preview: indent 4, then the box.
            let text_width = width - 4 - BUBBLE_CHROME;
            let layout =
                build_layout(1, std::slice::from_ref(&thread), &HashSet::new(), text_width);
            for line in &layout.bubbles[0] {
                let row: String = render_bubble_line(line, 4, width, true, &style)
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect();
                assert_eq!(row.width(), width, "width {width}: {row:?}");
            }
        }
    }

    fn row_text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn body_text(entries: &[InlineComment], width: usize) -> Vec<String> {
        bubble_lines(entries, None, None, width)
            .iter()
            .filter_map(|l| match l {
                BubbleLine::Body(line) | BubbleLine::ReplyBody(line) => Some(row_text(line)),
                _ => None,
            })
            .collect()
    }

    fn comment(body: &str) -> InlineComment {
        InlineComment { id: String::new(), author: "a".into(), when: "t".into(), body: body.into() }
    }

    #[test]
    fn bodies_render_markdown_without_its_syntax() {
        let entries = [comment("Use **`parse`** here.\n\n- one\n- two")];
        assert_eq!(body_text(&entries, 40), vec!["Use parse here.", "", "• one", "• two"]);
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Blue,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let lines = bubble_lines(&entries, None, None, 40);
        let row = render_bubble_line(&lines[1], 4, 40, false, &style);
        let code = row.spans.iter().find(|s| s.content == "parse").unwrap().style;
        assert!(code.add_modifier.contains(Modifier::BOLD), "{code:?}");
        let plain = row.spans.iter().find(|s| s.content.contains("Use")).unwrap().style;
        assert_eq!(plain.fg, Some(Color::Blue), "plain text keeps the bubble colour");
        assert!(plain.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn wrapped_list_items_and_quotes_hang_under_their_text() {
        assert_eq!(
            body_text(&[comment("- alpha beta gamma")], 10),
            vec!["• alpha", "  beta", "  gamma"]
        );
        assert_eq!(
            body_text(&[comment("> alpha beta gamma")], 10),
            vec!["┃ alpha", "┃ beta", "┃ gamma"]
        );
        assert_eq!(
            body_text(&[comment("```\n    let value = compute();\n```")], 16),
            vec!["    let value =", "    compute();"]
        );
    }

    #[test]
    fn links_show_their_destination() {
        assert_eq!(
            body_text(&[comment("see [docs](https://x.dev) and <https://y.dev>")], 60),
            vec!["see docs (https://x.dev) and https://y.dev"]
        );
    }

    #[test]
    fn wide_characters_that_cannot_fit_beside_a_prefix_drop_the_hang() {
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let entries = [comment("> 界界")];
        for line in bubble_lines(&entries, None, None, 3) {
            let row = row_text(&render_bubble_line(&line, 4, 12, false, &style));
            assert_eq!(row.width(), 12, "{row:?}");
        }
    }

    #[test]
    fn wrapping_keeps_each_words_style() {
        let line = Line::from(vec![
            Span::raw("plain "),
            Span::styled("bold words", Style::default().add_modifier(Modifier::BOLD)),
        ]);
        let rows = wrap_line(&line, 10);
        assert_eq!(rows.iter().map(row_text).collect::<Vec<_>>(), vec!["plain bold", "words"]);
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(rows[0].spans[0].style, Style::default());
    }

    #[test]
    fn markdown_rows_fit_even_very_narrow_boxes() {
        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        let body = "# Heading\n\n1. a **bold** item that wraps\n   - nested `code` item\n\n> quoted text that wraps\n\n```\n        deeply_indented_code();\n```";
        let entries = [comment(body), comment(body)];
        for width in [12, 14, 18, 24, 30] {
            let text_width = width - 4 - BUBBLE_CHROME;
            for line in bubble_lines(&entries, None, None, text_width) {
                let row = row_text(&render_bubble_line(&line, 4, width, true, &style));
                assert_eq!(row.width(), width, "width {width}: {row:?}");
            }
        }
    }

    #[test]
    fn headers_shorten_the_author_then_drop_the_time() {
        assert_eq!(fit_header("claude", "today", 20), ("claude".into(), Some("today")));
        assert_eq!(fit_header("Daniel Cardona", "today", 14), ("Danie…".into(), Some("today")));
        assert_eq!(
            fit_header("Daniel Cardona", "yesterday 23:39", 10),
            ("Daniel Ca…".into(), None)
        );
    }

    #[test]
    fn a_pending_agent_reply_adds_a_status_row_above_the_bottom() {
        let mut thread = InlineThread {
            root_id: "r".into(),
            anchor_start: 0,
            anchor_end: 0,
            start_col: 0,
            end_col: 1,
            entries: vec![InlineComment {
                id: "r".into(),
                author: "claude".into(),
                when: "t".into(),
                body: "hi".into(),
            }],
            agent: Some(ThreadAgent {
                name: "claude".into(),
                pending: Some(AgentPending::Answering { since: "2026-01-01T00:00:00Z".into() }),
            }),
        };
        let lines = bubble_lines(&thread.entries, None, thread.agent.as_ref(), 40);
        assert!(matches!(lines[lines.len() - 2], BubbleLine::Status { .. }));
        assert_eq!(lines.last(), Some(&BubbleLine::Bottom));

        let style = BubbleStyle {
            border: Color::Reset,
            text: Color::Reset,
            dim: Color::Reset,
            accent: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
        };
        for width in [12, 30, 60] {
            let row: String = render_bubble_line(&lines[lines.len() - 2], 4, width, false, &style)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert!(row.trim_end().ends_with('│'), "box stays closed at {width}: {row:?}");
            if width == 60 {
                assert!(row.contains("claude is answering…"), "{row}");
            }
        }

        // Folded beside the code: root, `↳ N replies`, then the status row.
        let mut entries = thread.entries.clone();
        entries.push(InlineComment { id: "x".into(), ..thread.entries[0].clone() });
        let folded = folded_bubble_lines(&entries, None, thread.agent.as_ref(), 40);
        let n = folded.len();
        assert_eq!(folded[n - 3], BubbleLine::Replies(1));
        assert!(matches!(folded[n - 2], BubbleLine::Status { .. }));
        assert_eq!(folded[n - 1], BubbleLine::Bottom);

        // Nothing pending: no status row.
        thread.agent.as_mut().unwrap().pending = None;
        assert!(
            !bubble_lines(&thread.entries, None, thread.agent.as_ref(), 40)
                .iter()
                .any(|l| matches!(l, BubbleLine::Status { .. }))
        );
    }
}
