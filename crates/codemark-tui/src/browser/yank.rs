//! The `y` yank menu: a small popup listing what can be copied in the current
//! context — a bookmark's ID, location, notes or query; a collection's name;
//! a markdown panel's links and text; the code under the cursor. Navigated
//! like a list (`j`/`k`, `Enter`, `Esc`): no per-entry shortcuts to memorize.
//!
//! In the code preview, `y` with an active `v` selection copies the selection
//! straight away (vim's visual-mode yank) instead of opening the menu.

use codemark_core::engine::bookmark::{Bookmark, Collection};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Widget};
use unicode_width::UnicodeWidthStr;

use super::{BrowserLayout, ContentTab, FocusArea};
use crate::component::MarkdownPanel;

/// One copyable value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YankEntry {
    pub label: &'static str,
    pub value: String,
}

impl YankEntry {
    fn new(label: &'static str, value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self { label, value })
    }
}

/// The open menu.
#[derive(Debug, Clone)]
pub struct YankMenu {
    title: String,
    entries: Vec<YankEntry>,
    selected: usize,
}

/// What a key press in the menu did.
#[derive(Debug, PartialEq, Eq)]
pub enum YankOutcome {
    Continue,
    Cancel,
    Copy(YankEntry),
}

impl YankMenu {
    /// `None` when there is nothing to copy.
    pub fn new(title: impl Into<String>, entries: Vec<YankEntry>) -> Option<Self> {
        (!entries.is_empty()).then(|| Self { title: title.into(), entries, selected: 0 })
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> YankOutcome {
        let last = self.entries.len() - 1;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => YankOutcome::Cancel,
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = if self.selected == last { 0 } else { self.selected + 1 };
                YankOutcome::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = if self.selected == 0 { last } else { self.selected - 1 };
                YankOutcome::Continue
            }
            KeyCode::Enter => YankOutcome::Copy(self.entries[self.selected].clone()),
            _ => YankOutcome::Continue,
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        let palette = crate::theme::palette();
        let label_width = self.entries.iter().map(|e| e.label.width()).max().unwrap_or(0);
        let width = (area.width.saturating_mul(4) / 5).clamp(30.min(area.width), 72);
        let height = (self.entries.len() as u16 + 3).min(area.height);
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        crate::selection::clear_popup(popup, buf);
        let block = Block::bordered()
            .border_type(crate::browser::tabs::popup_border_type())
            .title(format!(" {} ", self.title))
            .title_style(Style::default().bold())
            .border_style(Style::default().fg(palette.accent));
        let inner = block.inner(popup);
        block.render(popup, buf);
        if inner.height == 0 {
            return;
        }

        // Rows for entries (the last row holds the hint), scrolled so the
        // selected entry stays visible when the area is short.
        let rows = inner.height as usize - 1;
        let offset = (self.selected + 1).saturating_sub(rows);
        for (row, (i, entry)) in self.entries.iter().enumerate().skip(offset).take(rows).enumerate()
        {
            let selected = i == self.selected;
            let mut line = Line::from(vec![
                Span::raw(format!(" {:label_width$}  ", entry.label)),
                Span::styled(preview(&entry.value), Style::default().fg(palette.dim)),
            ]);
            if selected {
                line = line.reversed();
            }
            buf.set_line(inner.x, inner.y + row as u16, &line, inner.width);
        }
        let hint = Line::from(Span::styled(
            " j/k select · Enter copy · Esc cancel",
            Style::default().fg(palette.dim),
        ));
        buf.set_line(inner.x, inner.bottom() - 1, &hint, inner.width);
    }
}

/// A one-line preview of a value: its first line, with an ellipsis when
/// more follows (the popup clips anything too wide).
fn preview(value: &str) -> String {
    let mut lines = value.lines();
    let first = lines.next().unwrap_or("").trim();
    if lines.next().is_some() { format!("{first} …") } else { first.to_string() }
}

/// Where a bookmark currently resolves: its (possibly moved) file and its
/// 0-indexed, inclusive line range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub path: String,
    pub lines: (usize, usize),
}

impl Location {
    /// The previewed step's location, only when it actually resolved: a
    /// failed lookup keeps stale line numbers that must not be copied.
    fn of_step(step: &crate::browser::StepData) -> Option<Self> {
        step.resolved.then(|| Self {
            path: step
                .resolution
                .as_ref()
                .and_then(|r| r.file_path.clone())
                .unwrap_or_else(|| step.bookmark.file_path.clone()),
            lines: (step.line_number, step.line_end.unwrap_or(step.line_number)),
        })
    }
}

/// Entries for a bookmark. `location` is where it currently resolves, when
/// known (from the preview), for `path:line`. The query is offered only where
/// it isn't already on screen to select (`include_query`: the list row, not
/// the preview, which has a Query tab).
pub fn bookmark_entries(
    bookmark: &Bookmark,
    location: Option<&Location>,
    include_query: bool,
) -> Vec<YankEntry> {
    let path = location.map_or(bookmark.file_path.as_str(), |l| l.path.as_str());
    let location = match location.map(|l| l.lines) {
        Some((start, end)) if end > start => format!("{path}:{}-{}", start + 1, end + 1),
        Some((start, _)) => format!("{path}:{}", start + 1),
        None => path.to_string(),
    };
    let notes = bookmark
        .annotations
        .iter()
        .filter_map(|a| a.notes.as_deref().map(str::trim))
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    [
        YankEntry::new("Location", location),
        YankEntry::new("File path", path),
        YankEntry::new("Notes", notes),
        include_query.then(|| YankEntry::new("Query", bookmark.query.clone())).flatten(),
        YankEntry::new("Tags", bookmark.tags.join(", ")),
        YankEntry::new("Bookmark ID", bookmark.id.clone()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for a collection.
pub fn collection_entries(collection: &Collection) -> Vec<YankEntry> {
    [
        YankEntry::new("Collection name", collection.name.clone()),
        YankEntry::new("Description", collection.description.clone().unwrap_or_default()),
        YankEntry::new("Collection ID", collection.id.clone()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for a markdown panel: the focused link first, then all links, the
/// text as shown, and the raw markdown.
pub fn markdown_entries(md: &MarkdownPanel) -> Vec<YankEntry> {
    let urls = md.link_urls();
    let all_links = urls.join("\n");
    [
        md.focused_link_url().and_then(|url| YankEntry::new("Link URL", url)),
        YankEntry::new("All link URLs", all_links),
        YankEntry::new("Text as shown", md.rendered_text()),
        YankEntry::new("Markdown source", md.markdown()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for the code preview. `cursor` is the cursor line and
/// `bookmark_lines` the bookmarked range (0-indexed, inclusive). A `v`
/// selection never reaches the menu: `y` copies it directly.
pub fn code_entries(
    code: &str,
    cursor: Option<usize>,
    bookmark_lines: Option<(usize, usize)>,
) -> Vec<YankEntry> {
    let line = cursor.and_then(|l| code.lines().nth(l)).map(str::trim).unwrap_or_default();
    let block = bookmark_lines.map(|(start, end)| dedent(code, start, end)).unwrap_or_default();
    [YankEntry::new("Current line", line), YankEntry::new("Bookmarked code", block)]
        .into_iter()
        .flatten()
        .collect()
}

/// The text of a `v` selection (ordered, 0-indexed, both ends included,
/// columns in chars).
fn visual_text(code: &str, (start, end): ((usize, usize), (usize, usize))) -> Option<String> {
    let (from, to) = super::comment_draft::selection_span(code, start, end)?;
    Some(code[from..to].to_string())
}

/// Leading ASCII spaces and tabs, in bytes (always a char boundary). Other
/// whitespace, like a non-breaking space, counts as content.
fn ascii_indent(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

/// Lines `start..=end` of `code` with their common indentation removed.
fn dedent(code: &str, start: usize, end: usize) -> String {
    let lines: Vec<&str> =
        code.lines().skip(start).take(end.saturating_sub(start) + 1).map(str::trim_end).collect();
    let indent = lines.iter().filter(|l| !l.is_empty()).map(|l| ascii_indent(l)).min().unwrap_or(0);
    lines.iter().map(|l| l.get(indent..).unwrap_or("")).collect::<Vec<_>>().join("\n")
}

impl BrowserLayout {
    /// `y`: open the yank menu for whatever has focus. Returns whether the key
    /// was used.
    pub(super) fn open_yank_menu(&mut self) -> bool {
        self.flush_pending_step_preview();
        if self.yank_visual_selection() {
            return true;
        }
        let (title, entries) = self.yank_context();
        tracing::debug!(
            target: "codemark::clipboard",
            focus = ?self.focus,
            entries = entries.len(),
            "yank menu requested"
        );
        match YankMenu::new(title, entries) {
            Some(menu) => self.yank_menu = Some(menu),
            None => self.notify(false, "Nothing to copy here".into()),
        }
        true
    }

    /// In the code preview with a `v` selection, copy it and leave visual
    /// mode, like vim's visual `y`. Returns whether there was a selection.
    fn yank_visual_selection(&mut self) -> bool {
        if !self.code_preview_focused() {
            return false;
        }
        let Some(preview) = self.right_pane.steps.get_step_preview_mut() else { return false };
        let Some(text) =
            preview.visual_selection().and_then(|sel| visual_text(preview.code(), sel))
        else {
            return false;
        };
        preview.exit_visual();
        tracing::debug!(target: "codemark::clipboard", chars = text.chars().count(), "yank visual selection");
        self.copy_and_notify(&text, None);
        true
    }

    /// The menu title and entries for the focused pane.
    fn yank_context(&self) -> (String, Vec<YankEntry>) {
        match self.focus {
            FocusArea::ContentPanel => {
                let Some(item) =
                    self.left_pane.content_panel.active_panel().and_then(|p| p.selected())
                else {
                    return (String::new(), Vec::new());
                };
                let Some(id) = item.user_data.clone() else { return (String::new(), Vec::new()) };
                // Merged multi-repo lists tag each row with its repo.
                let db = self.workspace.db_for(item.repo_root());
                match self.active_content_tab() {
                    Some(ContentTab::Bookmarks) => {
                        let Some(bookmark) = db.get_bookmark(&id).ok().flatten() else {
                            return (String::new(), Vec::new());
                        };
                        // The preview shows the selected bookmark, so its
                        // resolved lines are the bookmark's current location;
                        // the repo must match too, as IDs can repeat across
                        // the repos of a merged list.
                        let same_repo = item.repo_root().is_none()
                            || self.right_pane.active_repo_root.as_deref() == item.repo_root();
                        let location = self
                            .right_pane
                            .current_step()
                            .filter(|s| same_repo && s.bookmark.id == bookmark.id)
                            .and_then(Location::of_step);
                        (
                            "Copy from bookmark".into(),
                            bookmark_entries(&bookmark, location.as_ref(), true),
                        )
                    }
                    Some(ContentTab::Collections) => {
                        match db.get_collection_by_id(&id).ok().flatten() {
                            Some(c) => ("Copy from collection".into(), collection_entries(&c)),
                            None => (String::new(), Vec::new()),
                        }
                    }
                    _ => (String::new(), Vec::new()),
                }
            }
            FocusArea::Main => {
                let mut entries = Vec::new();
                if self.code_preview_focused()
                    && let Some(preview) = self.right_pane.steps.get_step_preview()
                {
                    let lines = self
                        .right_pane
                        .current_step()
                        .filter(|s| s.resolved)
                        .map(|s| (s.line_number, s.line_end.unwrap_or(s.line_number)));
                    entries.extend(code_entries(
                        preview.code(),
                        preview.cursor_position().map(|(line, _)| line),
                        lines,
                    ));
                }
                if let Some(md) = self.right_pane.active_markdown_panel() {
                    entries.extend(markdown_entries(md));
                }
                if self.right_pane.overview_active {
                    let db = self.workspace.db_for(self.right_pane.active_repo_root.as_deref());
                    if let Some(c) = self
                        .right_pane
                        .active_collection_id
                        .as_deref()
                        .and_then(|id| db.get_collection_by_id(id).ok().flatten())
                    {
                        entries.extend(collection_entries(&c));
                    }
                } else if let Some(step) = self.right_pane.current_step() {
                    // The preview has a Query tab to select it from.
                    let location = Location::of_step(step);
                    entries.extend(bookmark_entries(&step.bookmark, location.as_ref(), false));
                }
                ("Copy".into(), entries)
            }
            _ => (String::new(), Vec::new()),
        }
    }

    pub(super) fn handle_yank_menu_key(&mut self, key: &KeyEvent) -> bool {
        let Some(menu) = self.yank_menu.as_mut() else { return false };
        match menu.handle_key(key) {
            YankOutcome::Continue => {}
            YankOutcome::Cancel => self.yank_menu = None,
            YankOutcome::Copy(entry) => {
                self.yank_menu = None;
                tracing::debug!(target: "codemark::clipboard", label = entry.label, "yank");
                self.copy_and_notify(&entry.value, Some(format!("Copied {}", entry.label)));
            }
        }
        true
    }

    pub(super) fn yank_menu_bindings() -> [(&'static str, &'static str); 3] {
        [("j/k", "Select"), ("Enter", "Copy"), ("Esc", "Cancel")]
    }

    pub(super) fn render_yank_menu(&self, area: Rect, buf: &mut Buffer) {
        if let Some(menu) = &self.yank_menu {
            menu.render(area, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;
    use codemark_core::engine::bookmark::{Annotation, BookmarkHealth};
    use ratatui::crossterm::event::KeyModifiers;

    fn bookmark() -> Bookmark {
        Bookmark {
            id: "bm-1".into(),
            query: "(function_item) @f".into(),
            language: "rust".into(),
            grammar_source: None,
            forked_from: None,
            branch: None,
            file_path: "src/flags.rs".into(),
            content_hash: None,
            commit_hash: None,
            health: BookmarkHealth::Active,
            resolution_method: None,
            last_resolved_at: None,
            stale_since: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            created_by: None,
            current_resolution_id: None,
            repo_id: None,
            tags: vec!["flags".into(), "checkout".into()],
            annotations: vec![
                note("Guarded by `enable_new_checkout`."),
                note("  "),
                note("Remove after rollout."),
            ],
            comments: Vec::new(),
        }
    }

    fn note(text: &str) -> Annotation {
        Annotation {
            id: "a".into(),
            bookmark_id: "bm-1".into(),
            added_at: String::new(),
            added_by: None,
            notes: Some(text.into()),
            context: None,
            source: None,
        }
    }

    fn at(path: &str, lines: (usize, usize)) -> Location {
        Location { path: path.into(), lines }
    }

    #[test]
    fn a_single_link_is_offered() {
        let mut md = MarkdownPanel::new();
        md.set_markdown("Only [one](https://one.test).");
        md.render(Rect::new(0, 0, 60, 2), &mut Buffer::empty(Rect::new(0, 0, 60, 2)));
        assert_eq!(value(&markdown_entries(&md), "All link URLs"), Some("https://one.test"));
    }

    #[test]
    fn dedent_keeps_lines_starting_with_other_whitespace() {
        // A non-breaking space is content, not indentation to strip.
        assert_eq!(dedent(" x\n\u{00a0}y", 0, 1), " x\n\u{00a0}y");
        assert_eq!(dedent("    a\n      b", 0, 1), "a\n  b");
    }

    #[test]
    fn a_short_menu_scrolls_to_the_selection() {
        let entries = bookmark_entries(&bookmark(), Some(&at("src/flags.rs", (0, 0))), true);
        let last = entries.last().unwrap().label;
        let mut menu = YankMenu::new("Copy", entries.clone()).unwrap();
        // Borders + hint leave 3 entry rows out of 6 entries.
        let area = Rect::new(0, 0, 60, 6);
        menu.handle_key(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)); // wrap to the last
        let mut buf = Buffer::empty(area);
        menu.render(area, &mut buf);
        let screen: String = (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(screen.contains(last), "selected {last:?} not drawn:\n{screen}");
    }

    fn value<'a>(entries: &'a [YankEntry], label: &str) -> Option<&'a str> {
        entries.iter().find(|e| e.label == label).map(|e| e.value.as_str())
    }

    #[test]
    fn bookmark_entries_cover_location_notes_and_query() {
        let entries = bookmark_entries(&bookmark(), Some(&at("src/flags.rs", (11, 17))), true);
        assert_eq!(value(&entries, "Location"), Some("src/flags.rs:12-18"));
        assert_eq!(value(&entries, "File path"), Some("src/flags.rs"));
        assert_eq!(
            value(&entries, "Notes"),
            Some("Guarded by `enable_new_checkout`.\n\nRemove after rollout.")
        );
        assert_eq!(value(&entries, "Query"), Some("(function_item) @f"));
        assert_eq!(value(&entries, "Tags"), Some("flags, checkout"));
        assert_eq!(value(&entries, "Bookmark ID"), Some("bm-1"));
    }

    #[test]
    fn the_preview_leaves_the_query_out() {
        let entries = bookmark_entries(&bookmark(), Some(&at("src/flags.rs", (0, 0))), false);
        assert_eq!(value(&entries, "Query"), None);
        assert!(value(&entries, "Location").is_some());
    }

    #[test]
    fn single_line_and_unknown_locations() {
        let loc =
            |location: Option<Location>| bookmark_entries(&bookmark(), location.as_ref(), true);
        assert_eq!(
            value(&loc(Some(at("src/flags.rs", (4, 4)))), "Location"),
            Some("src/flags.rs:5")
        );
        assert_eq!(value(&loc(None), "Location"), Some("src/flags.rs"));
        // A bookmark that moved: the resolved path, not the saved one.
        let moved = loc(Some(at("src/features/flags.rs", (2, 3))));
        assert_eq!(value(&moved, "Location"), Some("src/features/flags.rs:3-4"));
        assert_eq!(value(&moved, "File path"), Some("src/features/flags.rs"));
    }

    #[test]
    fn empty_values_are_hidden() {
        let mut bm = bookmark();
        bm.annotations.clear();
        bm.tags.clear();
        let entries = bookmark_entries(&bm, None, true);
        assert_eq!(value(&entries, "Notes"), None);
        assert_eq!(value(&entries, "Tags"), None);
    }

    #[test]
    fn code_entries_cover_line_and_block() {
        let code = "fn main() {\n    let flag = \"new_checkout\";\n    run(flag);\n}\n";
        let entries = code_entries(code, Some(1), Some((1, 2)));
        assert_eq!(value(&entries, "Current line"), Some("let flag = \"new_checkout\";"));
        assert_eq!(
            value(&entries, "Bookmarked code"),
            Some("let flag = \"new_checkout\";\nrun(flag);")
        );
    }

    #[test]
    fn visual_text_spans_the_selection() {
        let code = "fn main() {\n    let flag = \"new_checkout\";\n}\n";
        assert_eq!(visual_text(code, ((1, 16), (1, 27))).as_deref(), Some("new_checkout"));
        assert_eq!(
            visual_text(code, ((1, 4), (2, 0))).as_deref(),
            Some("let flag = \"new_checkout\";\n}")
        );
    }

    #[test]
    fn markdown_entries_put_the_focused_link_first() {
        let mut md = MarkdownPanel::new();
        md.set_markdown("See [a](https://a.test) and [b](https://b.test).");
        md.render(Rect::new(0, 0, 60, 4), &mut Buffer::empty(Rect::new(0, 0, 60, 4)));
        let entries = markdown_entries(&md);
        assert_eq!(value(&entries, "Link URL"), None, "no link focused yet");
        assert_eq!(value(&entries, "All link URLs"), Some("https://a.test\nhttps://b.test"));
        assert_eq!(value(&entries, "Text as shown"), Some("See a and b."));
        assert_eq!(
            value(&entries, "Markdown source"),
            Some("See [a](https://a.test) and [b](https://b.test).")
        );

        md.set_focus(true);
        md.handle_event(&crate::event::Event::Key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::NONE,
        )));
        let entries = markdown_entries(&md);
        assert_eq!(entries[0].label, "Link URL");
        assert_eq!(entries[0].value, "https://a.test");
    }

    #[test]
    fn menu_keys_navigate_copy_and_cancel() {
        let entries = bookmark_entries(&bookmark(), Some(&at("src/flags.rs", (0, 0))), true);
        let mut menu = YankMenu::new("Copy", entries.clone()).expect("entries");
        let press = |c| KeyEvent::new(c, KeyModifiers::NONE);

        // Other letters do nothing: there are no per-entry shortcuts.
        assert_eq!(menu.handle_key(&press(KeyCode::Char('p'))), YankOutcome::Continue);
        assert_eq!(menu.handle_key(&press(KeyCode::Enter)), YankOutcome::Copy(entries[0].clone()));
        // j/k and the arrows move; Up wraps to the last entry.
        menu.handle_key(&press(KeyCode::Char('j')));
        assert_eq!(menu.handle_key(&press(KeyCode::Enter)), YankOutcome::Copy(entries[1].clone()));
        menu.handle_key(&press(KeyCode::Char('k')));
        menu.handle_key(&press(KeyCode::Up));
        assert_eq!(
            menu.handle_key(&press(KeyCode::Enter)),
            YankOutcome::Copy(entries.last().unwrap().clone())
        );
        assert_eq!(menu.handle_key(&press(KeyCode::Esc)), YankOutcome::Cancel);
        assert_eq!(menu.handle_key(&press(KeyCode::Char('q'))), YankOutcome::Cancel);
    }

    #[test]
    fn no_entries_no_menu() {
        assert!(YankMenu::new("Copy", Vec::new()).is_none());
    }
}
