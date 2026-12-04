//! The `y` yank menu: a small popup listing what can be copied in the current
//! context — a bookmark's ID, location, notes or query; a collection's name;
//! a markdown panel's links and text; the code under the cursor — each with a
//! one-key mnemonic (lazygit-style), so `y` `p` copies `path:line`.

use codemark_core::engine::bookmark::{Bookmark, Collection};
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use unicode_width::UnicodeWidthStr;

use super::{BrowserLayout, ContentTab, FocusArea};
use crate::component::MarkdownPanel;

/// One copyable value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YankEntry {
    /// Mnemonic that copies this entry directly.
    pub key: char,
    pub label: &'static str,
    pub value: String,
}

impl YankEntry {
    fn new(key: char, label: &'static str, value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.trim().is_empty()).then_some(Self { key, label, value })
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
            KeyCode::Esc => YankOutcome::Cancel,
            KeyCode::Down => {
                self.selected = if self.selected == last { 0 } else { self.selected + 1 };
                YankOutcome::Continue
            }
            KeyCode::Up => {
                self.selected = if self.selected == 0 { last } else { self.selected - 1 };
                YankOutcome::Continue
            }
            KeyCode::Enter => YankOutcome::Copy(self.entries[self.selected].clone()),
            KeyCode::Char(c) => match self.entries.iter().find(|e| e.key == c) {
                Some(entry) => YankOutcome::Copy(entry.clone()),
                // `j`/`k` navigate unless an entry claims them.
                None if c == 'j' => self.handle_key(&KeyEvent::from(KeyCode::Down)),
                None if c == 'k' => self.handle_key(&KeyEvent::from(KeyCode::Up)),
                None => YankOutcome::Continue,
            },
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
        Widget::render(Clear, popup, buf);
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

        for (i, entry) in self.entries.iter().enumerate().take(inner.height as usize - 1) {
            let selected = i == self.selected;
            let mut line = Line::from(vec![
                Span::styled(
                    format!(" {} ", entry.key),
                    Style::default().fg(palette.accent).bold(),
                ),
                Span::raw(format!(" {:label_width$}  ", entry.label)),
                Span::styled(preview(&entry.value), Style::default().fg(palette.dim)),
            ]);
            if selected {
                line = line.reversed();
            }
            buf.set_line(inner.x, inner.y + i as u16, &line, inner.width);
        }
        let hint = Line::from(Span::styled(
            " key or Enter: copy · ↑/↓ select · Esc cancel",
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

/// Entries for a bookmark. `lines` is its 0-indexed `(start, end)` range when
/// known (from the preview), for `path:line`.
pub fn bookmark_entries(bookmark: &Bookmark, lines: Option<(usize, usize)>) -> Vec<YankEntry> {
    let location = match lines {
        Some((start, end)) if end > start => {
            format!("{}:{}-{}", bookmark.file_path, start + 1, end + 1)
        }
        Some((start, _)) => format!("{}:{}", bookmark.file_path, start + 1),
        None => bookmark.file_path.clone(),
    };
    let notes = bookmark
        .annotations
        .iter()
        .filter_map(|a| a.notes.as_deref().map(str::trim))
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    [
        YankEntry::new('p', "Location", location),
        YankEntry::new('f', "File path", bookmark.file_path.clone()),
        YankEntry::new('n', "Notes", notes),
        YankEntry::new('q', "Query", bookmark.query.clone()),
        YankEntry::new('t', "Tags", bookmark.tags.join(", ")),
        YankEntry::new('i', "Bookmark ID", bookmark.id.clone()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for a collection.
pub fn collection_entries(collection: &Collection) -> Vec<YankEntry> {
    [
        YankEntry::new('N', "Collection name", collection.name.clone()),
        YankEntry::new('d', "Description", collection.description.clone().unwrap_or_default()),
        YankEntry::new('I', "Collection ID", collection.id.clone()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for a markdown panel: the focused link first, then all links, the
/// text as shown, and the raw markdown.
pub fn markdown_entries(md: &MarkdownPanel) -> Vec<YankEntry> {
    let urls = md.link_urls();
    let all_links = if urls.len() > 1 { urls.join("\n") } else { String::new() };
    [
        md.focused_link_url().and_then(|url| YankEntry::new('u', "Link URL", url)),
        YankEntry::new('l', "All link URLs", all_links),
        YankEntry::new('r', "Text as shown", md.rendered_text()),
        YankEntry::new('m', "Markdown source", md.markdown()),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Entries for the code preview. `cursor` is the cursor line, `visual` the
/// `v` selection (ordered, 0-indexed, both ends included, columns in chars),
/// `bookmark_lines` the bookmarked range (0-indexed, inclusive).
pub fn code_entries(
    code: &str,
    cursor: Option<usize>,
    visual: Option<((usize, usize), (usize, usize))>,
    bookmark_lines: Option<(usize, usize)>,
) -> Vec<YankEntry> {
    let selection = visual
        .and_then(|(start, end)| super::comment_draft::selection_span(code, start, end))
        .map(|(from, to)| code[from..to].to_string())
        .unwrap_or_default();
    let line = cursor.and_then(|l| code.lines().nth(l)).map(str::trim).unwrap_or_default();
    let block = bookmark_lines.map(|(start, end)| dedent(code, start, end)).unwrap_or_default();
    [
        YankEntry::new('v', "Selection", selection),
        YankEntry::new('c', "Current line", line),
        YankEntry::new('b', "Bookmarked code", block),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Lines `start..=end` of `code` with their common indentation removed.
fn dedent(code: &str, start: usize, end: usize) -> String {
    let lines: Vec<&str> =
        code.lines().skip(start).take(end.saturating_sub(start) + 1).map(str::trim_end).collect();
    let indent = lines
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines.iter().map(|l| l.get(indent..).unwrap_or("")).collect::<Vec<_>>().join("\n")
}

impl BrowserLayout {
    /// `y`: open the yank menu for whatever has focus. Returns whether the key
    /// was used.
    pub(super) fn open_yank_menu(&mut self) -> bool {
        self.flush_pending_step_preview();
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

    /// The menu title and entries for the focused pane.
    fn yank_context(&self) -> (String, Vec<YankEntry>) {
        let db = self.workspace.focus_db();
        match self.focus {
            FocusArea::ContentPanel => {
                let Some(id) = self
                    .left_pane
                    .content_panel
                    .active_panel()
                    .and_then(|p| p.selected())
                    .and_then(|item| item.user_data.clone())
                else {
                    return (String::new(), Vec::new());
                };
                match self.active_content_tab() {
                    Some(ContentTab::Bookmarks) => {
                        let Some(bookmark) = db.get_bookmark(&id).ok().flatten() else {
                            return (String::new(), Vec::new());
                        };
                        // The preview shows the selected bookmark, so its
                        // resolved lines are the bookmark's current location.
                        let lines = self
                            .right_pane
                            .current_step()
                            .filter(|s| s.bookmark.id == bookmark.id)
                            .map(|s| (s.line_number, s.line_end.unwrap_or(s.line_number)));
                        ("Copy from bookmark".into(), bookmark_entries(&bookmark, lines))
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
                        preview.visual_selection(),
                        lines,
                    ));
                }
                if let Some(md) = self.right_pane.active_markdown_panel() {
                    entries.extend(markdown_entries(md));
                }
                if self.right_pane.overview_active {
                    if let Some(c) = self
                        .right_pane
                        .active_collection_id
                        .as_deref()
                        .and_then(|id| db.get_collection_by_id(id).ok().flatten())
                    {
                        entries.extend(collection_entries(&c));
                    }
                } else if let Some(step) = self.right_pane.current_step() {
                    let lines = (step.line_number, step.line_end.unwrap_or(step.line_number));
                    entries.extend(bookmark_entries(&step.bookmark, Some(lines)));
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
        [("key/Enter", "Copy"), ("↑/↓", "Select"), ("Esc", "Cancel")]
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

    fn value(entries: &[YankEntry], key: char) -> Option<&str> {
        entries.iter().find(|e| e.key == key).map(|e| e.value.as_str())
    }

    #[test]
    fn bookmark_entries_cover_location_notes_and_query() {
        let entries = bookmark_entries(&bookmark(), Some((11, 17)));
        assert_eq!(value(&entries, 'p'), Some("src/flags.rs:12-18"));
        assert_eq!(value(&entries, 'f'), Some("src/flags.rs"));
        assert_eq!(
            value(&entries, 'n'),
            Some("Guarded by `enable_new_checkout`.\n\nRemove after rollout.")
        );
        assert_eq!(value(&entries, 'q'), Some("(function_item) @f"));
        assert_eq!(value(&entries, 't'), Some("flags, checkout"));
        assert_eq!(value(&entries, 'i'), Some("bm-1"));
    }

    #[test]
    fn single_line_and_unknown_locations() {
        assert_eq!(
            value(&bookmark_entries(&bookmark(), Some((4, 4))), 'p'),
            Some("src/flags.rs:5")
        );
        assert_eq!(value(&bookmark_entries(&bookmark(), None), 'p'), Some("src/flags.rs"));
    }

    #[test]
    fn empty_values_are_hidden() {
        let mut bm = bookmark();
        bm.annotations.clear();
        bm.tags.clear();
        let entries = bookmark_entries(&bm, None);
        assert_eq!(value(&entries, 'n'), None);
        assert_eq!(value(&entries, 't'), None);
    }

    #[test]
    fn code_entries_cover_selection_line_and_block() {
        let code = "fn main() {\n    let flag = \"new_checkout\";\n    run(flag);\n}\n";
        let entries = code_entries(code, Some(1), Some(((1, 16), (1, 27))), Some((1, 2)));
        assert_eq!(value(&entries, 'v'), Some("new_checkout"));
        assert_eq!(value(&entries, 'c'), Some("let flag = \"new_checkout\";"));
        assert_eq!(value(&entries, 'b'), Some("let flag = \"new_checkout\";\nrun(flag);"));
        // Without a visual selection there is no selection entry.
        assert_eq!(value(&code_entries(code, Some(0), None, None), 'v'), None);
    }

    #[test]
    fn markdown_entries_put_the_focused_link_first() {
        let mut md = MarkdownPanel::new();
        md.set_markdown("See [a](https://a.test) and [b](https://b.test).");
        md.render(Rect::new(0, 0, 60, 4), &mut Buffer::empty(Rect::new(0, 0, 60, 4)));
        let entries = markdown_entries(&md);
        assert_eq!(value(&entries, 'u'), None, "no link focused yet");
        assert_eq!(value(&entries, 'l'), Some("https://a.test\nhttps://b.test"));
        assert_eq!(value(&entries, 'r'), Some("See a and b."));
        assert_eq!(value(&entries, 'm'), Some("See [a](https://a.test) and [b](https://b.test)."));

        md.set_focus(true);
        md.handle_event(&crate::event::Event::Key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::NONE,
        )));
        let entries = markdown_entries(&md);
        assert_eq!(entries[0].key, 'u');
        assert_eq!(entries[0].value, "https://a.test");
    }

    #[test]
    fn menu_keys_copy_navigate_and_cancel() {
        let entries = bookmark_entries(&bookmark(), Some((0, 0)));
        let mut menu = YankMenu::new("Copy", entries.clone()).expect("entries");
        let press = |c| KeyEvent::new(c, KeyModifiers::NONE);

        // A mnemonic copies directly.
        assert_eq!(
            menu.handle_key(&press(KeyCode::Char('q'))),
            YankOutcome::Copy(entries.iter().find(|e| e.key == 'q').unwrap().clone())
        );
        // j/k move (no entry claims them); Enter copies the selection; Up wraps.
        assert_eq!(menu.handle_key(&press(KeyCode::Char('j'))), YankOutcome::Continue);
        assert_eq!(menu.handle_key(&press(KeyCode::Enter)), YankOutcome::Copy(entries[1].clone()));
        menu.handle_key(&press(KeyCode::Char('k')));
        menu.handle_key(&press(KeyCode::Up));
        assert_eq!(
            menu.handle_key(&press(KeyCode::Enter)),
            YankOutcome::Copy(entries.last().unwrap().clone())
        );
        assert_eq!(menu.handle_key(&press(KeyCode::Esc)), YankOutcome::Cancel);
    }

    #[test]
    fn no_entries_no_menu() {
        assert!(YankMenu::new("Copy", Vec::new()).is_none());
    }
}
